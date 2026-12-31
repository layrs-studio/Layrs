//! What the actions on a partial checkout share: the rights it was observed
//! under, the snapshot of a Step, and the files to download.
use super::*;
use layrs_core::projection::{
    EntryState, PathSemantics, ProjectionEntry as LocalEntry, ProjectionSelection,
    ProjectionSnapshot,
};
use layrs_store_local::projection::{ProjectionStore, VersionedProjection};
#[path = "projection_access.rs"]
mod access;
pub(super) use access::{access_request, ACCESS_PATHS};

pub(super) fn local(error: impl std::fmt::Display) -> NativeRemoteError {
    NativeRemoteError::Io(std::io::Error::other(error.to_string()))
}

/// The state of `store`, refused when it has moved from that generation.
pub(super) fn state_at(
    store: &ProjectionStore,
    generation: u64,
    digest: &str,
) -> RemoteResult<VersionedProjection> {
    let state = store.state().map_err(local)?;
    if state.generation != generation || state.digest != digest {
        return Err(NativeRemoteError::Invalid("partial checkout changed"));
    }
    Ok(state)
}

/// Refuses while the outcome of a publication is unknown.
pub(super) fn require_settled(store: &ProjectionStore) -> RemoteResult<()> {
    match store.pending_publication().map_err(local)? {
        Some(_) => Err(NativeRemoteError::PublicationPending),
        None => Ok(()),
    }
}

/// Refuses when the rights on the server are not those `snapshot` was made under.
pub(super) fn require_observed(
    base: &SpaceBootstrap,
    snapshot: &ProjectionSnapshot,
) -> RemoteResult<()> {
    if base.current_policy_set_id != snapshot.observed_policy_set_id
        || base.authorization_epoch != snapshot.observed_authorization_epoch
    {
        return Err(NativeRemoteError::Invalid(
            "partial checkout authorization changed; receive it first",
        ));
    }
    Ok(())
}

pub(super) fn layer_heads<'b>(
    base: &'b SpaceBootstrap,
    layer: &LayerId,
) -> RemoteResult<&'b [StepId]> {
    let mut layers = base.layers.iter();
    layers
        .find(|candidate| candidate.record.id() == layer)
        .map(|layer| layer.head_step_ids.as_slice())
        .ok_or(NativeRemoteError::Invalid("projection Layer is missing"))
}

pub(super) fn single_head<'b>(
    base: &'b SpaceBootstrap,
    layer: &LayerId,
) -> RemoteResult<&'b StepId> {
    match layer_heads(base, layer)? {
        [head] => Ok(head),
        _ => Err(NativeRemoteError::Invalid(
            "a partial checkout follows one remote head; choose one first",
        )),
    }
}

/// The entry of `path` in a validated snapshot, whose entries are sorted.
pub(super) fn entry_at<'s>(
    snapshot: &'s ProjectionSnapshot,
    path: &RepoPath,
) -> Option<&'s LocalEntry> {
    let index = snapshot.entries.binary_search_by(|e| e.path.cmp(path));
    index.ok().map(|index| &snapshot.entries[index])
}

/// The files that one action downloads, within one transfer budget.
pub(super) struct Downloads<'a> {
    remote: &'a NativeRemote,
    binding: Binding,
    pub(super) graph: GraphObjects,
    total: u64,
}

impl<'a> Downloads<'a> {
    pub(super) fn new(remote: &'a NativeRemote, base: &SpaceBootstrap) -> Self {
        Self {
            remote,
            binding: Binding::new(remote, &base.space_id, Some(base.clone())),
            graph: GraphObjects::default(),
            total: 0,
        }
    }

    /// Verifies `file`, that `path` names in `step`, and gives its length. The
    /// right to read it is proven for this exact path, even when another path
    /// has brought the same file.
    pub(super) fn fetch(
        &mut self,
        step: &StepId,
        path: &RepoPath,
        file: &FileId,
    ) -> RemoteResult<u64> {
        let remote = self.remote;
        let actual = remote.fetch_authorized_file(&self.binding, step, path, &mut self.graph)?;
        if &actual != file {
            return Err(NativeRemoteError::Invalid(
                "partial checkout file identity changed",
            ));
        }
        let manifest = self.graph.manifest(file)?;
        self.graph.verify_file(manifest)?;
        let length = manifest.byte_length();
        self.count(length)?;
        Ok(length)
    }

