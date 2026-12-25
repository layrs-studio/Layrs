//! Three-way reconciliation of authorized regular leaves. All network reads and
//! merge work precede the local journal's exclusive lock.
mod historical;
mod merge;
use super::projection::*;
use super::*;
pub use historical::ProjectionHistoricalSelection;
use layrs_core::projection::{
    AvailabilityRequest, EntryState, OfflineOperation, ProjectionEntry, ProjectionSelection,
    ProjectionSnapshot, ProjectionVersion,
};
use layrs_store_local::projection::{
    CapturedChange, CapturedFile, CapturedPatch, ProjectionIdentity, ProjectionStore,
    RebasePreview, VersionedProjection,
};
use std::io::{Seek, SeekFrom};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProjectionMergeChoice {
    Base,
    Local,
    Remote,
    Delete,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectionMergeFile {
    pub path: RepoPath,
    pub base: Option<CapturedFile>,
    pub local: Option<CapturedFile>,
    pub remote: Option<CapturedFile>,
    pub conflict: bool,
    /// None is an automatically resolved deletion when conflict is false.
    pub automatic: Option<CapturedFile>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeProjectionRebasePreview {
    pub schema_version: String,
    pub identity: ProjectionIdentity,
    pub layer_id: LayerId,
    #[serde(default)]
    pub historical: Option<ProjectionHistoricalSelection>,
    pub repository_view_id: RepositoryViewId,
    pub repository_view_generation: u64,
    pub files: Vec<ProjectionMergeFile>,
    pub local: RebasePreview,
}
struct Prepared<'a> {
    preview: NativeProjectionRebasePreview,
    inputs: MergeInputs<'a>,
}

/// The verified files of the sides of a merge: downloaded, or copied from the Store.
struct MergeInputs<'a> {
    store: &'a ProjectionStore,
    /// The number of the capture to merge.
    sequence: u64,
    downloads: Downloads<'a>,
    spool: File,
    /// Where the copy of a file starts in `spool`, and its size.
    copies: BTreeMap<FileId, (u64, u64)>,
}

impl MergeInputs<'_> {
    fn write(&mut self, file: &FileId, out: &mut dyn Write) -> RemoteResult<()> {
        if let Some((start, bytes)) = self.copies.get(file) {
            self.spool.seek(SeekFrom::Start(*start))?;
            std::io::copy(&mut (&self.spool).take(*bytes), out)?;
        } else {
            self.downloads.graph.write_file(file, out)?;
        }
        Ok(())
    }

    /// Keeps what `read` writes as the copy of `file`, and gives its size.
    fn keep_copy(
        &mut self,
        file: &FileId,
        read: impl FnOnce(&ProjectionStore, &mut File) -> layrs_store_local::projection::Result<()>,
    ) -> RemoteResult<u64> {
        let start = self.spool.seek(SeekFrom::End(0))?;
        read(self.store, &mut self.spool).map_err(local)?;
        let bytes = self.spool.stream_position()? - start;
        self.copies.insert(file.clone(), (start, bytes));
        Ok(bytes)
    }

    /// The file that `entry` has in `step`.
    fn downloaded(
        &mut self,
        step: &StepId,
        entry: Option<&ProjectionEntry>,
    ) -> RemoteResult<Option<CapturedFile>> {
        let Some((entry, file)) = mergeable(entry)? else {
            return Ok(None);
        };
        Ok(Some(CapturedFile {
            file_id: file.clone(),
            executable: entry.executable,
            bytes: self.downloads.fetch(step, &entry.path, file)?,
        }))
    }

    /// The file that the capture started from. A shared Store retains it, and a
    /// missing or corrupt copy is fatal: it is not repaired from the server.
    fn base(
        &mut self,
        before: &VersionedProjection,
        path: &RepoPath,
    ) -> RemoteResult<Option<CapturedFile>> {
        let entry = entry_at(&before.snapshot, path);
        if !self.store.is_shared() {
            return self.downloaded(&before.snapshot.base_step_id, entry);
        }
        let Some((entry, file)) = mergeable(entry)? else {
            return Ok(None);
        };
        let version = ProjectionVersion::Generation {
            worktree_id: self.store.identity().worktree_id.clone(),
            generation: before.generation,
            digest: before.digest.clone(),
        };
        let bytes = self.keep_copy(file, |store, spool| {
            store.read_version_file(&version, path, spool)
        })?;
        self.downloads.count(bytes)?;
        Ok(Some(CapturedFile {
            file_id: file.clone(),
            executable: entry.executable,
            bytes,
        }))
    }

    /// The file that the capture left at the path of `change`.
    fn captured(&mut self, change: &CapturedChange) -> RemoteResult<Option<CapturedFile>> {
        if let Some(file) = &change.replacement {
            let sequence = self.sequence;
            self.keep_copy(&file.file_id, |store, spool| {
                store.write_captured_file(sequence, &change.path, spool)
            })?;
        }
        Ok(change.replacement.clone())
    }
}

