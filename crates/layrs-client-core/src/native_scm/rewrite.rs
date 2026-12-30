//! Prepared local rewrites. Immutable Steps and named points remain reachable
//! through old Operations; acceptance only moves the selected active Layer.
use super::Result;
use super::{
    merge,
    projection::proposed_projection,
    references::{admitted_step, base_step, layer_heads},
    restore::Transition,
    worktree_operations::{own_worktree, view_on_step, ON_A_CONFLICT},
    *,
};
use layrs_core::scm::*;
use layrs_store_local::scm_v1::{
    checkout::CheckoutProjectionEntry, materialize::NoMaterializationFaults, NativeScmReader,
    NativeStoreOpen,
};
use layrs_weave::{
    graph_merge::{self, GraphMergeLimits, InstallationBundle, PlannedConflict},
    reconciliation::FileMergePolicy,
};

#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeRewriteKind {
    Replay,
    Squash,
    Revert,
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeRewriteSummary {
    pub kind: NativeRewriteKind,
    pub expected_operation_id: OperationId,
    pub expected_view_id: RepositoryViewId,
    pub target_layer_id: LayerId,
    pub target_heads_before: Vec<StepId>,
    pub proposed_step: Step,
    pub rewrite_map: Vec<RewriteTarget>,
    pub conflict_count: usize,
    pub markers_unchanged: Vec<MarkerId>,
    pub releases_unchanged: Vec<ReleaseId>,
}

pub struct NativeRewritePlan {
    state: WorkspaceState,
    summary: NativeRewriteSummary,
    description: String,
    bundle: InstallationBundle,
    before: Vec<CheckoutProjectionEntry>,
    /// The rewritten checkout; none while the result has conflicts.
    after: Option<Vec<CheckoutProjectionEntry>>,
}
impl NativeRewritePlan {
    pub fn summary(&self) -> &NativeRewriteSummary {
        &self.summary
    }
    pub fn conflicts(&self) -> Vec<&PlannedConflict> {
        self.bundle.open_conflicts()
    }
}
fn reconciliation_error(error: impl std::fmt::Display) -> NativeClientError {
    NativeClientError::InvalidSnapshot(format!("rewrite: {error}"))
}
/// The active Layer and its only head, on which the Worktree stands.
fn active_head(state: &WorkspaceState) -> Result<(LayerId, StepId)> {
    if state.conflicted() {
        return Err(NativeClientError::Refused(ON_A_CONFLICT.into()));
    }
    let base = base_step(state)?;
    let layer = own_worktree(state)?
        .active_layer_id()
        .ok_or(NativeClientError::InvalidState(
            "rewrite requires an active Layer",
        ))?;
    if layer_heads(state, layer)? != [base.clone()] {
        return Err(NativeClientError::NeedsIntegration);
    }
    Ok((layer.clone(), base))
}

/// The Steps from `last` back to `first`, each the only parent of the one before.
fn linear_range(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    first: &StepId,
    last: StepId,
) -> Result<Vec<Step>> {
    let mut range = vec![];
    let mut next = Some(last);
    while let Some(id) = next {
        if range.len() >= GraphMergeLimits::default().max_steps {
            return Err(NativeClientError::InvalidState("squash selection limit"));
        }
        let step = admitted_step(reader, space, &id)?;
        if step.parent_step_ids().len() > 1 {
            return Err(NativeClientError::InvalidState(
                "squash range must be linear; merge Steps unsupported",
            ));
        }
        next = step.parent_step_ids().first().cloned();
        range.push(step);
        if &id == first {
            return Ok(range);
        }
    }
    Err(NativeClientError::InvalidState(
        "squash start is not on active linear ancestry",
    ))
}

