//! Captures the folder of a Workspace as a new Step.
use super::filesystem::{open_folder, IndexedCapture, NextIndex, PendingProjection};
use super::restore::retry_if;
use super::worktree_operations::{check_ready, own_worktree};
use super::*;
use layrs_core::scm::{CaptureReason, StepId, TreeId};
use layrs_store::scm::{ScmReader, StoreError};
use layrs_store_local::perf;
use layrs_store_local::scm_v1::{
    change_index::ChangeIndex,
    checkout::{self, CheckoutProjectionEntry, Listings, Passes},
    materialize::undo_stopped_moves,
    status_view::StatusView,
    FileRecordRefs, NativeScmReader, NativeStoreOpen,
};
use std::path::Path;

/// What a capture reads before it scans the folder.
pub(super) struct BeforeScan {
    pub(super) projection: Vec<CheckoutProjectionEntry>,
    /// The Tree it is the projection of, when known without computing it.
    pub(super) tree: Option<TreeId>,
    pub(super) refs: Option<FileRecordRefs>,
    pub(super) damaged: bool,
    pub(super) listings: Option<Listings>,
}

/// A shared Store session, and the state read in it (`open_session`).
type OpenedSession = (NativeStoreOpen, WorkspaceState);

impl NativeWorkspace {
    pub fn capture(&self) -> Result<CapturePlan> {
        self.capture_with_reason(CaptureReason::ManualSnapshot)
    }

    pub fn capture_with_reason(&self, reason: CaptureReason) -> Result<CapturePlan> {
        self.capture_recording(reason, None)
    }

    /// `capture` continuing the shared session in which discovery read
    /// `state` (`discover_session`): its reads before the scan come from that
    /// session instead of a new one, which is released before the folder is
    /// read, as the capture's own would be.
    pub fn capture_in(&self, store: NativeStoreOpen, state: WorkspaceState) -> Result<CapturePlan> {
        self.capture_recording(CaptureReason::ManualSnapshot, Some((store, state)))
    }

    /// Captures the folder, then answers the state after it and what `make`
    /// makes there. `make` sees the state before first: input it refuses
    /// captures nothing.
    pub(super) fn capture_to_make<T>(
        &self,
        reason: CaptureReason,
        make: impl Fn(&WorkspaceState) -> Result<T>,
    ) -> Result<(WorkspaceState, T)> {
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        make(&state)?;
        self.capture_recording(reason, Some((store, state)))?;
        let state = self.state()?;
        let made = make(&state)?;
        Ok((state, made))
    }

    fn capture_recording(
        &self,
        reason: CaptureReason,
        opened: Option<OpenedSession>,
    ) -> Result<CapturePlan> {
        let before_rewrite = matches!(
            reason,
            CaptureReason::BeforeOperation
                | CaptureReason::BeforeLayerSwitch
                | CaptureReason::BeforeWorktreeSwitch
        );
        Capture {
            before_rewrite,
            ..Capture::new(self, reason)
        }
        .run(opened)
    }

    /// Reads every file, and rebuilds the change index of this Worktree
    /// (ADR 0025) from what this capture proves: `--full`.
    pub fn capture_verifying_all(&self, reason: CaptureReason) -> Result<CapturePlan> {
        Capture {
            index: Some(ChangeIndex::empty(&self.worktree_id)),
            passes: Passes::Equal,
            before_rewrite: true,
            ..Capture::new(self, reason)
        }
        .run(None)
    }

    /// Before a restore, in a folder just read as the Tree `folder` from `base`:
    /// reads every file again, once, and records nothing if either changed.
    pub(super) fn capture_expected(
        &self,
        base: &CaptureBase,
        folder: &TreeId,
    ) -> Result<CapturePlan> {
        Capture {
            index: Some(ChangeIndex::empty(&self.worktree_id)),
            before_rewrite: true,
            expected: Some((base, folder)),
            ..Capture::new(self, CaptureReason::BeforeOperation)
        }
        .run(None)
    }

    /// Before a physical Room's folder is deleted: the passes of
    /// `capture_verifying_all`, but trusting the change index's proven entries
    /// as git trusts its index (exact stat match; racy and unproven entries
    /// are read). Without an index, every file is read. Continues the session
    /// that opened this Workspace, as `capture_in` does.
    pub fn capture_before_deletion(
        &self,
        reason: CaptureReason,
        store: NativeStoreOpen,
        state: WorkspaceState,
    ) -> Result<CapturePlan> {
        Capture {
            passes: Passes::Equal,
            before_rewrite: true,
            ..Capture::new(self, reason)
        }
        .run(Some((store, state)))
    }

