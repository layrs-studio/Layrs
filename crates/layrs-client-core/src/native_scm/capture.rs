//! Captures the folder of a Workspace as a new Step.
use super::filesystem::{IndexedCapture, NextIndex, PendingProjection};
use super::*;
use layrs_core::scm::{CaptureReason, StepId, TreeId, Worktree};
use layrs_store::scm::{ScmReader, StoreError};
use layrs_store_local::perf;
use layrs_store_local::scm_v1::{
    change_index::ChangeIndex,
    checkout::{self, CheckoutProjectionEntry, CheckoutReader, Listings},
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
    index: Option<ChangeIndex>,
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
        let index = if self.change_index_enabled() {
            Index::ToLoad
        } else {
            Index::Unused
        };
        let before_rewrite = matches!(
            reason,
            CaptureReason::BeforeOperation
                | CaptureReason::BeforeLayerSwitch
                | CaptureReason::BeforeWorktreeSwitch
        );
        Capture {
            workspace: self,
            reason,
            index,
            single_pass: true,
            before_rewrite,
        }
        .run(opened)
    }

    /// Reads every file even when this Worktree has a change index (ADR 0025),
    /// which is rebuilt from what this capture proves: `--full`.
    pub fn capture_verifying_all(&self, reason: CaptureReason) -> Result<CapturePlan> {
        let index = match ChangeIndex::load(self.store_root(), &self.worktree_id) {
            Some(mut index) => {
                index.clear();
                Index::Loaded(index)
            }
            None => Index::Unused,
        };
        self.capture_verifying(reason, index, None)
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
        self.capture_verifying(reason, Index::ToLoad, Some((store, state)))
    }

    fn capture_verifying(
        &self,
        reason: CaptureReason,
        index: Index,
        opened: Option<OpenedSession>,
    ) -> Result<CapturePlan> {
        Capture {
            workspace: self,
            reason,
            index,
            single_pass: false,
            before_rewrite: true,
        }
        .run(opened)
    }

    /// Every physical folder, the project's own included, keeps a change
    /// index (ADR 0025); one without yet gets an empty one, which its next
    /// capture fills. A cache: if it cannot be created, captures read every
    /// file.
    fn change_index_enabled(&self) -> bool {
        ChangeIndex::is_enabled(self.store_root(), &self.worktree_id)
            || self.checkout_root().is_ok_and(|root| {
                ChangeIndex::enable(self.store_root(), &self.worktree_id, &root).is_ok()
            })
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
        if ChangeIndex::enable(store_root, &self.worktree_id, root).is_ok() {
            if let Some(index) = ChangeIndex::load(store_root, &self.worktree_id) {
                record_index(store_root, next, &index, pending.as_ref(), step);
            }
        }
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
    fn view_proves_clean(&self, worktree: &Worktree, step: &StepId) -> (bool, Option<Listings>) {
        let view = StatusView::load(self.store_root(), self.worktree_id.as_str());
        let Some(view) = view.filter(|view| view.step() == Some(step.as_str())) else {
            return (false, None);
        };
        let listings = Listings::default();
        let clean = CheckoutReader::open(
            worktree.checkout_root(),
            Some(worktree.filesystem_identity()),
        )
        .and_then(|checkout| view.proves_clean(&checkout, &listings))
        .unwrap_or(false);
        (clean, Some(listings))
    }
}

/// The change index of a capture.
enum Index {
    /// Every file is read, and nothing recorded.
    Unused,
    /// Read beside the base.
    ToLoad,
    Loaded(ChangeIndex),
}

/// One capture, across its attempts.
struct Capture<'a> {
    workspace: &'a NativeWorkspace,
    reason: CaptureReason,
    index: Index,
    /// One pass, for a capture that only records content. Before a deletion,
    /// two equal passes: a change during a single one would be lost.
    single_pass: bool,
    /// The folder is about to be rewritten or deleted, and may hold the last
    /// copy of what an unreadable pack held: every file is then read, and what
    /// the Store cannot prove must be stored again.
    before_rewrite: bool,
}