impl NativeWorkspace {
    /// Captures pending work first. The returned plan is pinned to that exact
    /// resulting Operation/View, and must be explicitly accepted afterwards.
    pub fn prepare_replay(
        &self,
        source: &StepId,
        mainline: Option<&StepId>,
    ) -> Result<NativeRewritePlan> {
        self.prepare_delta(source, mainline, false, true)
    }
    pub fn prepare_revert(
        &self,
        source: &StepId,
        mainline: Option<&StepId>,
    ) -> Result<NativeRewritePlan> {
        self.prepare_delta(source, mainline, true, true)
    }
    pub fn preview_replay(
        &self,
        source: &StepId,
        mainline: Option<&StepId>,
    ) -> Result<NativeRewritePlan> {
        self.prepare_delta(source, mainline, false, false)
    }
    pub fn preview_revert(
        &self,
        source: &StepId,
        mainline: Option<&StepId>,
    ) -> Result<NativeRewritePlan> {
        self.prepare_delta(source, mainline, true, false)
    }
    fn prepare_or_validate_checkout(&self, capture: bool) -> Result<()> {
        if capture {
            self.capture_with_reason(CaptureReason::BeforeOperation)?;
        } else if self.is_dirty()? {
            return Err(NativeClientError::InvalidState(
                "capture pending edits before requesting a read-only preview",
            ));
        }
        Ok(())
    }
    fn prepare_delta(
        &self,
        selected: &StepId,
        mainline: Option<&StepId>,
        inverse: bool,
        capture: bool,
    ) -> Result<NativeRewritePlan> {
        self.prepare_or_validate_checkout(capture)?;
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        let (_, target) = active_head(&state)?;
        let limits = GraphMergeLimits::default();
        let reader = NativeScmReader::new(&store)?;
        let input = merge::load_objects(
            &reader,
            state.space.id(),
            vec![selected.clone(), target.clone()],
            merge::TreeScope::HeadsAndParents,
            limits,
        )?;
        let bundle = graph_merge::plan_replay(
            &input.objects,
            Some(&input.files),
            selected,
            mainline,
            &target,
            inverse,
            FileMergePolicy::default(),
            limits,
        )
        .map_err(reconciliation_error)?;
        let map = if inverse {
            vec![]
        } else {
            vec![RewriteTarget::new(
                selected.clone(),
                vec![bundle.step.id().clone()],
            )?]
        };
        let kind = if inverse {
            NativeRewriteKind::Revert
        } else {
            NativeRewriteKind::Replay
        };
        let description = format!(
            "{} Step {}",
            if inverse { "Revert" } else { "Replay" },
            selected
        );
        self.rewrite_plan(&store, state, kind, bundle, map, description)
    }

    /// Squashes the linear contiguous range first..active-head, inclusive.
    /// At least two Steps are required; merges and detached/multi-head Layers
    /// are rejected instead of choosing an implicit first parent.
    pub fn prepare_squash(&self, first: &StepId) -> Result<NativeRewritePlan> {
        self.squash(first, true)
    }
    pub fn preview_squash(&self, first: &StepId) -> Result<NativeRewritePlan> {
        self.squash(first, false)
    }
    fn squash(&self, first: &StepId, capture: bool) -> Result<NativeRewritePlan> {
        self.prepare_or_validate_checkout(capture)?;
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        let (_, target) = active_head(&state)?;
        let reader = NativeScmReader::new(&store)?;
        let range = linear_range(&reader, state.space.id(), first, target)?;
        let [last, .., oldest] = range.as_slice() else {
            return Err(NativeClientError::InvalidState(
                "squash requires at least two contiguous Steps",
            ));
        };
        let step = Step::new(
            oldest.parent_step_ids().to_vec(),
            last.root_tree_id().clone(),
        )?;
        let map = range
            .iter()
            .map(|old| RewriteTarget::new(old.id().clone(), vec![step.id().clone()]))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let bundle = InstallationBundle {
            step,
            trees: vec![],
            conflicts: vec![],
            open: Default::default(),
            chunks: vec![],
            file_manifests: vec![],
        };
        self.rewrite_plan(
            &store,
            state,
            NativeRewriteKind::Squash,
            bundle,
            map,
            format!("Squash linear range from Step {first}"),
        )
    }