    /// Every physical folder, the project's own included, keeps a change
    /// index (ADR 0025); one without yet gets an empty one, which its next
    /// capture fills. A cache: if it cannot be written, captures read every
    /// file.
    fn change_index(&self) -> ChangeIndex {
        ChangeIndex::load(self.store_root(), &self.worktree_id)
            .unwrap_or_else(|| ChangeIndex::empty(&self.worktree_id))
    }

    /// Records what the first capture of the folder `root` proved, so the next
    /// commands read neither its files nor its Trees. Caches: a failure only
    /// makes the next command read more.
    pub(super) fn record_first_capture(
        &self,
        root: &Path,
        step: &StepId,
        next: Option<NextIndex>,
        pending: Option<PendingProjection>,
    ) {
        let store_root = self.store_root();
        let mut index = ChangeIndex::empty(&self.worktree_id);
        index.restore_margin(root);
        record_index(store_root, next, &index, pending.as_ref(), step);
        if let Some(mut pending) = pending {
            // Its files are named by their records in the pack just written.
            pending.refs = self
                .open_store()
                .ok()
                .and_then(|store| NativeScmReader::new(&store).ok()?.file_record_refs().ok());
            pending.save(store_root);
        }
    }

    /// Whether a registered pack of this Workspace's Store cannot be read.
    pub fn store_has_unreadable_pack(&self) -> Result<bool> {
        let store = self.open_store()?;
        Ok(NativeScmReader::new(&store)?.catalog_damaged()?)
    }

    /// `error`, unless the Store has an unreadable pack: a writer's refusal
    /// then only means "not provable", so it also names the remedy.
    pub(super) fn explain_unreadable(&self, error: NativeClientError) -> NativeClientError {
        // Content the folder may still hold (a closure, a missing object)
        // can be stored again by a full capture; a Step of the history
        // cannot: only repair (or a server) brings it back.
        let remedy = match &error {
            NativeClientError::Store(StoreError::NotFound { kind, .. })
                if kind.starts_with("Step") =>
            {
                "it held part of this history: the Store needs repair"
            }
            NativeClientError::Store(
                StoreError::AdmissionRejected { .. } | StoreError::NotFound { .. },
            )
            | NativeClientError::Missing(_) => {
                "`layrs step --full` stores again what this folder still holds"
            }
            _ => return error,
        };
        if !self.store_has_unreadable_pack().unwrap_or(false) {
            return error;
        }
        NativeClientError::InvalidSnapshot(format!(
            "{error}. A registered pack of this Store cannot be read: {remedy}"
        ))
    }

    /// Whether the status view proves the folder still equal to `step`, the
    /// base just read, and what it listed to tell. No view, one bound to
    /// another Step, or any error proves nothing: the scan decides.
    fn view_proves_clean(&self, state: &WorkspaceState, step: &StepId) -> (bool, Option<Listings>) {
        let view = StatusView::load(self.store_root(), self.worktree_id.as_str());
        let Some(view) = view.filter(|view| view.step() == Some(step.as_str())) else {
            return (false, None);
        };
        let listings = Listings::default();
        let clean = open_folder(state)
            .and_then(|checkout| Ok(view.proves_clean(&checkout, &listings)?))
            .unwrap_or(false);
        (clean, Some(listings))
    }
}

/// One capture, across its attempts.
struct Capture<'a> {
    workspace: &'a NativeWorkspace,
    reason: CaptureReason,
    /// Its change index, once loaded: beside the base.
    index: Option<ChangeIndex>,
    /// Before a deletion, two equal ones: a change during a single one would be
    /// lost.
    passes: Passes,
    /// The folder is about to be rewritten or deleted, and may hold the last
    /// copy of what an unreadable pack held: every file is then read, and what
    /// the Store cannot prove must be stored again.
    before_rewrite: bool,
    /// The only state it may start from, and the only Tree it may then record,
    /// in its only attempt.
    expected: Option<(&'a CaptureBase, &'a TreeId)>,
}

/// What one attempt will accept, and record with it.
struct Attempt {
    plan: CapturePlan,
    next: Option<NextIndex>,
    pending: Option<PendingProjection>,
}

impl<'a> Capture<'a> {
    /// One that trusts the change index, and records whatever it finds.
    fn new(workspace: &'a NativeWorkspace, reason: CaptureReason) -> Self {
        Self {
            workspace,
            reason,
            index: None,
            passes: Passes::Single,
            before_rewrite: false,
            expected: None,
        }
    }