    /// `fetch`, for a file of `snapshot`, whose root must be the one of its Step.
    pub(super) fn fetch_in(
        &mut self,
        snapshot: &ProjectionSnapshot,
        path: &RepoPath,
        file: &FileId,
    ) -> RemoteResult<u64> {
        let length = self.fetch(&snapshot.base_step_id, path, file)?;
        let step = self.graph.steps.get(&snapshot.base_step_id);
        if step.is_none_or(|step| step.root_tree_id() != &snapshot.base_root_tree_id) {
            return Err(NativeRemoteError::Invalid(
                "partial checkout Step has another root",
            ));
        }
        Ok(length)
    }

    pub(super) fn count(&mut self, bytes: u64) -> RemoteResult<()> {
        self.total = self
            .total
            .checked_add(bytes)
            .filter(|total| *total <= MAX_STREAM_BYTES)
            .ok_or(NativeRemoteError::Invalid("partial transfer exceeds 4 GiB"))?;
        Ok(())
    }

    /// The files that `target` materializes and that `before` has not already.
    pub(super) fn installation(
        mut self,
        target: &ProjectionSnapshot,
        before: Option<&ProjectionSnapshot>,
    ) -> RemoteResult<Installation> {
        let mut files = BTreeMap::new();
        for entry in &target.entries {
            let old = before.and_then(|before| entry_at(before, &entry.path));
            if entry.state != EntryState::Materialized
                || old.is_some_and(|old| {
                    old.state == entry.state
                        && old.target == entry.target
                        && old.executable == entry.executable
                })
            {
                continue;
            }
            let Some(TreeEntryTarget::File { file_id }) = &entry.target else {
                return Err(NativeRemoteError::Invalid(
                    "partial materialization is not a regular file",
                ));
            };
            refuse_metadata(entry.path.as_str()).map_err(local)?;
            self.fetch(&target.base_step_id, &entry.path, file_id)?;
            files.insert(entry.path.to_string(), file_id.clone());
        }
        Ok(Installation {
            graph: self.graph,
            files,
        })
    }
}

/// Verified files, that the local journal writes into their paths.
pub(super) struct Installation {
    graph: GraphObjects,
    files: BTreeMap<String, FileId>,
}

impl Installation {
    pub(super) fn write(&self, path: &str, out: &mut dyn Write) -> std::io::Result<()> {
        let file = self
            .files
            .get(path)
            .ok_or_else(|| std::io::Error::other("missing verified partial file"))?;
        let written = self.graph.write_file(file, out);
        written.map(|_| ()).map_err(std::io::Error::other)
    }
}

impl NativeRemote {
    pub(in crate::native_scm) fn require_origin(
        &self,
        store: &ProjectionStore,
    ) -> RemoteResult<()> {
        let origin = store.identity().origin.trim_end_matches('/');
        if self.origin().trim_end_matches('/') != origin {
            return Err(NativeRemoteError::Invalid("projection origin mismatch"));
        }
        Ok(())
    }

    /// Refuses another account than the one that `store` belongs to.
    pub(in crate::native_scm) fn require_owner(&self, store: &ProjectionStore) -> RemoteResult<()> {
        self.require_origin(store)?;
        if self.current_principal()?.as_str() != store.identity().principal_id {
            return Err(NativeRemoteError::Invalid("projection principal changed"));
        }
        Ok(())
    }

    /// The Space of `store` on the server, for the account it belongs to.
    pub(super) fn projection_base(&self, store: &ProjectionStore) -> RemoteResult<SpaceBootstrap> {
        let base = self.bootstrap(&store.identity().space_id)?;
        if base.principal_id.as_str() != store.identity().principal_id {
            return Err(NativeRemoteError::Invalid("projection principal changed"));
        }
        Ok(base)
    }

    /// The Space of `base` now, refused when the rights on it have changed.
    pub(super) fn with_same_rights(&self, base: &SpaceBootstrap) -> RemoteResult<SpaceBootstrap> {
        let current = self.bootstrap(&base.space_id)?;
        if current.principal_id != base.principal_id
            || current.current_policy_set_id != base.current_policy_set_id
            || current.authorization_epoch != base.authorization_epoch
        {
            return Err(NativeRemoteError::Invalid(
                "authorization changed during a partial transfer",
            ));
        }
        Ok(current)
    }