/// The file that a merge changes at `entry`, if there is one.
fn mergeable(entry: Option<&ProjectionEntry>) -> RemoteResult<Option<(&ProjectionEntry, &FileId)>> {
    let Some(entry) = entry.filter(|entry| entry.target.is_some()) else {
        return Ok(None);
    };
    match &entry.target {
        Some(TreeEntryTarget::File { file_id }) if is_open(entry) => Ok(Some((entry, file_id))),
        _ => Err(NativeRemoteError::Invalid(
            "partial merge changes a protected path or no regular file",
        )),
    }
}

/// Whether a merge may write at `entry`, which holds a file or nothing.
fn is_open(entry: &ProjectionEntry) -> bool {
    entry.writable && matches!(entry.state, EntryState::Materialized | EntryState::Absent)
}

impl NativeRemote {
    pub fn preview_projection_rebase(
        &self,
        store: &ProjectionStore,
        sequence: u64,
        layer: &LayerId,
    ) -> RemoteResult<NativeProjectionRebasePreview> {
        self.preview_projection_rebase_kind(store, sequence, layer, None)
    }
    fn preview_projection_rebase_kind(
        &self,
        store: &ProjectionStore,
        sequence: u64,
        layer: &LayerId,
        historical: Option<&ProjectionHistoricalSelection>,
    ) -> RemoteResult<NativeProjectionRebasePreview> {
        let prepared = self.prepare_projection_rebase(store, sequence, layer, None, historical)?;
        store
            .save_rebase_draft(
                prepared.preview.local.projection_generation,
                &prepared.preview.local.projection_digest,
                sequence,
                &canonical_json(&prepared.preview)?,
            )
            .map_err(local)?;
        Ok(prepared.preview)
    }
    pub fn apply_projection_rebase(
        &self,
        store: &ProjectionStore,
        preview: &NativeProjectionRebasePreview,
        choices: &BTreeMap<RepoPath, ProjectionMergeChoice>,
    ) -> RemoteResult<CapturedPatch> {
        self.require_owner(store)?;
        require_settled(store)?;
        let stored = store
            .rebase_draft()
            .map_err(local)?
            .ok_or(NativeRemoteError::Invalid("no saved partial merge draft"))?;
        if canonical_json(preview)? != stored {
            return Err(NativeRemoteError::Invalid(
                "partial merge differs from saved draft",
            ));
        }
        let resolutions = resolutions(preview, choices)?;
        // The durable operation binds both the draft and every explicit choice.
        let bytes = canonical_json(&(preview, choices))?;
        let digest = blake3::hash(&bytes);
        let operation = format!(
            "{}-{}",
            u128::from_be_bytes(digest.as_bytes()[..16].try_into().unwrap()),
            u128::from_be_bytes(digest.as_bytes()[16..].try_into().unwrap())
        );
        if let Some(done) = store.completed_rebase(&operation).map_err(local)? {
            return Ok(done);
        }
        let mut prepared = self.prepare_projection_rebase(
            store,
            preview.local.capture_sequence,
            &preview.layer_id,
            Some(&preview.local.operation_id),
            preview.historical.as_ref(),
        )?;
        if prepared.preview != *preview {
            return Err(NativeRemoteError::Invalid(
                "partial merge draft is stale; preview again",
            ));
        }
        let plan = store
            .preview_rebase(
                preview.local.projection_generation,
                preview.local.capture_sequence,
                &preview.local.target,
                &resolutions,
            )
            .map_err(local)?
            .with_operation_id(&operation)
            .map_err(local)?;
        if store.is_shared() {
            retain_incoming_base(store, &plan, &prepared.inputs.downloads.graph)?;
        }
        store
            .apply_rebase(&plan, &mut |path, out| {
                let file = resolutions
                    .get(&RepoPath::parse(path).map_err(std::io::Error::other)?)
                    .and_then(Option::as_ref)
                    .ok_or_else(|| std::io::Error::other("missing resolved partial file"))?;
                prepared
                    .inputs
                    .write(&file.file_id, out)
                    .map_err(std::io::Error::other)
            })
            .map_err(local)
    }
    fn prepare_projection_rebase<'a>(
        &'a self,
        store: &'a ProjectionStore,
        sequence: u64,
        layer: &LayerId,
        operation: Option<&str>,
        historical: Option<&ProjectionHistoricalSelection>,
    ) -> RemoteResult<Prepared<'a>> {
        self.require_owner(store)?;
        require_settled(store)?;
        let (before, selection) = store.state_with_selection().map_err(local)?;
        let capture = store.captured_patch(sequence).map_err(local)?;
        if capture.projection_generation != before.generation
            || capture.projection_digest != before.digest
        {
            return Err(NativeRemoteError::Invalid(
                "capture belongs to another partial base",
            ));
        }
        let base = self.projection_base(store)?;
        layer_heads(&base, layer)?;
        let step = match historical {
            Some(_) => &before.snapshot.base_step_id,
            None => single_head(&base, layer)?,
        };
        let target = self.merge_target(&base, step, &before.snapshot, &selection)?;
        let mut inputs = MergeInputs {
            store,
            sequence,
            downloads: Downloads::new(self, &base),
            spool: layrs_store_local::private_spool_file()?,
            copies: BTreeMap::new(),
        };
        let theirs = match historical {
            Some(selection) => Theirs::Restored {
                step: &selection.step_id,
                entries: self.historical_entries(&base, &target, selection)?,
            },
            None => Theirs::Incoming(step),
        };
        let mut files = Vec::new();
        for entry in target.entries.iter().filter(|entry| is_open(entry)) {
            files.push(merged_file(&mut inputs, &before, &capture, &theirs, entry)?);
        }
        if store.is_shared() {
            // Prove the incoming path even when the same file was fetched for
            // the original or historical side.
            for entry in &target.entries {
                if entry.state == EntryState::Materialized {
                    if let Some(TreeEntryTarget::File { file_id }) = &entry.target {
                        inputs.downloads.fetch_in(&target, &entry.path, file_id)?;
                    }
                }
            }
        }
        let current = self.with_same_rights(&base)?;
        if current.current_repository_view.repository_view_id
            != base.current_repository_view.repository_view_id
            || current.current_repository_view_generation != base.current_repository_view_generation
        {
            return Err(NativeRemoteError::Invalid(
                "partial merge remote View changed",
            ));
        }
        let provisional = files
            .iter()
            .map(|file| {
                let kept = if file.conflict {
                    &file.local
                } else {
                    &file.automatic
                };
                (file.path.clone(), kept.clone())
            })
            .collect();
        let mut local_plan = store
            .preview_rebase(before.generation, sequence, &target, &provisional)
            .map_err(local)?;
        if let Some(operation) = operation {
            local_plan = local_plan.with_operation_id(operation).map_err(local)?;
        }
        Ok(Prepared {
            preview: NativeProjectionRebasePreview {
                schema_version: "layrs.native-partial-rebase.v1".into(),
                identity: store.identity().clone(),
                layer_id: layer.clone(),
                historical: historical.cloned(),
                repository_view_id: base.current_repository_view.repository_view_id,
                repository_view_generation: base.current_repository_view_generation,
                files,
                local: local_plan,
            },
            inputs,
        })
    }

    /// What the checkout becomes on `step`. The selected paths of `before` that
    /// the Step has not are classified under the current rights: that a path is
    /// absent here never permits to create it.
    fn merge_target(
        &self,
        base: &SpaceBootstrap,
        step: &StepId,
        before: &ProjectionSnapshot,
        selection: &ProjectionSelection,
    ) -> RemoteResult<ProjectionSnapshot> {
        let mut target = self.observed_snapshot(base, step, before.path_semantics, selection)?;
        let missing: Vec<_> = before
            .entries
            .iter()
            .filter(|e| selection.includes(&e.path) && entry_at(&target, &e.path).is_none())
            .map(|e| e.path.clone())
            .collect();
        let principal = base.principal_id.as_str();
        for entry in self.observed_access(&base.space_id, principal, &target, &missing)? {
            if entry.target.is_some() || !entry.content_readable || !entry.writable {
                return Err(NativeRemoteError::Invalid(
                    "partial merge removed path is protected or structural",
                ));
            }
            target.entries.push(ProjectionEntry {
                path: entry.path,
                target: None,
                executable: false,
                writable: true,
                state: EntryState::Absent,
            });
        }
        target.entries.sort_by(|a, b| a.path.cmp(&b.path));
        selection.validate_snapshot(&target).map_err(local)?;
        Ok(target)
    }
}

