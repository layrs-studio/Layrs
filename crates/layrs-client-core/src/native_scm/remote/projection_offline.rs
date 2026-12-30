//! Explicit exact-version acquisition. All HTTP precedes private Store acceptance.
use super::projection::*;
use super::*;
use layrs_core::projection::{
    AvailabilityBlocker, AvailabilityRequest, EntryState, OfflineOperation, ProjectionAvailability,
    ProjectionEntry, ProjectionSelection, ProjectionSnapshot, ProjectionVersion,
    VersionPathAvailability,
};
use layrs_store_local::projection::{OfflinePreparation, ProjectionStore, VersionedProjection};

#[cfg(test)]
#[path = "projection_offline_tests.rs"]
mod tests;

#[derive(Default)]
struct Acquisition {
    graph: GraphObjects,
    files: BTreeMap<(Vec<u8>, RepoPath), FileId>,
}
struct OfflineOperand {
    version: ProjectionVersion,
    snapshot: ProjectionSnapshot,
    paths: Vec<RepoPath>,
}
fn needs_content(
    request: &AvailabilityRequest,
    coverage: &ProjectionAvailability,
    row: &VersionPathAvailability,
) -> bool {
    match request.operation {
        OfflineOperation::CompareMetadata => false,
        OfflineOperation::CompareContent => coverage.paths.iter().any(|other| {
            other.path == row.path && other.operand != row.operand && other.file_id != row.file_id
        }),
        _ => true,
    }
}
impl Acquisition {
    fn write(
        &self,
        version: &ProjectionVersion,
        path: &RepoPath,
        out: &mut dyn Write,
    ) -> std::io::Result<()> {
        // Missing captured/protected content is corruption, never a network gap.
        let key = (
            canonical_json(version).map_err(std::io::Error::other)?,
            path.clone(),
        );
        let file = self.files.get(&key).ok_or_else(|| {
            std::io::Error::other("exact version content was not prefetched; no remote fallback")
        })?;
        self.graph
            .write_file(file, out)
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}

fn current(
    store: &ProjectionStore,
    remote: &NativeRemote,
    generation: u64,
) -> RemoteResult<VersionedProjection> {
    if !store.is_shared() {
        return Err(NativeRemoteError::Invalid(
            "offline acquisition requires a shared partial Store",
        ));
    }
    remote.require_origin(store)?;
    let state = store.state().map_err(local)?;
    if state.generation != generation {
        return Err(NativeRemoteError::Invalid(
            "offline acquisition generation changed",
        ));
    }
    require_settled(store)?;
    Ok(state)
}

impl NativeRemote {
    /// Records exact path observations without changing the checkout or its selection.
    /// This separate selection describes the explicit offline request, not an ACL.
    pub fn observe_projection_version(
        &self,
        store: &ProjectionStore,
        expected_generation: u64,
        step: &StepId,
        paths: &[RepoPath],
    ) -> RemoteResult<ProjectionVersion> {
        let state = current(store, self, expected_generation)?;
        if paths.is_empty() || paths.len() > 1024 || paths.windows(2).any(|p| p[0] >= p[1]) {
            return Err(NativeRemoteError::Invalid(
                "observation requires 1..1024 sorted unique paths",
            ));
        }
        let selection =
            ProjectionSelection::selected(paths.to_vec(), vec![], state.snapshot.path_semantics)
                .map_err(local)?;
        let base = self.projection_base(store)?;
        let binding = Binding::new(self, &base.space_id, Some(base.clone()));
        let mut graph = GraphObjects::default();
        self.fetch_visit(
            &binding,
            FetchClaim::Object {
                object: ObjectReference {
                    kind: ObjectKind::Step,
                    object_id: ObjectId::parse(step.as_str())?,
                },
                root: AuthorizationRoot::Step {
                    step_id: step.clone(),
                },
                repo_path: Nullable::null(),
            },
            |object| graph.insert(object),
        )?;
        let root = graph
            .steps
            .get(step)
            .ok_or(NativeRemoteError::Invalid("observed Step missing"))?
            .root_tree_id()
            .clone();
        let mut snapshot = ProjectionSnapshot {
            schema_version: "layrs.projection-snapshot.v1".into(),
            base_step_id: step.clone(),
            base_root_tree_id: root,
            observed_policy_set_id: base.current_policy_set_id.clone(),
            observed_authorization_epoch: base.authorization_epoch,
            path_semantics: state.snapshot.path_semantics,
            entries: Vec::new(),
        };
        let principal = base.principal_id.as_str();
        for entry in self.observed_access(&base.space_id, principal, &snapshot, paths)? {
            // The canonical snapshot cannot represent denied absence; never
            // manufacture an absence grant from an unreadable observation.
            if entry.target.is_none() && !entry.content_readable {
                return Err(NativeRemoteError::ContentRestricted);
            }
            snapshot.entries.push(ProjectionEntry {
                path: entry.path,
                state: if entry.target.is_none() {
                    EntryState::Absent
                } else if entry.content_readable {
                    EntryState::Unavailable
                } else {
                    EntryState::Reserved
                },
                target: entry.target.0,
                executable: entry.executable,
                writable: entry.writable && entry.content_readable,
            });
        }
        selection.validate_snapshot(&snapshot).map_err(local)?;
        self.with_same_rights(&base)?;
        store
            .record_version_observation_at_generation(expected_generation, &snapshot, &selection)
            .map_err(local)
    }

