//! Read-only restore previews and optimistic guards. The folder is captured once
//! it is known to hold what the preview saw; checkout writes still pass the
//! materializer's lock and CAS.
use super::Result;
use super::*;
use crate::native_scm::{
    filesystem::{file_ids, open_folder, tracked},
    projection::verify_changed_content,
    references::base_step,
    restore::read_entries,
    worktree_operations::{own_worktree, EDITS_ON_A_CONFLICT},
};
use layrs_core::scm::*;
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::{
    self,
    checkout::{
        CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader, Passes, TrustedCapture,
    },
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
/// What a target names, and what the digest of its plan says of it.
struct Selection {
    step: StepId,
    path: Option<RepoPath>,
    scope: serde_json::Value,
}
/// A restore checked in the folder, and what this one will hold.
struct Checked {
    after: Vec<CheckoutProjectionEntry>,
    collisions: Vec<RestoreCollision>,
    expected: RestoreExpectation,
}

impl NativeWorkspace {
    pub fn preview_restore_step(
        &self,
        step: &StepId,
        path: Option<&str>,
    ) -> Result<NativeRestorePreview> {
        self.preview_restore(Target::Step(step, path))
    }
    pub fn preview_restore_operation(
        &self,
        operation: &OperationId,
    ) -> Result<NativeRestorePreview> {
        self.preview_restore(Target::View(operation))
    }
    fn preview_restore(&self, target: Target<'_>) -> Result<NativeRestorePreview> {
        self.retry(|| {
            let (base, state) = self.start_restore()?;
            let (files, selection) = self.select(&state, &target)?;
            let before = self.observe_folder(&state, Passes::Single)?;
            let checked = self.check_restore(&base, &state, &before, files, &selection)?;
            Ok(NativeRestorePreview {
                changes: self.preview_changes(&state, &before, &checked.after)?,
                step_id: selection.step,
                path: selection.path.map(|path| path.to_string()),
                collisions: checked.collisions,
                expected: checked.expected,
            })
        })
    }
    pub fn restore_step_guarded(
        &self,
        step: &StepId,
        path: Option<&str>,
        expected: &RestoreExpectation,
    ) -> Result<RestoredStep> {
        let target = Target::Step(step, path);
        let (before, source) = self.capture_to_restore(target, expected)?;
        let captured = base_step(&source)?;
        let faults = &scm_v1::materialize::NoMaterializationFaults;
        Ok(RestoredStep {
            step_id: self.restore_step_from_state(&source, step, path, faults)?,
            captured_step_id: (captured != before).then_some(captured),
        })
    }
    pub fn restore_operation_guarded(
        &self,
        operation: &OperationId,
        expected: &RestoreExpectation,
    ) -> Result<RestoredView> {
        let target = Target::View(operation);
        let (before, source) = self.capture_to_restore(target, expected)?;
        let after = self.view_after(&source, operation)?;
        self.show_view(&before, &source, after, OperationKind::Restore)
    }

    /// What a restore starts from, read before the folder.
    fn start_restore(&self) -> Result<(CaptureBase, WorkspaceState)> {
        let store = self.session_store()?;
        let base = self
            .client()
            .capture_base_with(&store, self.worktree_id())?;
        Ok((base, self.state_with(&store)?))
    }

    /// The files that `target` names: a wrong one is refused before the folder is
    /// read.
    fn select(
        &self,
        state: &WorkspaceState,
        target: &Target<'_>,
    ) -> Result<(Vec<CheckoutProjectionEntry>, Selection)> {
        let (step, path, scope) = match target {
            Target::Step(step, path) => {
                let path = path.map(RepoPath::parse).transpose()?;
                let scope = serde_json::json!({"step":step,"path":path});
                ((*step).clone(), path, scope)
            }
            Target::View(operation) => {
                let (view, step) = self.view_after(state, operation)?;
                let scope = serde_json::json!({"operation":operation,"view":view.id()});
                (step, None, scope)
            }
        };
        let files = self.read_step_projection(&step)?;
        Ok((files, Selection { step, path, scope }))
    }

    /// Checks a restore of `selection`, a Step of `files`, in the folder, which
    /// holds `before`: it is read again.
    fn check_restore(
        &self,
        base: &CaptureBase,
        state: &WorkspaceState,
        before: &[CheckoutProjectionEntry],
        files: Vec<CheckoutProjectionEntry>,
        selection: &Selection,
    ) -> Result<Checked> {
        let checkout = open_folder(state)?;
        let after = restore_projection::selected(before, files, selection.path.as_ref())?;
        let after_tree = scm_v1::checkout::projection_tree_id(&after)?;
        // Refused before any automatic capture.
        for entry in diff::changes(before, &after).filter_map(|(_, new)| new) {
            refuse_metadata(&entry.path)?;
        }
        verify_content(&self.open_store()?, before, &after)?;
        let TrustedCapture { entries, .. } = checkout.observe(
            &[&*tracked(before), &*tracked(&after)],
            Some(before),
            None,
            Passes::Equal,
        )?;
        // Only where `after` alone has a file may the folder hold more.
        let mut untracked = BTreeSet::new();
        for change in diff::changes(before, &entries) {
            let (None, Some(found)) = change else {
                return Err(NativeClientError::StaleCapture);
            };
            untracked.insert(found.path.as_str());
        }
        let collisions = collisions(&checkout, before, &after, &untracked)?;
        if &self.client().capture_base(self.worktree_id())? != base {
            return Err(NativeClientError::StaleCapture);
        }
        let digest = canonical_json(
            &serde_json::json!({"scope":selection.scope,"after":after_tree,
            "view":state.view.id(),"filesystemIdentity":checkout.identity()}),
        )?;
        let expected = RestoreExpectation {
            operation_id: state.operation.id().clone(),
            worktree_id: self.worktree_id().clone(),
            projection: scm_v1::checkout::projection_tree_id(before)?,
            plan_digest: blake3::hash(&digest).to_hex().to_string(),
        };
        Ok(Checked {
            after,
            collisions,
            expected,
        })
    }

    /// What a restore to `after` changes in the folder, which holds `before`, with
    /// the text if that is few files: read again there, and in the Store.
    fn preview_changes(
        &self,
        state: &WorkspaceState,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
    ) -> Result<Vec<NativeFileChange>> {
        let (before, after) = &diff::differing(before, after);
        if !diff::text_is_shown(before, after) {
            return Ok(diff::diff_projection_entries(before, after));
        }
        let restored = read_entries(&*self.session_store()?, after)?;
        let current = open_folder(state)?.read_observed(before)?;
        Ok(diff::diff_entries(&current, &restored))
    }

    /// Captures the folder before a restore of `target`, if both are still as
    /// `expected`: nothing is stored before that is known. A folder that changes
    /// from then on is refused too, and what was stored of it stays without a Step.
    /// Returns the Step the folder stood on, and the state after the capture.
    fn capture_to_restore(
        &self,
        target: Target<'_>,
        expected: &RestoreExpectation,
    ) -> Result<(StepId, WorkspaceState)> {
        if self.worktree_id() != &expected.worktree_id {
            return Err(NativeClientError::StaleCapture);
        }
        let captured = self.retry(|| {
            let Some((base, state)) = self.check_expected(&target, expected)? else {
                return Ok(None);
            };
            let worktree = own_worktree(&state)?;
            // On a conflict there is nothing to capture: the folder must be as the
            // conflict left it.
            if worktree.status() == WorktreeStatus::Conflicted && matches!(target, Target::View(_))
            {
                if worktree.materialized_tree_id() != Some(&expected.projection) {
                    return Err(NativeClientError::Refused(EDITS_ON_A_CONFLICT.into()));
                }
                return Ok(Some((state, false)));
            }
            let plan = self.capture_expected(&base, &expected.projection)?;
            Ok(Some((state, matches!(plan, CapturePlan::Change(_)))))
        })?;
        let (state, is_captured) = captured.ok_or(NativeClientError::StaleCapture)?;
        let before = base_step(&state)?;
        if !is_captured {
            return Ok((before, state));
        }
        let source = self.state()?;
        if source.operation.parent_operation_ids().first() != Some(state.operation.id()) {
            return Err(NativeClientError::StaleCapture);
        }
        Ok((before, source))
    }

    /// What a restore of `target` starts from, `None` once it is no longer as
    /// `expected`.
    fn check_expected(
        &self,
        target: &Target<'_>,
        expected: &RestoreExpectation,
    ) -> Result<Option<(CaptureBase, WorkspaceState)>> {
        let (base, state) = self.start_restore()?;
        if state.operation.id() != &expected.operation_id {
            return Ok(None);
        }
        let (files, selection) = self.select(&state, target)?;
        let folder = self.observe_folder(&state, Passes::Single)?;
        let checked = self.check_restore(&base, &state, &folder, files, &selection)?;
        if &checked.expected != expected {
            return Ok(None);
        }
        if !checked.collisions.is_empty() {
            return Err(NativeClientError::InvalidState(
                "restore has checkout collisions; preserve these paths before retrying",
            ));
        }
        Ok(Some((base, state)))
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

/// Refuses a damaged target, or a damaged Store copy of a file of `before` that
/// `after` displaces. One that the Store does not hold yet is left to the
/// capture which stores it.
fn verify_content(
    store: &scm_v1::NativeStoreOpen,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> Result<()> {
    let reader = NativeScmReader::new(store)?;
    let displaced = diff::changes(before, after).filter_map(|(old, _)| old);
    let files: Vec<_> = file_ids(displaced).collect();
    let held = reader.files_present_metadata(&files)?;
    let missing = files.into_iter().filter(|id| !held.contains(*id));
    verify_changed_content(&reader, before, after, &missing.cloned().collect(), true)
}

/// What stands in the folder where only `after` has a file, `untracked` being
/// the files found there, and what this platform cannot write.
fn collisions(
    checkout: &CheckoutReader,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
    untracked: &BTreeSet<&str>,
) -> Result<Vec<RestoreCollision>> {
    let inside = checkout.untracked_obstructions(&*tracked(before), after)?;
    let named = |reason| move |path: &str| RestoreCollision::new(path, reason);
    let inside = inside.iter().map(String::as_str);
    let changed = diff::changes(before, after).filter_map(|(_, new)| new);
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
