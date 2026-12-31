use super::Result;
use super::{
    prepare,
    references::{admitted_step, base_step, layer_heads},
    undo::is_captured_first,
    worktree_operations::{
        moved_heads, next_view, own_worktree, ready_on, view_on_step, Frontier, EDITS_ON_A_CONFLICT,
    },
    *,
};
use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::{
    self,
    checkout::{projection_tree_id, CheckoutContent, CheckoutEntry, CheckoutProjectionEntry},
    materialize::{FileSource, MaterializationFaults, NoMaterializationFaults, StageContent},
    NativeScmReader,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// What an Operation does to the folder and to the View.
pub(super) struct Transition<'a> {
    pub stamp: MutationStamp,
    /// The projection of the base Step, which the folder holds, and the one it
    /// moves to. `None`: the folder stays as it is.
    pub files: Option<(&'a [CheckoutProjectionEntry], &'a [CheckoutProjectionEntry])>,
    /// The Step of a fast-forward, whose files are written directly.
    pub fast_forward: Option<&'a StepId>,
    pub view: RepositoryView,
    /// Objects of the View that the Store may not hold yet.
    pub created: Vec<CanonicalObject>,
    pub kind: OperationKind,
    pub summary: &'a str,
    pub rewrite_map: Vec<RewriteTarget>,
}

/// What an undo, a redo or a restored View did.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredView {
    pub operation_id: OperationId,
    /// The Step that took the edits of the folder out of it, if it had any.
    pub captured_step_id: Option<StepId>,
}

/// What the restore of a Step did.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RestoredStep {
    /// The new Step, which holds the restored files.
    pub step_id: StepId,
    /// The Step that took the edits of the folder out of it, if it had any.
    pub captured_step_id: Option<StepId>,
}

impl NativeWorkspace {
    /// Makes `attempt` again as `retry_stale` does, and once another command has
    /// ended its write to this folder.
    pub(super) fn retry<T>(&self, attempt: impl Fn() -> Result<T>) -> Result<T> {
        retry_if(attempt, |failure| self.is_overtaken(failure))
    }

    /// Whether a command failed because of another one, whose write to this folder
    /// has then ended.
    pub(super) fn is_overtaken(&self, failure: &NativeClientError) -> Result<bool> {
        if !is_being_written(failure) {
            return Ok(is_stale(failure));
        }
        if self.is_interrupted(self.worktree_id())? {
            return Err(NativeClientError::NeedsRepair);
        }
        Ok(true)
    }

    /// Whether a write to the folder of the Worktree `id` stopped part way. Waits
    /// for one that another command makes.
    pub(super) fn is_interrupted(&self, id: &WorktreeId) -> Result<bool> {
        self.release_session();
        Ok(scm_v1::materialize::is_interrupted(
            &scm_v1::materialize::CheckoutTarget {
                worktree_id: id,
                ..self.checkout_target()
            },
        )?)
    }

    pub fn recover(&self) -> Result<usize> {
        self.recover_with_faults(&NoMaterializationFaults)
    }

    /// Fault boundaries stay available during recovery, so a second
    /// interruption can be tested against the same durable journal.
    pub fn recover_with_faults(&self, faults: &dyn MaterializationFaults) -> Result<usize> {
        Ok(scm_v1::materialize::recover_checkout(
            &self.checkout_target(),
            faults,
        )?)
    }

    /// Goes back to before the last work that shows, which is the edits of the
    /// folder if it has any. An undo is not such work: the next one goes
    /// further back.
    pub fn undo(&self) -> Result<RestoredView> {
        // No merge comes between the capture of the edits and their undo.
        let _turn = self.lock_merges()?;
        // Captured once, whatever overtakes the rest. A conflict has no edits.
        let edits = match self.state()?.conflicted() {
            true => None,
            false => match self.capture_with_reason(CaptureReason::BeforeOperation)? {
                CapturePlan::Change(edits) => Some(edits.step_id().clone()),
                CapturePlan::Unchanged { .. } => None,
            },
        };
        self.retry(|| self.undo_last(edits.as_ref()))
    }