    /// Explicit preparation may acquire missing remote bytes. Local read and
    /// compare APIs never call this method or perform HTTP implicitly.
    pub fn prepare_projection_offline(
        &self,
        store: &ProjectionStore,
        expected_generation: u64,
        request: &AvailabilityRequest,
    ) -> RemoteResult<OfflinePreparation> {
        current(store, self, expected_generation)?;
        request.validate().map_err(local)?;
        self.offline_operands(store, request)?;
        let preparation = store
            .begin_preparation_at_generation(expected_generation, request)
            .map_err(local)?;
        self.resume_projection_offline(store, expected_generation, &preparation.id)
    }

    /// The durable preparation supplies the operands and paths; callers cannot
    /// substitute a different request on resume.
    pub fn resume_projection_offline(
        &self,
        store: &ProjectionStore,
        expected_generation: u64,
        id: &str,
    ) -> RemoteResult<OfflinePreparation> {
        let state = current(store, self, expected_generation)?;
        let preparation = store
            .preparation(id)
            .map_err(local)?
            .ok_or(NativeRemoteError::Invalid("offline preparation not found"))?;
        if preparation.status == "released" {
            return Err(NativeRemoteError::Invalid(
                "offline preparation was released",
            ));
        }
        let acquisition = self.prefetch_offline(store, &state, &preparation.request)?;
        store
            .resume_preparation_at_generation(expected_generation, id, &mut |version, path, out| {
                acquisition.write(version, path, out)
            })
            .map_err(local)
    }

    fn offline_operands(
        &self,
        store: &ProjectionStore,
        request: &AvailabilityRequest,
    ) -> RemoteResult<Vec<OfflineOperand>> {
        request.validate().map_err(local)?;
        let coverage = store.availability(request).map_err(local)?;
        if !coverage.blockers.is_empty()
            || coverage.paths.iter().any(|p| {
                p.blockers
                    .iter()
                    .any(|b| *b != AvailabilityBlocker::MissingContent)
            })
        {
            return Err(NativeRemoteError::Invalid(
                "offline preparation is blocked by local availability",
            ));
        }
        let mut operands = Vec::new();
        for version in std::iter::once(&request.version).chain(request.other.as_ref()) {
            // Resolving a Capture verifies every protected replacement first.
            // An unchanged path may legitimately have no retained base bytes.
            let (mut snapshot, _) = store.version_metadata(version).map_err(local)?;
            let mut paths = request.paths.clone();
            if let ProjectionVersion::Capture {
                sequence, digest, ..
            } = version
            {
                let patch = store.captured_patch(*sequence).map_err(local)?;
                if patch.digest != *digest {
                    return Err(NativeRemoteError::Invalid(
                        "capture version digest mismatch",
                    ));
                }
                // Imported patches retain their original identity, while their
                // copied base generation belongs to the destination Worktree.
                let base_version = ProjectionVersion::Generation {
                    worktree_id: store.identity().worktree_id.clone(),
                    generation: patch.projection_generation,
                    digest: patch.projection_digest,
                };
                snapshot = store.version_metadata(&base_version).map_err(local)?.0;
                paths.retain(|path| !patch.changes.iter().any(|change| &change.path == path));
            }
            operands.push(OfflineOperand {
                version: version.clone(),
                snapshot,
                paths,
            });
        }
        Ok(operands)
    }