/// The side that a capture is merged with.
enum Theirs<'a> {
    /// The files of a new remote head.
    Incoming(&'a StepId),
    /// The files to restore from an older Step, which win over the local ones.
    Restored {
        step: &'a StepId,
        entries: BTreeMap<RepoPath, ProjectionEntry>,
    },
}

fn merged_file(
    inputs: &mut MergeInputs,
    before: &VersionedProjection,
    capture: &CapturedPatch,
    theirs: &Theirs,
    entry: &ProjectionEntry,
) -> RemoteResult<ProjectionMergeFile> {
    let path = &entry.path;
    let base = inputs.base(before, path)?;
    let change = capture.changes.iter().find(|change| &change.path == path);
    let local = match change {
        Some(change) => inputs.captured(change)?,
        None => base.clone(),
    };
    let (step, entries) = match theirs {
        Theirs::Incoming(step) => {
            let remote = inputs.downloaded(step, Some(entry))?;
            return Ok(merge::reconcile(path, base, local, remote));
        }
        Theirs::Restored { step, entries } => (step, entries),
    };
    let (remote, automatic) = match entries.get(path) {
        Some(entry) => {
            let restored = inputs.downloaded(step, Some(entry))?;
            (restored.clone(), restored)
        }
        None => (base.clone(), local.clone()),
    };
    Ok(ProjectionMergeFile {
        path: path.clone(),
        base,
        local,
        remote,
        conflict: false,
        automatic,
    })
}