    /// Takes back the `edits` that this command captured, or else the last work.
    fn undo_last(&self, edits: Option<&StepId>) -> Result<RestoredView> {
        let shown = self.state()?;
        let step = base_step(&shown)?;
        if let Some(edits) = edits {
            if !is_captured_first(&shown.operation) || step != *edits {
                return Err(NativeClientError::Refused(format!(
                    "another command recorded its work after your edits, now in Step {edits}: `layrs undo` takes that work back, and once more your edits"
                )));
            }
        }
        let target = self.undo_targets()?.undo;
        let target = target.ok_or(NativeClientError::InvalidState(
            "no earlier Operation to go back to",
        ))?;
        if shown.conflicted() {
            return self.go_to(&shown, &target, OperationKind::Undo);
        }
        let after = self.view_after(&shown, &target)?;
        let restored = self.show_view(&step, &shown, after, OperationKind::Undo)?;
        Ok(RestoredView {
            captured_step_id: edits.cloned(),
            ..restored
        })
    }

    /// Goes to `target`, or back to before the last undo not redone yet.
    pub fn redo(&self, target: Option<&OperationId>) -> Result<RestoredView> {
        self.retry(|| {
            let shown = self.state()?;
            let target = match target {
                Some(target) => Some(target.clone()),
                None => self.undo_targets()?.redo,
            };
            let target = target.ok_or(NativeClientError::InvalidState(
                "nothing to redo since the last work; name an Operation",
            ))?;
            self.go_to(&shown, &target, OperationKind::Redo)
        })
    }

    /// Shows the project as it was after `target`.
    pub fn restore_operation(&self, target: &OperationId) -> Result<RestoredView> {
        self.retry(|| self.go_to(&self.state()?, target, OperationKind::Restore))
    }

    /// Goes to `target`, chosen while the project was as `initial`.
    fn go_to(
        &self,
        initial: &WorkspaceState,
        target: &OperationId,
        kind: OperationKind,
    ) -> Result<RestoredView> {
        let current = own_worktree(initial)?;
        let before = base_step(initial)?;
        if current.status() == WorktreeStatus::Conflicted {
            // Edits cannot be captured on a conflict. They stay in the folder
            // when it goes back to the Step whose files it holds, as after the
            // undo of that conflict; no other Step may replace them.
            let after = self.view_after(initial, target)?;
            if before != after.1 {
                let snapshot =
                    self.capture_projection_streaming(initial, SnapshotLimits::streaming())?;
                if current.materialized_tree_id() != Some(snapshot.root_tree_id()) {
                    return Err(NativeClientError::Refused(EDITS_ON_A_CONFLICT.into()));
                }
            }
            return self.show_view(&before, initial, after, kind);
        }
        let (source, after) = self.capture_to_make(CaptureReason::BeforeOperation, |state| {
            let (now, shown) = (&state.operation, initial.operation.id());
            let edited = is_captured_first(now) && now.parent_operation_ids() == [shown.clone()];
            if now.id() != shown && !edited {
                // The work of another command.
                return Err(NativeClientError::StaleCapture);
            }
            self.view_after(state, target)
        })?;
        self.show_view(&before, &source, after, kind)
    }

    /// Shows `view`, on `step`, in the folder, which stands on the files of
    /// `source`, and stood on `before` until its edits were captured.
    pub(super) fn show_view(
        &self,
        before: &StepId,
        source: &WorkspaceState,
        (view, step): (RepositoryView, StepId),
        kind: OperationKind,
    ) -> Result<RestoredView> {
        let captured = base_step(source)?;
        let captured_step_id = (captured != *before && captured != step).then(|| captured.clone());
        let (before, after) = self.read_projections(source.space.id(), &captured, &step)?;
        self.apply_transition(
            source,
            Transition {
                stamp: MutationStamp::fresh()?,
                files: Some((&before, &after)),
                fast_forward: None,
                view,
                created: vec![],
                kind,
                summary: "Restore Operation View",
                rewrite_map: vec![],
            },
            &NoMaterializationFaults,
        )?;
        Ok(RestoredView {
            operation_id: self.state()?.operation.id().clone(),
            captured_step_id,
        })
    }