    fn prefetch_offline(
        &self,
        store: &ProjectionStore,
        state: &VersionedProjection,
        request: &AvailabilityRequest,
    ) -> RemoteResult<Acquisition> {
        let operands = self.offline_operands(store, request)?;
        let coverage = store.availability(request).map_err(local)?;
        if request.operation == OfflineOperation::CompareMetadata
            || !coverage
                .paths
                .iter()
                .any(|p| needs_content(request, &coverage, p))
            || operands.iter().all(|operand| operand.paths.is_empty())
        {
            return Ok(Acquisition::default());
        }
        let base = self.projection_base(store)?;
        let mut downloads = Downloads::new(self, &base);
        let mut files = BTreeMap::new();
        for (index, operand) in operands.iter().enumerate() {
            let wanted = |path: &RepoPath| {
                let mut rows = coverage.paths.iter();
                let row = rows.find(|row| row.operand as usize == index && &row.path == path);
                row.map(|row| row.manifest_id.is_none() && needs_content(request, &coverage, row))
                    .ok_or(NativeRemoteError::Invalid(
                        "offline availability path missing",
                    ))
            };
            for entry in self.readable_files(&base, operand)? {
                let Some(TreeEntryTarget::File { file_id }) = &entry.target else {
                    continue;
                };
                if wanted(&entry.path)? {
                    downloads.fetch_in(&operand.snapshot, &entry.path, file_id)?;
                    let key = (canonical_json(&operand.version)?, entry.path.clone());
                    files.insert(key, file_id.clone());
                }
            }
        }
        // Historical writable flags never grant rights at the current destination.
        if matches!(
            request.operation,
            OfflineOperation::Edit | OfflineOperation::Capture | OfflineOperation::Restore
        ) {
            require_observed(&base, &state.snapshot)?;
            let principal = base.principal_id.as_str();
            let paths = &request.paths;
            let access = self.observed_access(&base.space_id, principal, &state.snapshot, paths)?;
            if access.iter().any(|e| !e.content_readable || !e.writable) {
                return Err(NativeRemoteError::ContentRestricted);
            }
        }
        self.with_same_rights(&base)?;
        Ok(Acquisition {
            graph: downloads.graph,
            files,
        })
    }

    /// The entries of the paths of `operand`, which the server still has as they
    /// were observed and lets its account read.
    fn readable_files<'o>(
        &self,
        base: &SpaceBootstrap,
        operand: &'o OfflineOperand,
    ) -> RemoteResult<Vec<&'o ProjectionEntry>> {
        let snapshot = &operand.snapshot;
        if operand.paths.is_empty() {
            return Ok(Vec::new());
        }
        require_observed(base, snapshot)?;
        let principal = base.principal_id.as_str();
        let access = self.observed_access(&base.space_id, principal, snapshot, &operand.paths)?;
        access
            .into_iter()
            .map(|observed| {
                let entry = entry_at(snapshot, &observed.path)
                    .ok_or(NativeRemoteError::Invalid("offline path metadata missing"))?;
                if observed.target.0 != entry.target || observed.executable != entry.executable {
                    return Err(NativeRemoteError::Invalid(
                        "offline exact path target changed",
                    ));
                }
                if !observed.content_readable {
                    return Err(NativeRemoteError::ContentRestricted);
                }
                Ok(entry)
            })
            .collect()
    }
}