    /// `opened` serves the first attempt's reads before the scan; a retry
    /// opens its own session.
    fn run(mut self, mut opened: Option<OpenedSession>) -> Result<CapturePlan> {
        let _span = perf::span("capture.total");
        let (workspace, is_bound) = (self.workspace, self.expected.is_some());
        let attempt = || self.attempt(opened.take());
        let again = |failure: &_| Ok(!is_bound && workspace.is_overtaken(failure)?);
        retry_if(attempt, again).map_err(|failure| workspace.explain_unreadable(failure))
    }

    fn attempt(&mut self, opened: Option<OpenedSession>) -> Result<CapturePlan> {
        let Attempt {
            plan,
            next,
            pending,
        } = self.prepare(opened, MutationStamp::fresh)?;
        match &plan {
            CapturePlan::Change(change) => self.accept(change, next, pending.as_ref())?,
            CapturePlan::Unchanged { step_id } => {
                if let Some(pending) = &pending {
                    pending.save(self.workspace.store_root());
                }
                self.record_index(next, pending.as_ref(), step_id);
            }
        }
        Ok(plan)
    }

    /// `stamp` is taken once the folder is read: the Step is dated from then.
    fn prepare(
        &mut self,
        opened: Option<OpenedSession>,
        stamp: impl FnOnce() -> Result<MutationStamp>,
    ) -> Result<Attempt> {
        let _span = perf::span("capture.prepare");
        let workspace = self.workspace;
        // Everything read before the scan comes from one shared session.
        let (store, state) = match opened {
            Some(opened) => opened,
            None => {
                let store = workspace.open_store()?;
                let state = workspace.state_with(&store)?;
                (store, state)
            }
        };
        let step = super::references::base_step(&state)?;
        undo_stopped_moves(&workspace.checkout_target(), &store, || {
            workspace.read_step_projection_with(&store, state.space.id(), &step)
        })?;
        let base = workspace
            .client
            .capture_base_with(&store, &workspace.worktree_id)?;
        if self.expected.is_some_and(|(expected, _)| expected != &base) {
            return Err(NativeClientError::StaleCapture);
        }
        // Before the folder is read too: nothing is stored of what is then refused.
        check_ready(own_worktree(&state)?)?;
        let base_root = NativeScmReader::new(&store)?
            .get_step(&step)?
            .ok_or(NativeClientError::Missing("base Step"))?
            .root_tree_id()
            .clone();
        let captured = match self.read_for_scan(store, &state, &step, &base_root)? {
            None => {
                perf::count("status_view.decided", 1);
                IndexedCapture::unchanged(base_root)
            }
            Some(read) => {
                let index = self.index.get_or_insert_with(|| workspace.change_index());
                // The index does not prove that the Store holds what it
                // vouches for.
                if read.damaged && self.before_rewrite {
                    index.clear();
                }
                if index.is_empty() {
                    index.restore_margin(&workspace.checkout_root()?);
                }
                workspace.capture_projection_indexed(
                    &state,
                    &base_root,
                    read,
                    index,
                    self.passes,
                )?
            }
        };
        let root = captured.snapshot.root_tree_id();
        if self.expected.is_some_and(|(_, expected)| expected != root) {
            return Err(NativeClientError::StaleCapture);
        }
        let plan = workspace.client.prepare_capture_recovering(
            captured.session,
            &base,
            captured.snapshot,
            stamp()?,
            self.reason,
            self.before_rewrite,
        )?;
        Ok(Attempt {
            plan,
            next: captured.next,
            pending: captured.pending,
        })
    }

    /// `None` if there is nothing to scan: a capture that just records content
    /// asks the status view meanwhile, and it proved the folder unchanged. The
    /// change index is loaded meanwhile too.
    fn read_for_scan(
        &mut self,
        store: NativeStoreOpen,
        state: &WorkspaceState,
        step: &StepId,
        base_root: &TreeId,
    ) -> Result<Option<BeforeScan>> {
        let workspace = self.workspace;
        std::thread::scope(|scope| {
            let viewing = (!self.before_rewrite)
                .then(|| scope.spawn(|| workspace.view_proves_clean(state, step)));
            let loading = self
                .index
                .is_none()
                .then(|| scope.spawn(|| workspace.change_index()));
            let reader = NativeScmReader::new(&store)?;
            let projection =
                workspace.read_step_projection_once_with(&store, state.space.id(), step)?;
            // Derived data only: without them, the new projection names its
            // files by id.
            let refs = reader.file_record_refs().ok();
            // Then an unchanged capture still builds what it read, to store
            // again what the Store cannot prove.
            let damaged = reader.catalog_damaged()?;
            drop(reader);
            // No Store lock is held while the folder is read.
            drop(store);
            let tree = checkout::known_projection_tree_id(&projection);
            let (clean, listings) = viewing
                .and_then(|viewing| viewing.join().ok())
                .unwrap_or_default();
            // The scan would find the projection's Tree: nothing changed if
            // that is the base's.
            if clean && !damaged && tree.as_ref() == Some(base_root) {
                // As after a scan that finds the base: `room new` reads it.
                workspace.memoize_projection(state.space.id(), step, projection);
                return Ok(None);
            }
            if let Some(loading) = loading {
                self.index = loading.join().ok();
            }
            Ok(Some(BeforeScan {
                projection,
                tree,
                refs,
                damaged,
                listings,
            }))
        })
    }