    /// The View after `operation`, which must leave every other Worktree where
    /// it is, and the Step this one was on.
    pub(super) fn view_after(
        &self,
        state: &WorkspaceState,
        operation: &OperationId,
    ) -> Result<(RepositoryView, StepId)> {
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let operation = reader
            .get_operation(operation)?
            .ok_or(NativeClientError::Missing("target Operation"))?;
        if operation.space_id() != state.space.id() {
            return Err(NativeClientError::InvalidState(
                "target Operation belongs to another Space",
            ));
        }
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("target View"))?;
        let current = state.view.worktrees();
        if view.worktrees().len() != current.len()
            || !current.iter().all(|worktree| {
                worktree.worktree_id() == self.worktree_id() || view.worktrees().contains(worktree)
            })
        {
            return Err(NativeClientError::InvalidState(
                "that View would affect another Worktree; restore the files of its Step instead",
            ));
        }
        let step = view
            .worktree(self.worktree_id())
            .and_then(|worktree| worktree.base_step_id())
            .ok_or(NativeClientError::Missing("historical base Step"))?
            .clone();
        Ok((view, step))
    }

    pub fn switch_layer(&self, name_or_id: &str) -> Result<StepId> {
        let _total = layrs_store_local::perf::span("switch.total");
        self.check_stays_on_layer(name_or_id)?;
        self.retry(|| self.switch_layer_once(name_or_id))
    }

    fn switch_layer_once(&self, name_or_id: &str) -> Result<StepId> {
        let span = layrs_store_local::perf::span("switch.capture_before");
        let (source, (layer, step)) =
            self.capture_to_make(CaptureReason::BeforeLayerSwitch, |state| {
                let layer = Self::layer_named_in(state, name_or_id)?;
                match layer_heads(state, &layer)? {
                    [step] => Ok((layer, step.clone())),
                    _ => Err(NativeClientError::NeedsIntegration),
                }
            })?;
        drop(span);
        let own = own_worktree(&source)?;
        if own.active_layer_id() == Some(&layer) && own.base_step_id() == Some(&step) {
            return Ok(step);
        }
        let (before, after) =
            self.read_projections(source.space.id(), &base_step(&source)?, &step)?;
        let _span = layrs_store_local::perf::span("switch.apply_transition");
        let worktree = ready_on(&source, &layer, &step, &projection_tree_id(&after)?);
        self.apply_transition(
            &source,
            Transition {
                stamp: MutationStamp::fresh()?,
                files: Some((&before, &after)),
                fast_forward: None,
                view: next_view(&source, source.view.layer_heads().to_vec(), worktree)?,
                created: vec![],
                kind: OperationKind::SwitchLayer,
                summary: "Switch Layer",
                rewrite_map: vec![],
            },
            &NoMaterializationFaults,
        )?;
        Ok(step)
    }

    /// Fast-forwards `target` from exactly `expected_head` to `step`, which
    /// must descend from it (a Room's captured Step on a Layer forked at that
    /// head). If this folder has `target` active, only the files that differ
    /// are materialized (O(changes)); otherwise only the Layer head moves.
    /// Returns whether this folder's files were updated. Refuses (caller then
    /// performs a full Weave) when the target moved since `expected_head`,
    /// or when `step` does not descend from it.
    ///
    /// Like git's merge, the folder is not captured first: its working changes
    /// are neither recorded nor touched. Every path the merge writes must
    /// still hold its base content, which the materializer
    /// proves right before replacing it; one that does not refuses the merge
    /// before anything is written.
    ///
    /// Another Store write between the read and the commit (a capture in
    /// another Room, say) makes the batch stale: it refuses at validation,
    /// before any file is written, and the fast-forward is prepared again
    /// from the new state.
    pub fn fast_forward_layer(
        &self,
        target: &LayerId,
        expected_head: &StepId,
        step: &StepId,
    ) -> Result<bool> {
        let _total = layrs_store_local::perf::span("room.fast_forward");
        self.retry(|| self.fast_forward_layer_once(target, expected_head, step))
    }

    /// Shows `layer` again, on `step`: this folder went back to before it had
    /// that Layer.
    pub fn show_layer(&self, layer: &LayerId, step: &StepId) -> Result<()> {
        self.retry(|| {
            let (source, stamp) = (self.state()?, MutationStamp::fresh()?);
            self.add_layer(&source, layer, step, vec![], "Show Layer again", stamp)
        })
    }

    fn fast_forward_layer_once(
        &self,
        target: &LayerId,
        expected_head: &StepId,
        step: &StepId,
    ) -> Result<bool> {
        // The state and the Step's admission, in one session.
        let span = layrs_store_local::perf::span("ff.state");
        // From here to the batch, every read uses one held session, released
        // before the materialization writes.
        let session = HeldSessionGuard::hold(self)?;
        let source = {
            let store = self.session_store()?;
            // A pending recovery refuses, as a capture would have.
            if scm_v1::materialize::recovery_pending(&store, self.worktree_id())? {
                return Err(NativeClientError::NeedsRepair);
            }
            let source = self.state_with(&store)?;
            if layer_heads(&source, target)? != [expected_head.clone()] {
                return Err(NativeClientError::NeedsIntegration);
            }
            let reader = NativeScmReader::new(&store)?;
            if !reader
                .object_admitted_to_space(&StoreObjectId::Step(step.clone()), source.space.id())?
            {
                return Err(NativeClientError::Missing("Step admitted to this Space"));
            }
            // Only a descendant of the head replaces it: a Step of another
            // line (a Room that went back and worked on, say) would drop the
            // target's own work from its files. Proven in the session that
            // read the head; a Weave reconciles any other Step.
            if !reader.is_step_ancestor(expected_head, step)? {
                return Err(NativeClientError::NeedsIntegration);
            }
            source
        };
        drop(span);
        let heads = moved_heads(&source, target, step)?;
        let own = own_worktree(&source)?;
        if own.active_layer_id() == Some(target) {
            // Not always the head: on a conflict, which `step` then resolves,
            // the folder keeps the files of the Step before.
            let held = base_step(&source)?;
            let (before, after) = self.read_projections(source.space.id(), &held, step)?;
            let worktree = ready_on(&source, target, step, &projection_tree_id(&after)?);
            self.apply_transition(
                &source,
                Transition {
                    stamp: MutationStamp::fresh()?,
                    files: Some((&before, &after)),
                    fast_forward: Some(step),
                    view: next_view(&source, heads, worktree)?,
                    created: vec![],
                    kind: OperationKind::MoveLayerHeads,
                    summary: "Move Layer to a later Step",
                    rewrite_map: vec![],
                },
                &NoMaterializationFaults,
            )?;
            return Ok(true);
        }
        drop(session);
        let next = next_view(&source, heads, own.clone())?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![],
            OperationKind::MoveLayerHeads,
            "Move Layer to a later Step",
            MutationStamp::fresh()?,
        )?;
        self.client().record(&change)?;
        Ok(false)
    }

    pub fn restore_step(&self, step: &StepId, path: Option<&str>) -> Result<RestoredStep> {
        self.restore_step_with_faults(step, path, &NoMaterializationFaults)
    }

    /// Fault injection is shared with integration tests of the durable protocol.
    pub fn restore_step_with_faults(
        &self,
        step: &StepId,
        path: Option<&str>,
        faults: &dyn MaterializationFaults,
    ) -> Result<RestoredStep> {
        let captured = match self.capture_with_reason(CaptureReason::BeforeOperation)? {
            CapturePlan::Change(change) => Some(change.step_id().clone()),
            CapturePlan::Unchanged { .. } => None,
        };
        let step_id =
            self.retry(|| self.restore_step_from_state(&self.state()?, step, path, faults))?;
        Ok(RestoredStep {
            step_id,
            captured_step_id: captured,
        })
    }

    pub(super) fn restore_step_from_state(
        &self,
        source: &WorkspaceState,
        step: &StepId,
        path: Option<&str>,
        faults: &dyn MaterializationFaults,
    ) -> Result<StepId> {
        let path = path.map(RepoPath::parse).transpose()?;
        let (before, target) =
            self.read_projections(source.space.id(), &base_step(source)?, step)?;
        let target = restore_projection::selected(&before, target, path.as_ref())?;
        let snapshot = restore_projection::snapshot(&target)?;
        let step = Step::new(vec![base_step(source)?], snapshot.root_tree_id().clone())?;
        let mut created = snapshot.objects().to_vec();
        created.push(CanonicalObject::Step(step.clone()));
        let layer = own_worktree(source)?
            .active_layer_id()
            .ok_or(NativeClientError::Missing("active Layer"))?;
        self.apply_transition(
            source,
            Transition {
                stamp: MutationStamp::fresh()?,
                files: Some((&before, &target)),
                fast_forward: None,
                view: view_on_step(source, layer, &step, false)?,
                created,
                kind: OperationKind::Restore,
                summary: "Restore Step contents",
                rewrite_map: vec![],
            },
            faults,
        )?;
        Ok(step.id().clone())
    }

    /// Every file of a Step, read whole.
    #[cfg(feature = "test-support")]
    pub fn read_step_files(&self, step: &StepId) -> Result<Vec<CheckoutEntry>> {
        let projection = self.read_step_projection(step)?;
        let paths = projection.into_iter().map(|entry| entry.path).collect();
        self.read_step_files_selected(step, &paths)
    }

    /// Verified content of the `selected` files of an admitted Step.
    pub(super) fn read_step_files_selected(
        &self,
        step: &StepId,
        selected: &BTreeSet<String>,
    ) -> Result<Vec<CheckoutEntry>> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        self.read_step_files_with(&store, state.space.id(), step, selected)
    }

    /// `read_step_files_selected` in a known `space`, on an open Store.
    pub(super) fn read_step_files_with(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        space: &SpaceId,
        step: &StepId,
        selected: &BTreeSet<String>,
    ) -> Result<Vec<CheckoutEntry>> {
        // Content is read from a verified copy: one readable pack suffices.
        let reader = NativeScmReader::new(store)?.with_positive_evidence();
        // Beside an unreadable pack it may be there, unreadable: never "not
        // admitted" then.
        let step =
            admitted_step(&reader, space, step).map_err(|error| self.explain_unreadable(error))?;
        read_tree(&reader, step.root_tree_id(), selected)
    }

    /// The projections of the base Step and of the target, read at once, while
    /// the change index the transition will record is loaded.
    fn read_projections(
        &self,
        space: &SpaceId,
        base: &StepId,
        target: &StepId,
    ) -> Result<(Vec<CheckoutProjectionEntry>, Vec<CheckoutProjectionEntry>)> {
        let _span = layrs_store_local::perf::span("transition.read_projections");
        scm_v1::change_index::ChangeIndex::prefetch(self.store_root(), self.worktree_id());
        std::thread::scope(|scope| {
            let base = scope.spawn(|| self.read_step_projection_once_in(space, base));
            let target = self.read_step_projection_once_in(space, target);
            let base = base
                .join()
                .map_err(|_| NativeClientError::InvalidSnapshot("projection read".into()))?;
            Ok((base?, target?))
        })
    }

    /// Moves the folder and records the Operation that did it, together.
    pub(super) fn apply_transition(
        &self,
        source: &WorkspaceState,
        transition: Transition<'_>,
        faults: &dyn MaterializationFaults,
    ) -> Result<()> {
        let Transition {
            stamp,
            files,
            fast_forward,
            view,
            created,
            kind,
            summary,
            rewrite_map,
        } = transition;
        // Projections are metadata only. The Store copy of every displaced
        // base file is verified before the journal; target bytes are proven
        // while staged, and a staging failure leaves the checkout untouched
        // with its journal closed.
        if let Some((before, after)) = files {
            let _span = layrs_store_local::perf::span("transition.verify_displaced");
            self.verify_displaced_content(before, after)?;
        }
        let prepare_span = layrs_store_local::perf::span("transition.prepare_batch");
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let frontier = Frontier::read(&reader, source)?;
        let operation = Operation::new(
            stamp.operation_id.clone(),
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            view.id().clone(),
            kind,
            summary,
            rewrite_map,
            None,
            None,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        // As a capture: only new objects, and no second form of a File the
        // Space already holds (a merge or a revert can result in one).
        let mut objects = prepare::new_objects(&reader, source.space.id(), created)?.in_one_form();
        objects.push(CanonicalObject::RepositoryView(view.clone()));
        let admissions = prepare::admissions(source.space.id(), &objects);
        let batch = WriteBatch::new(
            stamp.transaction_id,
            objects,
            vec![EntityRecord::Operation(operation.clone())],
            admissions,
            frontier.advance(&view, operation.id())?,
        )?;
        drop(reader);
        drop(store);
        drop(prepare_span);
        // The materializer takes the Store exclusively: the held session is
        // handed over for its first reads and the staging, and released
        // before that.
        let session = self.take_held_session();
        #[cfg(test)]
        let session = super::overtaken_tests::before_write_in(session);
        let _span = layrs_store_local::perf::span("transition.materialize");
        let Some((before, after)) = files else {
            drop(session);
            let mut repository = self.client().repository().following_others();
            repository.apply_batch(&batch)?;
            return Ok(());
        };
        self.materialize_projection(before, after, &batch, fast_forward, faults, session)
    }

    pub(super) fn checkout_target(&self) -> scm_v1::materialize::CheckoutTarget<'_> {
        scm_v1::materialize::CheckoutTarget {
            store_root: self.store_root(),
            store_identity: self.store_identity(),
            metadata_identity: self.metadata_identity(),
            worktree_id: self.worktree_id(),
        }
    }

    /// Materializes `before` -> `after` together with `batch`: every written
    /// file is staged from the Store, or from `batch`'s own new objects (a
    /// merge's resolved content), and proven against its FileId while staged.
    pub(super) fn materialize_projection(
        &self,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
        batch: &WriteBatch,
        fast_forward: Option<&StepId>,
        faults: &dyn MaterializationFaults,
        session: Option<scm_v1::NativeStoreOpen>,
    ) -> Result<()> {
        let find = |path: &str| {
            let at = after.binary_search_by(|entry| entry.path.as_str().cmp(path));
            at.ok().map(|index| &after[index])
        };
        // Staging holds the checkout lease but no exclusive Store handle. One
        // shared capability serves the whole (concurrent) staging phase and
        // `end_staging` releases it: never retained across journal/commit
        // phases. Every byte is proven by the manifest verifier and by the
        // materializer's `VerifiedWriter`.
        // A handed session serves the materializer's first reads, then the
        // staging's first reader (the materializer puts it back here).
        let session = std::sync::Mutex::new(session);
        let staging_store = restore_projection::SharedStagingStore::new(|| {
            match session.lock().ok().and_then(|mut slot| slot.take()) {
                Some(store) => Ok(store),
                None => self.open_store(),
            }
        });
        let mut end_staging = || {
            staging_store.end();
            if let Ok(mut slot) = session.lock() {
                drop(slot.take());
            }
        };
        let write_shared = |paths: &[&str], stage: &mut StageContent<'_>| {
            let entries = paths
                .iter()
                .map(|path| find(path))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| std::io::Error::other("prepared checkout file absent"))?;
            staging_store.with_reader(|reader| {
                let overlay = batch.canonical_objects();
                restore_projection::write_files(reader, overlay, None, &entries, stage)
            })
        };
        let mut read_chunk = |_: &ChunkId| {
            Err(StoreError::Corruption {
                message: "a checkout from the Store brings no Chunk".into(),
            })
        };
        let applied = scm_v1::materialize::apply_checkout(
            &self.checkout_target(),
            before,
            after,
            batch,
            fast_forward,
            faults,
            &mut scm_v1::materialize::CheckoutSources {
                files: FileSource::Shared(&write_shared),
                chunks: &[],
                read_chunk: &mut read_chunk,
                end_staging: Some(&mut end_staging),
                session: Some(&session),
            },
        );
        if let Ok(mut slot) = session.lock() {
            drop(slot.take());
        }
        applied?;
        Ok(())
    }
}

