use super::Result;
use super::{prepare, references::base_step, *};
use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::{
    self,
    checkout::{CheckoutContent, CheckoutEntry, CheckoutProjectionEntry},
    materialize::{FastForwardContract, MaterializationFaults, NoMaterializationFaults},
    NativeScmReader,
};
use std::collections::{BTreeMap, BTreeSet};

impl NativeWorkspace {
    pub fn recover(&self) -> Result<usize> {
        self.recover_with_faults(&NoMaterializationFaults)
    }

    /// Fault boundaries stay available during recovery, so a second
    /// interruption can be tested against the same durable journal.
    pub fn recover_with_faults(&self, faults: &dyn MaterializationFaults) -> Result<usize> {
        Ok(scm_v1::materialize::recover_checkout_bound_metadata(
            self.store_root(),
            self.store_identity(),
            self.metadata_identity(),
            self.worktree_id(),
            faults,
        )?)
    }

    pub fn undo(&self) -> Result<OperationId> {
        let source = self.state()?;
        let [parent] = source.operation.parent_operation_ids() else {
            return Err(NativeClientError::InvalidState(
                "undo requires one parent; select an Operation explicitly",
            ));
        };
        self.restore_operation(parent, OperationKind::Undo)
    }

    pub fn redo(&self, target: Option<&OperationId>) -> Result<OperationId> {
        let state = self.state()?;
        let target = match target {
            Some(target) => target.clone(),
            None if state.operation.kind() == OperationKind::Undo
                && state.operation.parent_operation_ids().len() == 1 =>
            {
                state.operation.parent_operation_ids()[0].clone()
            }
            None => {
                return Err(NativeClientError::InvalidState(
                    "redo requires an explicit Operation after new work",
                ))
            }
        };
        self.restore_operation(&target, OperationKind::Redo)
    }