    /// What `base` shows of `step`. The files of `selection` that this system
    /// can hold are marked as materialized, for the caller to download. Leaves
    /// are enough: a directory reserved by its own rule would also fence the
    /// children that another rule permits.
    pub(super) fn observed_snapshot(
        &self,
        base: &SpaceBootstrap,
        step: &StepId,
        path_semantics: PathSemantics,
        selection: &ProjectionSelection,
    ) -> RemoteResult<ProjectionSnapshot> {
        let (root, entries) = self.collect_projection(base, step)?;
        let leaves = entries
            .into_iter()
            .filter(|entry| !matches!(entry.target, TreeEntryTarget::Tree { .. }));
        let observed = leaves.map(|entry| LocalEntry {
            state: if !entry.content_readable {
                EntryState::Reserved
            } else if matches!(entry.target, TreeEntryTarget::File { .. })
                && selection.includes(&entry.path)
                && !(cfg!(windows) && entry.executable)
            {
                EntryState::Materialized
            } else {
                EntryState::Unavailable
            },
            path: entry.path,
            target: Some(entry.target),
            executable: entry.executable,
            writable: entry.writable && entry.content_readable,
        });
        Ok(ProjectionSnapshot {
            schema_version: "layrs.projection-snapshot.v1".into(),
            base_step_id: step.clone(),
            base_root_tree_id: root,
            observed_policy_set_id: base.current_policy_set_id.clone(),
            observed_authorization_epoch: base.authorization_epoch,
            path_semantics,
            entries: observed.collect(),
        })
    }

    /// Read structural entries and effective path rights. No bytes are installed
    /// and no complete native Step is admitted by this method.
    pub fn projection_page(
        &self,
        space: &SpaceId,
        request: &ProjectionPageRequest,
    ) -> RemoteResult<ProjectionPage> {
        if !(1..=200).contains(&request.limit)
            || request
                .cursor
                .as_ref()
                .is_some_and(|cursor| cursor.len() > 4096)
        {
            return Err(NativeRemoteError::Invalid(
                "invalid projection page request",
            ));
        }
        let page: ProjectionPage = self.post(&format!("v3/spaces/{space}/projection"), request)?;
        if &page.space_id != space
            || page.step_id != request.step_id
            || page.policy_set_id != request.expected_policy_set_id
            || page.authorization_epoch != request.expected_authorization_epoch
            || page.entries.len() > usize::from(request.limit)
            || (request.cursor.is_none() && page.offset != 0)
            || page
                .next_cursor
                .as_ref()
                .is_some_and(|cursor| cursor.len() > 4096)
            || (page.next_cursor.is_some() && page.entries.is_empty())
            || page
                .entries
                .iter()
                .any(|entry| entry.writable && !entry.content_readable)
        {
            return Err(NativeRemoteError::Invalid(
                "projection page correlation mismatch",
            ));
        }
        let mut paths = BTreeSet::new();
        for entry in &page.entries {
            if entry.path.as_str().len() > 4096 || !paths.insert(entry.path.clone()) {
                return Err(NativeRemoteError::Invalid("invalid projection entries"));
            }
        }
        Ok(page)
    }

    pub(super) fn collect_projection(
        &self,
        base: &SpaceBootstrap,
        step: &StepId,
    ) -> RemoteResult<(TreeId, Vec<ProjectionEntry>)> {
        let mut request = ProjectionPageRequest {
            step_id: step.clone(),
            expected_policy_set_id: base.current_policy_set_id.clone(),
            expected_authorization_epoch: base.authorization_epoch,
            cursor: None,
            limit: 200,
        };
        let mut root = None;
        let mut entries = BTreeMap::new();
        let mut offset = 0u32;
        loop {
            let page = self.projection_page(&base.space_id, &request)?;
            if page.principal_id != base.principal_id
                || page.offset != offset
                || root.as_ref().is_some_and(|r| r != &page.root_tree_id)
            {
                return Err(NativeRemoteError::Invalid(
                    "projection pages changed identity",
                ));
            }
            root = Some(page.root_tree_id);
            offset = offset
                .checked_add(page.entries.len() as u32)
                .filter(|n| *n <= MAX_OBJECTS as u32)
                .ok_or(NativeRemoteError::Invalid("projection exceeds path budget"))?;
            for entry in page.entries {
                if entries.insert(entry.path.clone(), entry).is_some() {
                    return Err(NativeRemoteError::Invalid("projection repeats a path"));
                }
            }
            match page.next_cursor {
                None => break,
                Some(cursor) if request.cursor.as_ref() != Some(&cursor) => {
                    request.cursor = Some(cursor)
                }
                _ => {
                    return Err(NativeRemoteError::Invalid(
                        "projection cursor did not advance",
                    ));
                }
            }
        }
        Ok((
            root.ok_or(NativeRemoteError::Invalid("missing projection root"))?,
            entries.into_values().collect(),
        ))
    }
}