/// Holds a workspace's read session for a scope; releases it when dropped
/// (an error included).
pub(super) struct HeldSessionGuard<'w>(&'w NativeWorkspace);

impl<'w> HeldSessionGuard<'w> {
    pub(super) fn hold(workspace: &'w NativeWorkspace) -> Result<Self> {
        workspace.hold_session()?;
        Ok(Self(workspace))
    }
}

impl Drop for HeldSessionGuard<'_> {
    fn drop(&mut self) {
        self.0.release_session();
    }
}

fn holds_a_path_in(paths: &BTreeSet<String>, folder: &str) -> bool {
    let inside = format!("{folder}/");
    paths
        .range(inside.clone()..)
        .next()
        .is_some_and(|path| path.starts_with(&inside))
}

/// The `selected` files of a Tree, by path. A folder that holds none of them
/// is not read.
fn read_tree(
    reader: &NativeScmReader<'_>,
    root: &TreeId,
    selected: &BTreeSet<String>,
) -> Result<Vec<CheckoutEntry>> {
    let mut pending = vec![(String::new(), root.clone(), 0)];
    let mut files: BTreeMap<String, CheckoutContent> = BTreeMap::new();
    // Where a File was already read to: its bytes are copied from there.
    let mut read: BTreeMap<FileId, String> = BTreeMap::new();
    let (mut entries, mut total) = (0_usize, 0_usize);
    while let Some((prefix, id, depth)) = pending.pop() {
        let tree = reader
            .get_tree(&id)?
            .ok_or(NativeClientError::Missing("Tree"))?;
        entries += tree.entries().len();
        if depth > 128 || entries > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
            return Err(NativeClientError::InvalidState("Tree traversal limit"));
        }
        for entry in tree.entries() {
            let path = format!("{prefix}{}", entry.name().as_str());
            if let TreeEntryTarget::Tree { tree_id } = entry.target() {
                if holds_a_path_in(selected, &path) {
                    pending.push((format!("{path}/"), tree_id.clone(), depth + 1));
                }
                continue;
            }
            if !selected.contains(&path) {
                continue;
            }
            let content = match entry.target() {
                TreeEntryTarget::File { file_id } => {
                    let bytes = match read.get(file_id).and_then(|path| files.get(path)) {
                        Some(CheckoutContent::File { bytes, .. }) => bytes.clone(),
                        _ => read_file(reader, file_id)?,
                    };
                    total += bytes.len();
                    if total > 256 * 1024 * 1024 {
                        return Err(NativeClientError::InvalidState(
                            "materialization total limit exceeded",
                        ));
                    }
                    read.insert(file_id.clone(), path.clone());
                    CheckoutContent::File {
                        bytes,
                        executable: entry.executable(),
                    }
                }
                TreeEntryTarget::Symlink { symlink_id } => CheckoutContent::Symlink {
                    target: reader
                        .get_symlink(symlink_id)?
                        .ok_or(NativeClientError::Missing("Symlink"))?
                        .target()
                        .to_owned(),
                },
                TreeEntryTarget::Conflict { .. } => {
                    return Err(NativeClientError::InvalidState(
                        "resolve structured conflicts before materialization",
                    ))
                }
                TreeEntryTarget::Tree { .. } | TreeEntryTarget::Tombstone { .. } => continue,
            };
            files.insert(path, content);
        }
    }
    Ok(files
        .into_iter()
        .map(|(path, content)| CheckoutEntry { path, content })
        .collect())
}

