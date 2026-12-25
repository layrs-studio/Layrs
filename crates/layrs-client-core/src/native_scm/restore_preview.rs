//! Read-only restore previews and optimistic guards. A verified capture is
//! prepared once; checkout writes still pass the materializer's lock and CAS.
use super::Result;
use super::*;
use layrs_core::scm::*;
use layrs_store::scm::{CanonicalObject, EntityRecord, ScmReader};
use layrs_store_local::scm_v1::{
    self,
    checkout::{CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader},
    NativeScmReader,
};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestoreExpectation {
    pub operation_id: OperationId,
    pub worktree_id: WorktreeId,
    pub projection: TreeId,
    pub plan_digest: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoreCollision {
    pub path: String,
    pub reason: &'static str,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeRestorePreview {
    pub step_id: StepId,
    pub path: Option<String>,
    pub changes: Vec<NativeFileChange>,
    pub collisions: Vec<RestoreCollision>,
    pub expected: RestoreExpectation,
}

enum Target<'a> {
    Step(&'a StepId, Option<&'a str>),
    View(&'a OperationId),
}
/// The files a target names, and what the digest of its plan says of it.
struct Selection {
    step: StepId,
    path: Option<String>,
    scope: serde_json::Value,
}
struct Checked {
    preview: NativeRestorePreview,
    state: WorkspaceState,
    base: CaptureBase,
    snapshot: PreparedSnapshot,
}

impl NativeWorkspace {
    pub fn preview_restore_step(
        &self,
        step: &StepId,
        path: Option<&str>,
    ) -> Result<NativeRestorePreview> {
        Ok(self.check_restore(Target::Step(step, path))?.preview)
    }
    pub fn preview_restore_operation(
        &self,
        operation: &OperationId,
    ) -> Result<NativeRestorePreview> {
        Ok(self.check_restore(Target::View(operation))?.preview)
    }
    pub fn restore_step_guarded(
        &self,
        step: &StepId,
        path: Option<&str>,
        expected: &RestoreExpectation,
    ) -> Result<StepId> {
        let checked = self.check_restore(Target::Step(step, path))?;
        let source = self.accept_restore_capture(checked, expected, false)?;
        self.restore_step_from_state(
            &source,
            step,
            path,
            &scm_v1::materialize::NoMaterializationFaults,
        )
    }
    pub fn restore_operation_guarded(
        &self,
        operation: &OperationId,
        expected: &RestoreExpectation,
    ) -> Result<OperationId> {
        let checked = self.check_restore(Target::View(operation))?;
        let source = self.accept_restore_capture(checked, expected, true)?;
        self.restore_operation_from_state(&source, operation, OperationKind::Restore)
    }

    fn check_restore(&self, target: Target<'_>) -> Result<Checked> {
        let base = self.client().capture_base(self.worktree_id())?;
        let state = self.state()?;
        let selection = match target {
            Target::Step(step, path) => {
                let path = path.map(RepoPath::parse).transpose()?;
                let path = path.map(|path| path.as_str().to_owned());
                Selection {
                    step: step.clone(),
                    scope: serde_json::json!({"step":step,"path":path}),
                    path,
                }
            }
            Target::View(operation) => self.selected_view(&state, operation)?,
        };
        let checkout = CheckoutReader::open(
            state.worktree.checkout_root(),
            Some(state.worktree.filesystem_identity()),
        )?;
        let snapshot = self.capture_projection_streaming(&state, SnapshotLimits::streaming())?;
        let before = restore_projection::captured(&snapshot)?;
        let after = self.selected_projection(&selection, &before)?;
        // Refuse a damaged target, or a damaged Store copy of a displaced base
        // file, before any automatic capture. Only files the Store does not
        // hold yet are supplied by that capture instead.
        self.verify_changed_content(&before, &after, &self.files_to_store(&snapshot)?)?;
        let after_tree = scm_v1::checkout::projection_tree_id(&after)?;
        let paths: BTreeSet<_> = before
            .iter()
            .chain(&after)
            .map(|e| e.path.clone())
            .collect();
        let (physical, _) = checkout.capture_streaming(
            SnapshotLimits::streaming().into(),
            &paths,
            &mut |_| Ok(()),
            &mut || Ok(()),
        )?;
        let collisions = collisions(&checkout, &before, &after, &physical)?;
        // Ignore extra target collisions for this equality, but reject changes
        // to any file participating in the original projection during preview.
        let captured = physical.iter().filter(|e| at(&before, &e.path).is_some());
        if captured.ne(before.iter()) || self.client().capture_base(self.worktree_id())? != base {
            return Err(NativeClientError::StaleCapture);
        }
        let digest = canonical_json(
            &serde_json::json!({"scope":selection.scope,"after":after_tree,
            "view":state.view.id(),"filesystemIdentity":checkout.identity()}),
        )?;
        let expected = RestoreExpectation {
            operation_id: state.operation.id().clone(),
            worktree_id: self.worktree_id().clone(),
            projection: snapshot.root_tree_id().clone(),
            plan_digest: blake3::hash(&digest).to_hex().to_string(),
        };
        Ok(Checked {
            preview: NativeRestorePreview {
                step_id: selection.step,
                path: selection.path,
                changes: restore_projection::preview_changes(self, &snapshot, &before, &after)?,
                collisions,
                expected,
            },
            state,
            base,
            snapshot,
        })
    }

    /// The Step this Worktree was on after `operation`, whose View must leave
    /// every other Worktree where it is.
    fn selected_view(&self, state: &WorkspaceState, operation: &OperationId) -> Result<Selection> {
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let target = reader
            .get_operation(operation)?
            .ok_or(NativeClientError::Missing("target Operation"))?;
        if target.space_id() != state.space.id() {
            return Err(NativeClientError::InvalidState(
                "target Operation belongs to another Space",
            ));
        }
        let view = reader
            .get_repository_view(target.resulting_view_id())?
            .ok_or(NativeClientError::Missing("target View"))?;
        let own = |worktree: &&WorktreeViewState| worktree.worktree_id() == self.worktree_id();
        let current = state.view.worktrees();
        if view.worktrees().len() != current.len()
            || !current
                .iter()
                .all(|worktree| own(&worktree) || view.worktrees().contains(worktree))
        {
            return Err(NativeClientError::InvalidState(
                "restore would affect another Worktree; acquire all leases first",
            ));
        }
        let step = view
            .worktrees()
            .iter()
            .find(own)
            .and_then(|worktree| worktree.base_step_id())
            .ok_or(NativeClientError::Missing("historical base Step"))?;
        Ok(Selection {
            step: step.clone(),
            path: None,
            scope: serde_json::json!({"operation":operation,"view":view.id()}),
        })
    }

    /// The whole folder once `selection` is restored over `before`.
    fn selected_projection(
        &self,
        selection: &Selection,
        before: &[CheckoutProjectionEntry],
    ) -> Result<Vec<CheckoutProjectionEntry>> {
        let mut after = self.read_step_projection(&selection.step)?;
        if let Some(path) = &selection.path {
            let prefix = format!("{path}/");
            let selected = |p: &str| p == path || p.starts_with(&prefix);
            after.retain(|e| selected(&e.path));
            after.extend(before.iter().filter(|e| !selected(&e.path)).cloned());
            after.sort_by(|a, b| a.path.cmp(&b.path));
        }
        scm_v1::checkout::validate_streaming_projection(&after)?;
        Ok(after)
    }

    /// The Files of `snapshot` that the Store does not hold yet.
    fn files_to_store(&self, snapshot: &PreparedSnapshot) -> Result<BTreeSet<FileId>> {
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let mut files = BTreeSet::new();
        for object in snapshot.objects() {
            if let CanonicalObject::FileManifest(manifest) = object {
                if !reader.file_present_metadata(manifest.file_id())? {
                    files.insert(manifest.file_id().clone());
                }
            }
        }
        Ok(files)
    }

    fn accept_restore_capture(
        &self,
        checked: Checked,
        expected: &RestoreExpectation,
        allow_conflicted: bool,
    ) -> Result<WorkspaceState> {
        if &checked.preview.expected != expected {
            return Err(NativeClientError::StaleCapture);
        }
        if !checked.preview.collisions.is_empty() {
            return Err(NativeClientError::InvalidState(
                "restore has checkout collisions; preserve these paths before retrying",
            ));
        }
        let worktree = checked
            .state
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("current Worktree state"))?;
        let operation = if allow_conflicted && worktree.status() == WorktreeStatus::Conflicted {
            if worktree.materialized_tree_id() != Some(checked.snapshot.root_tree_id()) {
                return Err(NativeClientError::StaleCapture);
            }
            checked.state.operation.id().clone()
        } else {
            // Crucially, never rescan here: only the bytes bound by the preview
            // may be captured. The Store checks this exact CaptureBase by CAS.
            let capture = self.client().prepare_capture_with_reason(
                &checked.base,
                checked.snapshot,
                MutationStamp::fresh()?,
                CaptureReason::BeforeOperation,
            )?;
            match capture {
                CapturePlan::Unchanged { .. } => checked.state.operation.id().clone(),
                CapturePlan::Change(change) => {
                    let operation = change
                        .batch()
                        .entity_records()
                        .iter()
                        .find_map(|e| match e {
                            EntityRecord::Operation(operation) => Some(operation.id().clone()),
                            _ => None,
                        })
                        .ok_or(NativeClientError::Missing("prepared capture Operation"))?;
                    self.client().accept(&change)?;
                    operation
                }
            }
        };
        let source = self.state()?;
        if source.operation.id() != &operation {
            return Err(NativeClientError::StaleCapture);
        }
        Ok(source)
    }
}