    pub fn restore_operation(
        &self,
        target: &OperationId,
        kind: OperationKind,
    ) -> Result<OperationId> {
        if !matches!(
            kind,
            OperationKind::Undo | OperationKind::Redo | OperationKind::Restore
        ) {
            return Err(NativeClientError::InvalidState(
                "invalid restore Operation kind",
            ));
        }
        let initial = self.state()?;
        let current = initial
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("current Worktree state"))?;
        if current.status() == WorktreeStatus::Conflicted {
            // A conflicted Layer has no writable projection of its result Tree.
            // Restoring is safe only while the retained old projection is exact.
            let (_, snapshot) =
                self.capture_projection_streaming(&initial, restore_projection::limits())?;
            if current.materialized_tree_id() != Some(snapshot.root_tree_id()) {
                return Err(NativeClientError::InvalidState(
                    "capture or preserve local edits before restoring a conflicted Worktree",
                ));
            }
        } else {
            self.capture_with_reason(CaptureReason::BeforeOperation)?;
        }
        let source = self.state()?;
        self.restore_operation_from_state(&source, target, kind)
    }

    pub(super) fn restore_operation_from_state(
        &self,
        source: &WorkspaceState,
        target: &OperationId,
        kind: OperationKind,
    ) -> Result<OperationId> {
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let operation = reader
            .get_operation(target)?
            .ok_or(NativeClientError::Missing("target Operation"))?;
        if operation.space_id() != source.space.id() {
            return Err(NativeClientError::InvalidState(
                "target Operation belongs to another Space",
            ));
        }
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("target View"))?;
        for current in source
            .view
            .worktrees()
            .iter()
            .filter(|w| w.worktree_id() != self.worktree_id())
        {
            if view
                .worktrees()
                .iter()
                .find(|w| w.worktree_id() == current.worktree_id())
                != Some(current)
            {
                return Err(NativeClientError::InvalidState(
                    "restore would affect another Worktree; acquire all leases first",
                ));
            }
        }
        if view.worktrees().len() != source.view.worktrees().len() {
            return Err(NativeClientError::InvalidState(
                "restore would add or remove Worktrees",
            ));
        }
        let state = view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("historical Worktree state"))?;
        let step = state
            .base_step_id()
            .ok_or(NativeClientError::Missing("historical base Step"))?
            .clone();
        let layer = state.active_layer_id().cloned();
        drop(reader);
        drop(store);
        let after = self.read_step_projection(&step)?;
        self.apply_transition(
            source,
            step,
            layer,
            after,
            None,
            Some(view),
            kind,
            "Restore Operation View",
            &NoMaterializationFaults,
        )?;
        Ok(self.state()?.operation.id().clone())
    }
    pub fn switch_layer(&self, name_or_id: &str) -> Result<StepId> {
        let _total = layrs_store_local::perf::span("switch.total");
        {
            let _span = layrs_store_local::perf::span("switch.capture_before");
            self.capture_with_reason(CaptureReason::BeforeLayerSwitch)?;
        }
        let source = {
            let _span = layrs_store_local::perf::span("switch.state");
            self.state()?
        };
        let matches: Vec<_> = source
            .layers
            .iter()
            .filter(|l| l.id().as_str() == name_or_id || l.name() == name_or_id)
            .collect();
        let [layer] = matches.as_slice() else {
            return Err(NativeClientError::InvalidState(
                "Layer is missing or ambiguous; use its ID",
            ));
        };
        let heads = source
            .view
            .layer_heads()
            .iter()
            .find(|h| h.layer_id() == layer.id())
            .ok_or(NativeClientError::Missing("Layer heads"))?;
        let [step] = heads.step_ids() else {
            return Err(NativeClientError::NeedsIntegration);
        };
        let target = {
            let _span = layrs_store_local::perf::span("switch.read_target_projection");
            self.read_step_projection(step)?
        };
        let _span = layrs_store_local::perf::span("switch.apply_transition");
        self.apply_transition(
            &source,
            step.clone(),
            Some(layer.id().clone()),
            target,
            None,
            None,
            OperationKind::SwitchLayer,
            "Switch Layer",
            &NoMaterializationFaults,
        )?;
        Ok(step.clone())
    }

    /// Fast-forwards `target` from exactly `expected_head` to `step`, which
    /// must descend from it (a Room's captured Step on a Layer forked at that
    /// head). If this folder has `target` active, only the files that differ
    /// are materialized (O(changes)); otherwise only the Layer head moves.
    /// Returns whether this folder's files were updated. Refuses (caller then
    /// performs a full Weave) when the target moved since `expected_head`,
    /// or when `step` does not descend from it.
    ///
    /// The folder is not captured first (council s10, Q2: git's merge): its
    /// working changes are neither recorded nor touched. Every path the
    /// merge writes must still hold its base content, which the materializer
    /// proves right before replacing it; one that does not refuses the merge
    /// before anything is written.
    ///
    /// Another Store write between the read and the commit (a capture in
    /// another Room, say) makes the batch stale: it refuses at validation,
    /// before any file is written, and the fast-forward is prepared again
    /// from the new state (council s21 r1).
    pub fn fast_forward_layer(
        &self,
        target: &LayerId,
        expected_head: &StepId,
        step: &StepId,
    ) -> Result<bool> {
        let _total = layrs_store_local::perf::span("room.fast_forward");
        let mut retries = 0_u32;
        loop {
            match self.fast_forward_layer_once(target, expected_head, step) {
                Err(error) if stale_batch(&error) => {
                    if retries == 8 {
                        // Reported as the Store's CAS mismatch it is.
                        return Err(match error {
                            NativeClientError::Filesystem(error) => error
                                .into_inner()
                                .and_then(|inner| inner.downcast::<StoreError>().ok())
                                .map_or(NativeClientError::NeedsIntegration, |inner| {
                                    NativeClientError::Store(*inner)
                                }),
                            other => other,
                        });
                    }
                    retries += 1;
                    layrs_store_local::perf::count("room.fast_forward_retry", 1);
                }
                result => return result,
            }
        }
    }

    /// Whether `layer` already holds `step`: one of its heads is that Step or
    /// descends from it.
    pub fn layer_contains_step(&self, layer: &LayerId, step: &StepId) -> Result<bool> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        let heads = state
            .view
            .layer_heads()
            .iter()
            .find(|h| h.layer_id() == layer)
            .ok_or(NativeClientError::Missing("target Layer heads"))?;
        let reader = NativeScmReader::new(&store)?;
        for head in heads.step_ids() {
            if head == step || reader.is_step_ancestor(step, head)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn fast_forward_layer_once(
        &self,
        target: &LayerId,
        expected_head: &StepId,
        step: &StepId,
    ) -> Result<bool> {
        // The state and the Step's admission, in one session.
        let span = layrs_store_local::perf::span("ff.state");
        // From here to the batch, every read uses one held session (council
        // s4, Q2), released before the materialization writes.
        let session = HeldSessionGuard::hold(self)?;
        let source = {
            let store = self.session_store()?;
            // A pending recovery refuses, as a capture would have.
            if scm_v1::materialize::recovery_pending(&store, self.worktree_id())? {
                return Err(NativeClientError::NeedsRepair);
            }
            let source = self.state_with(&store)?;
            let current = source
                .view
                .layer_heads()
                .iter()
                .find(|h| h.layer_id() == target)
                .ok_or(NativeClientError::Missing("target Layer heads"))?;
            if current.step_ids() != [expected_head.clone()] {
                return Err(NativeClientError::NeedsIntegration);
            }
            let reader = NativeScmReader::new(&store)?;
            if !reader
                .object_admitted_to_space(&StoreObjectId::Step(step.clone()), source.space.id())?
            {
                return Err(NativeClientError::Missing("Step admitted to this Space"));
            }
            // Only a descendant of the head replaces it: a Step of another
            // line (a Room switched to another Layer, say) would drop the
            // target's own work from its files. Proven in the session that
            // read the head; a Weave reconciles any other Step.
            if !reader.is_step_ancestor(expected_head, step)? {
                return Err(NativeClientError::NeedsIntegration);
            }
            source
        };
        drop(span);
        let heads = source
            .view
            .layer_heads()
            .iter()
            .map(|h| {
                if h.layer_id() == target {
                    LayerHeadSet::new(target.clone(), vec![step.clone()])
                } else {
                    Ok(h.clone())
                }
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let own = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("Worktree state"))?;
        if own.active_layer_id() == Some(target) && own.base_step_id() == Some(expected_head) {
            // The reference View carries the moved head; this folder's own
            // state is rebuilt by the transition (absent from the reference).
            let reference = RepositoryView::new(
                source.space.id().clone(),
                heads,
                source.view.marker_ids().to_vec(),
                source.view.release_ids().to_vec(),
                source
                    .view
                    .worktrees()
                    .iter()
                    .filter(|w| w.worktree_id() != self.worktree_id())
                    .cloned()
                    .collect(),
            )?;
            // The change index the transition records is read meanwhile.
            scm_v1::change_index::ChangeIndex::prefetch(self.store_root(), self.worktree_id());
            // Both projections at once: the base's and the target's.
            let span = layrs_store_local::perf::span("ff.read_projections");
            let (before, after) = std::thread::scope(|scope| {
                let before = scope.spawn(|| {
                    let _span = layrs_store_local::perf::span("ff.read_before");
                    self.read_step_projection_once_in(source.space.id(), expected_head)
                });
                let after = {
                    let _span = layrs_store_local::perf::span("ff.read_after");
                    self.read_step_projection_once_in(source.space.id(), step)
                };
                let before = before
                    .join()
                    .map_err(|_| NativeClientError::InvalidSnapshot("projection read".into()))?;
                Ok::<_, NativeClientError>((before?, after?))
            })?;
            drop(span);
            self.apply_projection_transition(
                &source,
                Some(before),
                step.clone(),
                Some(target.clone()),
                after,
                None,
                Some(reference),
                OperationKind::MoveLayerHeads,
                "Fast-forward Room merge",
                vec![],
                &FastForwardContract { step: step.clone() },
            )?;
            return Ok(true);
        }
        drop(session);
        let next = RepositoryView::new(
            source.space.id().clone(),
            heads,
            source.view.marker_ids().to_vec(),
            source.view.release_ids().to_vec(),
            source.view.worktrees().to_vec(),
        )?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![],
            OperationKind::MoveLayerHeads,
            "Fast-forward Room merge",
            MutationStamp::fresh()?,
        )?;
        self.client().accept(&change)?;
        Ok(false)
    }

    pub fn restore_step(&self, step: &StepId, path: Option<&str>) -> Result<StepId> {
        self.restore_step_with_faults(step, path, &NoMaterializationFaults)
    }

    /// Fault injection is shared with integration tests of the durable protocol.
    pub fn restore_step_with_faults(
        &self,
        step: &StepId,
        path: Option<&str>,
        faults: &dyn MaterializationFaults,
    ) -> Result<StepId> {
        self.capture_with_reason(CaptureReason::BeforeOperation)?;
        let source = self.state()?;
        self.restore_step_from_state(&source, step, path, faults)
    }

    pub(super) fn restore_step_from_state(
        &self,
        source: &WorkspaceState,
        step: &StepId,
        path: Option<&str>,
        faults: &dyn MaterializationFaults,
    ) -> Result<StepId> {
        let mut target = self.read_step_projection(step)?;
        if let Some(path) = path {
            let selected = RepoPath::parse(path)?;
            let prefix = format!("{}/", selected.as_str());
            let matches = |p: &str| p == selected.as_str() || p.starts_with(&prefix);
            target.retain(|e| matches(&e.path));
            let mut current = self.read_step_projection(&base_step(source)?)?;
            current.retain(|e| !matches(&e.path));
            current.extend(target);
            target = current;
            target.sort_by(|a, b| a.path.cmp(&b.path));
        }
        let snapshot = restore_projection::snapshot(&target)?;
        let step = Step::new(vec![base_step(source)?], snapshot.root_tree_id().clone())?;
        let active_layer = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .and_then(|w| w.active_layer_id())
            .cloned();
        self.apply_transition(
            source,
            step.id().clone(),
            active_layer,
            target,
            Some((step.clone(), snapshot)),
            None,
            OperationKind::Restore,
            "Restore Step contents",
            faults,
        )?;
        Ok(step.id().clone())
    }

    pub fn read_step_files(&self, step: &StepId) -> Result<Vec<CheckoutEntry>> {
        let state = self.state()?;
        let store = self.open_store()?;
        // Content is read from a verified copy: one readable pack suffices
        // (council s17, B1a).
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        if !reader.object_admitted_to_space(&StoreObjectId::Step(step.clone()), state.space.id())? {
            // Beside an unreadable pack it may be there, unreadable: never
            // "not admitted" then (council s18 r3).
            return Err(
                self.explain_unreadable(NativeClientError::Missing("Step admitted to this Space"))
            );
        }
        let step = reader
            .get_step(step)?
            .ok_or(NativeClientError::Missing("Step"))?;
        read_tree(&reader, step.root_tree_id())
    }

    /// Verified content of only the `selected` paths of an admitted Step.
    pub(super) fn read_step_files_selected(
        &self,
        step: &StepId,
        selected: &BTreeSet<String>,
    ) -> Result<Vec<CheckoutEntry>> {
        let state = self.state()?;
        let store = self.open_store()?;
        // Content is read from a verified copy: one readable pack suffices
        // (council s17, B1a).
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        if !reader.object_admitted_to_space(&StoreObjectId::Step(step.clone()), state.space.id())? {
            // Beside an unreadable pack it may be there, unreadable: never
            // "not admitted" then (council s18 r3).
            return Err(
                self.explain_unreadable(NativeClientError::Missing("Step admitted to this Space"))
            );
        }
        let step = reader
            .get_step(step)?
            .ok_or(NativeClientError::Missing("Step"))?;
        read_tree_selected(&reader, step.root_tree_id(), Some(selected))
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_transition(
        &self,
        source: &WorkspaceState,
        target_step: StepId,
        active_layer: Option<LayerId>,
        after: Vec<CheckoutProjectionEntry>,
        created: Option<(Step, PreparedSnapshot)>,
        restored_view: Option<RepositoryView>,
        kind: OperationKind,
        summary: &str,
        faults: &dyn MaterializationFaults,
    ) -> Result<()> {
        self.apply_projection_transition(
            source,
            None,
            target_step,
            active_layer,
            after,
            created,
            restored_view,
            kind,
            summary,
            vec![],
            faults,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_rewrite_transition(
        &self,
        source: &WorkspaceState,
        target_step: StepId,
        active_layer: Option<LayerId>,
        after: Vec<CheckoutEntry>,
        created: Option<(Step, PreparedSnapshot)>,
        restored_view: Option<RepositoryView>,
        kind: OperationKind,
        summary: &str,
        rewrite_map: Vec<RewriteTarget>,
        faults: &dyn MaterializationFaults,
    ) -> Result<()> {
        self.apply_projection_transition(
            source,
            None,
            target_step,
            active_layer,
            after.iter().map(CheckoutProjectionEntry::from).collect(),
            created,
            restored_view,
            kind,
            summary,
            rewrite_map,
            faults,
        )
    }

    #[allow(clippy::too_many_arguments)]
    /// `before`: the base Step's projection, when the caller read it.
    fn apply_projection_transition(
        &self,
        source: &WorkspaceState,
        before: Option<Vec<CheckoutProjectionEntry>>,
        target_step: StepId,
        active_layer: Option<LayerId>,
        after: Vec<CheckoutProjectionEntry>,
        created: Option<(Step, PreparedSnapshot)>,
        restored_view: Option<RepositoryView>,
        kind: OperationKind,
        summary: &str,
        rewrite_map: Vec<RewriteTarget>,
        faults: &dyn MaterializationFaults,
    ) -> Result<()> {
        let before = match before {
            Some(before) => before,
            None => {
                let _span = layrs_store_local::perf::span("transition.read_before_projection");
                self.read_step_projection_in(source.space.id(), &base_step(source)?)?
            }
        };
        // Projections are metadata only. The Store copy of every displaced
        // base file is verified before the journal; target bytes are proven
        // while staged, and a staging failure leaves the checkout untouched
        // with its journal closed.
        let span = layrs_store_local::perf::span("transition.verify_displaced");
        self.verify_displaced_content(&before, &after)?;
        drop(span);
        let stamp = MutationStamp::fresh()?;
        // Only the projection's Tree id is needed (the materializer checks it
        // against `after`); it is memoized, unlike a full snapshot build.
        let span = layrs_store_local::perf::span("transition.tree_id");
        let materialized_tree = layrs_store_local::scm_v1::checkout::projection_tree_id(&after)?;
        drop(span);
        let prepare_span = layrs_store_local::perf::span("transition.prepare_batch");
        let reference_view = restored_view.as_ref().unwrap_or(&source.view);
        let states = source
            .view
            .worktrees()
            .iter()
            .map(|w| {
                if w.worktree_id() == self.worktree_id() {
                    if let Some(historical) = restored_view.as_ref().and_then(|view| {
                        view.worktrees()
                            .iter()
                            .find(|s| s.worktree_id() == self.worktree_id())
                    }) {
                        return historical.clone();
                    }
                    WorktreeViewState::new(
                        w.worktree_id().clone(),
                        active_layer.clone(),
                        Some(target_step.clone()),
                        Some(materialized_tree.clone()),
                        WorktreeStatus::Ready,
                    )
                } else {
                    w.clone()
                }
            })
            .collect();
        let heads = reference_view
            .layer_heads()
            .iter()
            .map(|h| {
                if created.is_some() && Some(h.layer_id()) == active_layer.as_ref() {
                    LayerHeadSet::new(h.layer_id().clone(), vec![target_step.clone()])
                } else {
                    Ok(h.clone())
                }
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let next = RepositoryView::new(
            source.space.id().clone(),
            heads,
            reference_view.marker_ids().to_vec(),
            reference_view.release_ids().to_vec(),
            states,
        )?;
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let current = reader
            .current_repository_view(source.space.id())?
            .ok_or(NativeClientError::Missing("current View"))?;
        let heads = reader.operation_heads(source.space.id())?;
        if reader
            .worktree_active_operation(self.worktree_id())?
            .as_ref()
            != Some(source.operation.id())
        {
            return Err(NativeClientError::StaleCapture);
        }
        let operation = Operation::new(
            stamp.operation_id.clone(),
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            next.id().clone(),
            kind,
            summary,
            rewrite_map,
            None,
            None,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let mut objects = vec![CanonicalObject::RepositoryView(next.clone())];
        if let Some((step, snapshot)) = created {
            // As a capture: only new objects, and no second form of a File
            // the Space already holds (a revert rebuilds existing files;
            // council s16 r2).
            objects.extend(
                prepare::new_objects(&reader, source.space.id(), snapshot.objects().to_vec())?
                    .in_one_form(),
            );
            objects.push(CanonicalObject::Step(step));
        }
        let admissions = prepare::admissions(source.space.id(), &objects);
        let batch = WriteBatch::new(
            stamp.transaction_id,
            objects,
            vec![EntityRecord::Operation(operation.clone())],
            admissions,
            vec![
                StoreMutation::RepositoryView(RepositoryViewCas::new(
                    source.space.id().clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    next.id().clone(),
                )?),
                StoreMutation::OperationHeads(OperationHeadsCas::new(
                    source.space.id().clone(),
                    heads.clone(),
                    operation.id().clone(),
                    super::worktree_operations::advance_heads(
                        &heads,
                        source.operation.id(),
                        operation.id(),
                    ),
                )?),
                StoreMutation::WorktreeActiveOperation(WorktreeActiveOperationCas::new(
                    self.worktree_id().clone(),
                    source.operation.id().clone(),
                    operation.id().clone(),
                )?),
            ],
        )?;
        drop(reader);
        drop(store);
        drop(prepare_span);
        // The materializer takes the Store exclusively: the held session is
        // handed over for its first reads and the staging, and released
        // before that.
        let session = self.take_held_session();
        let _span = layrs_store_local::perf::span("transition.materialize");
        self.materialize_projection(&before, &after, &batch, faults, session)
    }

    /// Materializes `before` -> `after` together with `batch`: every written
    /// file is staged from the Store, or from `batch`'s own new objects (a
    /// merge's resolved content), and proven against its FileId while staged.
    pub(super) fn materialize_projection(
        &self,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
        batch: &WriteBatch,
        faults: &dyn MaterializationFaults,
        session: Option<scm_v1::NativeStoreOpen>,
    ) -> Result<()> {
        // `after` by path: searched in place when sorted (a projection is),
        // else through a map.
        let sorted = after.windows(2).all(|pair| pair[0].path < pair[1].path);
        let map: Option<BTreeMap<_, _>> =
            (!sorted).then(|| after.iter().map(|e| (e.path.as_str(), e)).collect());
        let find = |path: &str| match &map {
            Some(map) => map.get(path).copied(),
            None => after
                .binary_search_by(|entry| entry.path.as_str().cmp(path))
                .ok()
                .map(|index| &after[index]),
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
        let write_shared = |path: &str, output: &mut dyn std::io::Write| {
            let entry =
                find(path).ok_or_else(|| std::io::Error::other("prepared restore file absent"))?;
            staging_store.with_reader(|reader| {
                restore_projection::write_file(reader, batch.canonical_objects(), entry, output)
            })
        };
        let mut write_file =
            |path: &str, output: &mut dyn std::io::Write| write_shared(path, output);
        let mut read_chunk = |_: &ChunkId| {
            Err(StoreError::Corruption {
                message: "unexpected restore chunk source".into(),
            })
        };
        let applied = scm_v1::materialize::apply_checkout_with_sources_bound_metadata(
            self.store_root(),
            self.store_identity(),
            self.metadata_identity(),
            self.worktree_id(),
            before,
            after,
            batch,
            faults,
            &mut scm_v1::materialize::CheckoutSources {
                chunks: &[],
                read_chunk: &mut read_chunk,
                write_file: &mut write_file,
                end_staging: Some(&mut end_staging),
                write_file_shared: Some(&write_shared),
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

pub(super) fn snapshot_entries(entries: &[CheckoutEntry]) -> Result<PreparedSnapshot> {
    let mut builder = SnapshotBuilder::new(SnapshotLimits::default());
    for e in entries {
        match &e.content {
            CheckoutContent::File { bytes, executable } => {
                builder.add_file(RepoPath::parse(&e.path)?, bytes, *executable)?
            }
            CheckoutContent::Symlink { target } => {
                builder.add_symlink(RepoPath::parse(&e.path)?, target)?
            }
        }
    }
    builder.finish()
}

fn read_tree(reader: &impl ScmReader, root: &TreeId) -> Result<Vec<CheckoutEntry>> {
    read_tree_selected(reader, root, None)
}

/// As `read_tree`, but with `selected` only those paths carry content (and are
/// returned); Trees are still walked in full so limits and order are unchanged.
pub(super) fn read_tree_selected(
    reader: &impl ScmReader,
    root: &TreeId,
    selected: Option<&BTreeSet<String>>,
) -> Result<Vec<CheckoutEntry>> {
    let mut pending = vec![(String::new(), root.clone(), 0)];
    let mut files: BTreeMap<String, CheckoutContent> = BTreeMap::new();
    // Reuse bytes already verified during this read, without a persistent cache
    // or another copy retained for every unique file. Modes belong to entries.
    let mut verified_files: BTreeMap<FileId, String> = BTreeMap::new();
    let mut total = 0_usize;
    let mut entries = 0_usize;
    let mut visited = BTreeSet::new();
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth > 128
            || files.len() + pending.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES
            || !visited.insert((prefix.clone(), id.clone()))
        {
            return Err(NativeClientError::InvalidState("Tree traversal limit"));
        }
        let tree = reader
            .get_tree(&id)?
            .ok_or(NativeClientError::Missing("Tree"))?;
        for entry in tree.entries() {
            entries += 1;
            if entries > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
                return Err(NativeClientError::InvalidState("Tree traversal limit"));
            }
            let path = if prefix.is_empty() {
                entry.name().as_str().to_owned()
            } else {
                format!("{prefix}/{}", entry.name().as_str())
            };
            let content = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => {
                    pending.push((path, tree_id.clone(), depth + 1));
                    continue;
                }
                TreeEntryTarget::File { .. } | TreeEntryTarget::Symlink { .. }
                    if selected.is_some_and(|selected| !selected.contains(&path)) =>
                {
                    continue;
                }
                TreeEntryTarget::File { file_id } => {
                    if let Some(CheckoutContent::File { bytes, .. }) =
                        verified_files.get(file_id).and_then(|path| files.get(path))
                    {
                        total = total.checked_add(bytes.len()).ok_or(
                            NativeClientError::InvalidState("materialization size overflow"),
                        )?;
                        if total > 256 * 1024 * 1024 {
                            return Err(NativeClientError::InvalidState(
                                "materialization total limit exceeded",
                            ));
                        }
                        let content = CheckoutContent::File {
                            bytes: bytes.clone(),
                            executable: entry.executable(),
                        };
                        files.insert(path, content);
                        continue;
                    }
                    let FileAvailability::Present(available) = reader.file_availability(file_id)?
                    else {
                        return Err(NativeClientError::Missing("File content"));
                    };
                    let manifest = reader
                        .get_file_manifest(&available.verified_manifest_ids()[0])?
                        .ok_or(NativeClientError::Missing("FileManifest"))?;
                    if manifest.byte_length() > 64 * 1024 * 1024 {
                        return Err(NativeClientError::InvalidState(
                            "materialization file limit exceeded",
                        ));
                    }
                    total = total.checked_add(manifest.byte_length() as usize).ok_or(
                        NativeClientError::InvalidState("materialization size overflow"),
                    )?;
                    if total > 256 * 1024 * 1024 {
                        return Err(NativeClientError::InvalidState(
                            "materialization total limit exceeded",
                        ));
                    }
                    let mut chunks = BTreeMap::new();
                    for part in manifest.chunks() {
                        chunks.insert(
                            part.chunk_id().clone(),
                            reader
                                .get_chunk(part.chunk_id())?
                                .ok_or(NativeClientError::Missing("Chunk"))?,
                        );
                    }
                    let bytes =
                        manifest.reconstruct(|id| chunks.get(id).map(|c| c.bytes().to_vec()))?;
                    verified_files.insert(file_id.clone(), path.clone());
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
                TreeEntryTarget::Tombstone { .. } => continue,
                TreeEntryTarget::Conflict { .. } => {
                    return Err(NativeClientError::InvalidState(
                        "resolve structured conflicts before materialization",
                    ))
                }
            };
            files.insert(path, content);
        }
    }
    Ok(files
        .into_iter()
        .map(|(path, content)| CheckoutEntry { path, content })
        .collect())
}

/// A batch refused because the Store moved since it was prepared (its CAS
/// no longer holds), whether reported directly or through the materializer.
fn stale_batch(error: &NativeClientError) -> bool {
    match error {
        NativeClientError::Store(StoreError::CasMismatch { .. }) => true,
        NativeClientError::Filesystem(error) => error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<StoreError>())
            .is_some_and(|inner| matches!(inner, StoreError::CasMismatch { .. })),
        _ => false,
    }
}