/// The bytes of a File, proven equal to its id.
fn read_file(reader: &NativeScmReader<'_>, id: &FileId) -> Result<Vec<u8>> {
    let manifest = reader
        .first_file_manifest(id)?
        .ok_or(NativeClientError::Missing("File content"))?;
    if manifest.byte_length() > 64 * 1024 * 1024 {
        return Err(NativeClientError::InvalidState(
            "materialization file limit exceeded",
        ));
    }
    let mut chunks = BTreeMap::new();
    for part in manifest.chunks() {
        let chunk = reader
            .get_chunk(part.chunk_id())?
            .ok_or(NativeClientError::Missing("Chunk"))?;
        chunks.insert(part.chunk_id().clone(), chunk);
    }
    Ok(manifest.reconstruct(|id| chunks.get(id).map(|chunk| chunk.bytes().to_vec()))?)
}

/// Makes `attempt` again when another Store write came between its reads and
/// its commit: it was refused before it wrote any file.
pub(super) fn retry_stale<T>(attempt: impl Fn() -> Result<T>) -> Result<T> {
    retry_if(attempt, |failure| Ok(is_stale(failure)))
}

/// Makes `attempt` again while `again` says that something else came between: for
/// five seconds, and longer to make eight, but not after a minute. The waits of
/// `again` do not count.
pub(super) fn retry_if<T>(
    mut attempt: impl FnMut() -> Result<T>,
    again: impl Fn(&NativeClientError) -> Result<bool>,
) -> Result<T> {
    let (mut made, mut spent) = (0, Duration::ZERO);
    loop {
        let started = Instant::now();
        let result = attempt();
        (made, spent) = (made + 1, spent + started.elapsed());
        match result {
            Err(failure) if again(&failure)? => {}
            result => return result,
        }
        if spent > Duration::from_secs(if made < 8 { 60 } else { 5 }) {
            return Err(NativeClientError::Overtaken);
        }
        layrs_store_local::perf::count("store.stale_retry", 1);
    }
}