/// What one attempt will accept, and record with it.
struct Attempt {
    plan: CapturePlan,
    next: Option<NextIndex>,
    pending: Option<PendingProjection>,
}

impl Capture<'_> {
    /// `opened` serves the first attempt's reads before the scan; a retry
    /// opens its own session.
    fn run(mut self, mut opened: Option<OpenedSession>) -> Result<CapturePlan> {
        let _span = perf::span("capture.total");
        for _ in 0..8 {
            match self.attempt(opened.take()) {
                Err(
                    NativeClientError::StaleCapture
                    | NativeClientError::Store(StoreError::CasMismatch { .. }),
                ) => {}
                Err(error) => return Err(self.workspace.explain_unreadable(error)),
                Ok(plan) => return Ok(plan),
            }
        }
        Err(NativeClientError::StaleCapture)
    }

    fn attempt(&mut self, opened: Option<OpenedSession>) -> Result<CapturePlan> {
        let Attempt {
            plan,
            next,
            pending,
        } = self.prepare(opened)?;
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

    fn prepare(&mut self, opened: Option<OpenedSession>) -> Result<Attempt> {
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
        if matches!(self.index, Index::Unused) {
            drop(store);
            return self.prepare_without_index();
        }
        let base = workspace
            .client
            .capture_base_with(&store, &workspace.worktree_id)?;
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
            Some(mut read) => {
                if let Some(index) = read.index.take() {
                    self.index = Index::Loaded(index);
                }
                let Index::Loaded(index) = &mut self.index else {
                    return self.prepare_without_index();
                };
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
                    self.single_pass,
                )?
            }
        };
        let plan = workspace.client.prepare_capture_recovering(
            captured.session,
            &base,
            captured.snapshot,
            MutationStamp::fresh()?,
            self.reason,
            self.before_rewrite,
        )?;
        Ok(Attempt {
            plan,
            next: captured.next,
            pending: captured.pending,
        })
    }

    fn prepare_without_index(&self) -> Result<Attempt> {
        let plan = self.workspace.client.prepare_disk_capture(
            &self.workspace.worktree_id,
            SnapshotLimits::streaming(),
            MutationStamp::fresh()?,
            self.reason,
            self.before_rewrite,
        )?;
        Ok(Attempt {
            plan,
            next: None,
            pending: None,
        })
    }

    /// `None` if there is nothing to scan: a capture that just records content
    /// asks the status view meanwhile, and it proved the folder unchanged.
    fn read_for_scan(
        &self,
        store: NativeStoreOpen,
        state: &WorkspaceState,
        step: &StepId,
        base_root: &TreeId,
    ) -> Result<Option<BeforeScan>> {
        let workspace = self.workspace;
        std::thread::scope(|scope| {
            let viewing = (!self.before_rewrite)
                .then(|| scope.spawn(|| workspace.view_proves_clean(&state.worktree, step)));
            let loading = matches!(self.index, Index::ToLoad).then(|| {
                scope.spawn(|| ChangeIndex::load(workspace.store_root(), &workspace.worktree_id))
            });
            let projection =
                workspace.read_step_projection_once_with(&store, state.space.id(), step)?;
            let reader = NativeScmReader::new(&store)?;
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
            Ok(Some(BeforeScan {
                projection,
                tree,
                refs,
                damaged,
                listings,
                index: loading.and_then(|loading| loading.join().ok().flatten()),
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
            self.workspace.client.record(change)
        })?;
        Ok(())
    }

    fn record_index(
        &self,
        next: Option<NextIndex>,
        pending: Option<&PendingProjection>,
        step: &StepId,
    ) {
        if let Index::Loaded(previous) = &self.index {
            record_index(self.workspace.store_root(), next, previous, pending, step);
        }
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