    /// Applies what `prepare` plans, planned again when another command overtook it.
    pub fn rewrite(
        &self,
        prepare: impl Fn() -> Result<NativeRewritePlan>,
    ) -> Result<(NativeRewritePlan, StepId)> {
        self.retry(|| {
            let plan = prepare()?;
            let step = self.apply_rewrite(&plan)?;
            Ok((plan, step))
        })
    }

    /// Does not recapture or reinterpret a stale plan. The materializer verifies
    /// exact disk preconditions and CAS state before publishing the Operation.
    pub fn apply_rewrite(&self, plan: &NativeRewritePlan) -> Result<StepId> {
        if plan.state.worktree.id() != self.worktree_id() {
            return Err(NativeClientError::InvalidState(
                "rewrite belongs to another Worktree",
            ));
        }
        let current = self.state()?;
        if current.operation.id() != plan.state.operation.id()
            || current.view.id() != plan.state.view.id()
        {
            return Err(NativeClientError::StaleCapture);
        }
        let conflicted = plan.after.is_none();
        if conflicted {
            self.check_unchanged(&plan.state)?;
        }
        let step = &plan.summary.proposed_step;
        let transition = Transition {
            stamp: MutationStamp::fresh()?,
            files: Some((&plan.before, plan.after.as_ref().unwrap_or(&plan.before))),
            fast_forward: None,
            view: view_on_step(&plan.state, &plan.summary.target_layer_id, step, conflicted)?,
            created: merge::bundle_objects(plan.bundle.clone())?,
            kind: match plan.summary.kind {
                NativeRewriteKind::Revert => OperationKind::Revert,
                _ => OperationKind::RewriteSteps,
            },
            summary: &plan.description,
            rewrite_map: plan.summary.rewrite_map.clone(),
        };
        self.apply_transition(&plan.state, transition, &NoMaterializationFaults)?;
        Ok(plan.summary.proposed_step.id().clone())
    }

    /// The files stay as they are until a rewrite with conflicts is resolved:
    /// the folder must still be the one that `state` describes.
    fn check_unchanged(&self, state: &WorkspaceState) -> Result<()> {
        let folder = self.capture_projection_streaming(state, SnapshotLimits::streaming())?;
        let own = own_worktree(state)?;
        if own.status() != WorktreeStatus::Ready
            || own.materialized_tree_id() != Some(folder.root_tree_id())
        {
            return Err(NativeClientError::StaleCapture);
        }
        Ok(())
    }

    /// The plan that puts `bundle` on the active Layer.
    fn rewrite_plan(
        &self,
        store: &NativeStoreOpen,
        state: WorkspaceState,
        kind: NativeRewriteKind,
        bundle: InstallationBundle,
        map: Vec<RewriteTarget>,
        description: String,
    ) -> Result<NativeRewritePlan> {
        let (layer, target) = active_head(&state)?;
        let before = self.read_step_projection_once_with(store, state.space.id(), &target)?;
        let after = if bundle.open.is_empty() {
            let reader = NativeScmReader::new(store)?;
            Some(proposed_projection(&reader, &bundle, &target, &before)?)
        } else {
            None
        };
        let summary = NativeRewriteSummary {
            kind,
            expected_operation_id: state.operation.id().clone(),
            expected_view_id: state.view.id().clone(),
            target_heads_before: vec![target],
            target_layer_id: layer,
            proposed_step: bundle.step.clone(),
            rewrite_map: map,
            conflict_count: bundle.open.len(),
            markers_unchanged: state.view.marker_ids().to_vec(),
            releases_unchanged: state.view.release_ids().to_vec(),
        };
        Ok(NativeRewritePlan {
            state,
            summary,
            description,
            bundle,
            before,
            after,
        })
    }
}