    /// Accepts `change`, and meanwhile records the new Tree's projection and
    /// the next change index, whose cost follows the checkout. If the
    /// acceptance then fails, these caches are bound to a Tree the Store never
    /// admitted: a miss for the next command.
    fn accept(
        &self,
        change: &PreparedMutation,
        next: Option<NextIndex>,
        pending: Option<&PendingProjection>,
    ) -> Result<()> {
        let _span = perf::span("capture.accept");
        std::thread::scope(|scope| {
            if let Some(pending) = pending {
                scope.spawn(|| pending.save(self.workspace.store_root()));
            }
            if next.is_some() {
                scope.spawn(|| self.record_index(next, pending, change.step_id()));
            }
            match self.expected {
                // It holds only on the references it was made for.
                Some(_) => self.workspace.client.accept(change),
                None => self.workspace.client.record(change),
            }
        })?;
        Ok(())
    }

    fn record_index(
        &self,
        next: Option<NextIndex>,
        pending: Option<&PendingProjection>,
        step: &StepId,
    ) {
        if let Some(previous) = &self.index {
            record_index(self.workspace.store_root(), next, previous, pending, step);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl super::NativeClient {
    /// What `capture` prepares, and does not accept, for tests.
    pub fn prepare_disk_capture(
        &self,
        worktree_id: &layrs_core::scm::WorktreeId,
        stamp: MutationStamp,
        reason: CaptureReason,
    ) -> Result<CapturePlan> {
        let workspace = NativeWorkspace::of(self.clone(), worktree_id.clone());
        let mut capture = Capture::new(&workspace, reason);
        Ok(capture.prepare(None, || Ok(stamp))?.plan)
    }
}

/// Records the change index that follows `previous`, bound to the root of
/// `step`. A cache: if it cannot be written, the next capture reads more.
fn record_index(
    store_root: &Path,
    next: Option<NextIndex>,
    previous: &ChangeIndex,
    pending: Option<&PendingProjection>,
    step: &StepId,
) {
    let Some(next) = next else { return };
    let _span = perf::span("capture.index_record");
    let mut next = next.build(previous, pending);
    debug_assert!(
        next.every_entry_bound(),
        "an unbound entry would vouch for content the Store may never receive"
    );
    next.set_base_step(step);
    // An idle capture that proved nothing new writes nothing.
    if !next.same_entries(previous) && next.save(store_root).is_err() {
        perf::count("capture.index_unsaved", 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_scm::temp_dir::TempDir;

    /// What changed since the folder was checked is not recorded.
    #[test]
    fn a_capture_records_nothing_but_what_is_expected() {
        let root = TempDir::new("expected-tree");
        std::fs::write(root.join("file"), "first").unwrap();
        let workspace = NativeWorkspace::initialize(&*root, "Expected").unwrap();
        let marker = workspace.create_marker("marker", "").unwrap();
        std::fs::write(root.join("file"), "checked").unwrap();
        let state = workspace.state().unwrap();
        let folder = workspace.observe_folder(&state, Passes::Equal).unwrap();
        let checked = checkout::projection_tree_id(&folder).unwrap();
        let base = || workspace.client.capture_base(&workspace.worktree_id);
        let refused = |before: &CaptureBase| {
            let current = base().unwrap();
            let refused = workspace.capture_expected(before, &checked);
            assert!(matches!(refused, Err(NativeClientError::StaleCapture)));
            assert!(base().unwrap() == current);
        };

        let before = base().unwrap();
        std::fs::write(root.join("file"), "changed").unwrap();
        refused(&before);
        std::fs::write(root.join("file"), "checked").unwrap();
        // Another command came between, and changed no file.
        workspace.hide_marker(marker.id()).unwrap();
        refused(&before);

        let captured = workspace.capture_expected(&base().unwrap(), &checked);
        assert!(matches!(captured, Ok(CapturePlan::Change(_))));
    }
}