/// Whether another command was writing the folder, or stopped while it did. A
/// program that writes a file while it is read looks the same: it is read again.
fn is_being_written(error: &NativeClientError) -> bool {
    match error {
        NativeClientError::NeedsRepair
        | NativeClientError::Store(StoreError::UnfinishedWrite { .. }) => true,
        NativeClientError::Filesystem(error) => error.kind() == std::io::ErrorKind::WouldBlock,
        _ => false,
    }
}

/// Whether the Worktree or the Store (its CAS, reported directly or through
/// the materializer) moved since the refused change was prepared.
fn is_stale(error: &NativeClientError) -> bool {
    match error {
        NativeClientError::StaleCapture
        | NativeClientError::Store(StoreError::CasMismatch { .. }) => true,
        NativeClientError::Filesystem(error) => error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<StoreError>())
            .is_some_and(|inner| matches!(inner, StoreError::CasMismatch { .. })),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_store_local::scm_v1::materialize::MaterializationPoint;
    use std::{cell::Cell, sync::mpsc};

    /// A write that tells when its journal is there, and stays there for a while.
    struct Slow(mpsc::Sender<()>);
    impl MaterializationFaults for Slow {
        fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
            if point == MaterializationPoint::AfterJournal {
                self.0.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(150));
            }
            Ok(())
        }
        fn held_session(&self) -> bool {
            false
        }
    }

    /// Another command writes the folder between the preparation of a change and
    /// its commit: the change waits, and is prepared again.
    #[test]
    fn a_change_that_another_write_overtakes_is_made_again() {
        let root = std::env::temp_dir().join(format!("layrs-overtaken-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Overtaken").unwrap();
        let file = root.join("file");
        std::fs::write(&file, "one").unwrap();
        workspace.capture().unwrap();
        let step = base_step(&workspace.state().unwrap()).unwrap();
        let side = workspace.create_layer("side").unwrap();
        workspace.undo().unwrap();
        std::fs::write(&file, "two").unwrap();
        workspace.capture().unwrap();

        let prepared = workspace.state().unwrap();
        let (started, has_journal) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let writer = NativeWorkspace::open(&root).unwrap();
                writer.restore_step_with_faults(&step, None, &Slow(started))
            });
            has_journal.recv().unwrap();
            let is_first = Cell::new(true);
            let add = |source: &WorkspaceState| {
                let stamp = MutationStamp::fresh()?;
                workspace.add_layer(source, side.id(), &step, vec![], "Show Layer again", stamp)
            };
            let added = workspace.retry(|| match is_first.replace(false) {
                true => add(&prepared),
                false => add(&workspace.state()?),
            });
            added.unwrap();
        });
        assert_eq!(std::fs::read(&file).unwrap(), b"one");
        drop(workspace);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