/// The file of each path once every conflict has its choice.
fn resolutions(
    preview: &NativeProjectionRebasePreview,
    choices: &BTreeMap<RepoPath, ProjectionMergeChoice>,
) -> RemoteResult<BTreeMap<RepoPath, Option<CapturedFile>>> {
    let conflicts = preview.files.iter().filter(|file| file.conflict);
    let conflicts: BTreeSet<_> = conflicts.map(|file| &file.path).collect();
    if !choices.keys().eq(conflicts) {
        return Err(NativeRemoteError::Invalid(
            "choose exactly one value for every merge conflict",
        ));
    }
    let resolved = preview.files.iter().map(|file| {
        let chosen = match choices.get(&file.path) {
            Some(ProjectionMergeChoice::Base) => &file.base,
            Some(ProjectionMergeChoice::Local) => &file.local,
            Some(ProjectionMergeChoice::Remote) => &file.remote,
            Some(ProjectionMergeChoice::Delete) => &None,
            None => &file.automatic,
        };
        (file.path.clone(), chosen.clone())
    });
    Ok(resolved.collect())
}

/// Keeps the incoming base of `plan` in a shared Store, read-only leaves too,
/// before the checkout takes the resolved files: the two are different versions.
fn retain_incoming_base(
    store: &ProjectionStore,
    plan: &RebasePreview,
    graph: &GraphObjects,
) -> RemoteResult<()> {
    let generation = plan.projection_generation;
    let (_, selection) = store.state_with_selection().map_err(local)?;
    let version = store
        .record_version_observation_at_generation(generation, &plan.target, &selection)
        .map_err(local)?;
    let paths: Vec<_> = plan
        .target
        .entries
        .iter()
        .filter(|e| {
            e.state == EntryState::Materialized
                && matches!(e.target, Some(TreeEntryTarget::File { .. }))
        })
        .map(|e| e.path.clone())
        .collect();
    for paths in paths.chunks(1024) {
        let request = AvailabilityRequest {
            version: version.clone(),
            other: None,
            paths: paths.to_vec(),
            operation: OfflineOperation::Read,
        };
        let mut write = |actual: &ProjectionVersion, path: &RepoPath, out: &mut dyn Write| {
            let entry = entry_at(&plan.target, path).filter(|_| actual == &version);
            let Some(TreeEntryTarget::File { file_id }) = entry.and_then(|e| e.target.as_ref())
            else {
                return Err(std::io::Error::other("incoming base file changed"));
            };
            let written = graph.write_file(file_id, out);
            written.map(|_| ()).map_err(std::io::Error::other)
        };
        store
            .prepare_offline_at_generation(generation, &request, &mut write)
            .map_err(local)?;
    }
    Ok(())
}