impl RestoreCollision {
    fn new(path: &str, reason: &'static str) -> Self {
        Self {
            path: path.to_owned(),
            reason,
        }
    }
}

/// The entry of `path` in a projection, which is sorted.
fn at<'e>(
    projection: &'e [CheckoutProjectionEntry],
    path: &str,
) -> Option<&'e CheckoutProjectionEntry> {
    let found = projection.binary_search_by(|entry| entry.path.as_str().cmp(path));
    found.ok().map(|index| &projection[index])
}

/// What stands in the folder where only `after` has a file, `physical` being
/// the files found there, and what this platform cannot write.
fn collisions(
    checkout: &CheckoutReader,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
    physical: &[CheckoutProjectionEntry],
) -> Result<Vec<RestoreCollision>> {
    let untracked: BTreeSet<&str> = physical
        .iter()
        .map(|entry| entry.path.as_str())
        .filter(|path| at(before, path).is_none())
        .collect();
    let inside = checkout.untracked_obstructions_projection(
        before,
        after,
        SnapshotLimits::streaming().into(),
    )?;
    let named = |reason| move |path: &str| RestoreCollision::new(path, reason);
    let inside = inside.iter().map(String::as_str);
    let changed = after
        .iter()
        .filter(|entry| at(before, &entry.path) != Some(entry));
    Ok(untracked
        .iter()
        .copied()
        .map(named("ignored_untracked_target"))
        .chain(
            inside
                .filter(|path| !untracked.contains(path))
                .map(named("ignored_untracked_directory_content")),
        )
        .chain(changed.filter_map(unsupported))
        .collect())
}

/// Why this platform cannot write `entry`, if it cannot.
fn unsupported(entry: &CheckoutProjectionEntry) -> Option<RestoreCollision> {
    let reason = match entry.content {
        CheckoutProjectionContent::Symlink { .. } if !cfg!(target_os = "linux") => {
            "symlink_materialization_unsupported"
        }
        CheckoutProjectionContent::File {
            executable: true, ..
        } if cfg!(windows) => "executable_bit_materialization_unsupported",
        _ => return None,
    };
    Some(RestoreCollision::new(&entry.path, reason))
}
