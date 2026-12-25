//! Prepared local rewrites. Immutable Steps and named points remain reachable
//! through old Operations; acceptance only moves the selected active Layer.
use super::Result;
use super::{
    merge,
    projection::proposed_projection,
    references::{admitted_step, base_step},
    *,
};
use layrs_core::scm::*;
#[path = "rewrite_conflict.rs"]
mod conflicted;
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
    pub fn conflicts(&self) -> &[PlannedConflict] {
        &self.bundle.conflicts
    }
}
fn reconciliation_error(error: impl std::fmt::Display) -> NativeClientError {
    NativeClientError::InvalidSnapshot(format!("rewrite: {error}"))
}
fn active_layer(state: &WorkspaceState) -> Result<LayerId> {
    let base = base_step(state)?;
    let worktree = state
        .view
        .worktrees()
        .iter()
        .find(|entry| entry.worktree_id() == state.worktree.id())
        .ok_or(NativeClientError::Missing("active Worktree"))?;
    let layer = worktree
        .active_layer_id()
        .ok_or(NativeClientError::InvalidState(
            "rewrite requires an active Layer",
        ))?;
    let heads = state
        .view
        .layer_heads()
        .iter()
        .find(|heads| heads.layer_id() == layer)
        .ok_or(NativeClientError::Missing("active Layer heads"))?;
    if heads.step_ids() != [base] {
        return Err(NativeClientError::NeedsIntegration);
    }
    Ok(layer.clone())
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
        let layer = active_layer(&state)?;
        let target = base_step(&state)?;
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
        self.rewrite_plan(
            &store,
            state,
            layer,
            kind,
            bundle,
            &target,
            map,
            description,
        )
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
        let layer = active_layer(&state)?;
        let target = base_step(&state)?;
        let limits = GraphMergeLimits::default();
        let reader = NativeScmReader::new(&store)?;
        let input = merge::load_objects(
            &reader,
            state.space.id(),
            vec![target.clone()],
            merge::TreeScope::Heads,
            limits,
        )?;
        let objects = &input.objects;
        let mut selected = vec![];
        let mut cursor = target.clone();
        let parents = loop {
            let step = admitted_step(&reader, state.space.id(), &cursor)?;
            if step.parent_step_ids().len() > 1 {
                return Err(NativeClientError::InvalidState(
                    "squash range must be linear; merge Steps unsupported",
                ));
            }
            selected.push(cursor.clone());
            if &cursor == first {
                break step.parent_step_ids().to_vec();
            }
            cursor = step
                .parent_step_ids()
                .first()
                .ok_or(NativeClientError::InvalidState(
                    "squash start is not on active linear ancestry",
                ))?
                .clone();
            if selected.len() >= limits.max_steps {
                return Err(NativeClientError::InvalidState("squash selection limit"));
            }
        };
        if selected.len() < 2 {
            return Err(NativeClientError::InvalidState(
                "squash requires at least two contiguous Steps",
            ));
        }
        let step = Step::new(parents, objects.steps[&target].root_tree_id().clone())?;
        let map = selected
            .into_iter()
            .map(|old| RewriteTarget::new(old, vec![step.id().clone()]))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let bundle = InstallationBundle {
            step,
            trees: vec![],
            conflicts: vec![],
            chunks: vec![],
            file_manifests: vec![],
        };
        self.rewrite_plan(
            &store,
            state,
            layer,
            NativeRewriteKind::Squash,
            bundle,
            &target,
            map,
            format!("Squash linear range from Step {first}"),
        )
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
        let Some(after) = &plan.after else {
            return self.apply_conflicted_rewrite(plan);
        };
        let kind = match plan.summary.kind {
            NativeRewriteKind::Revert => OperationKind::Revert,
            _ => OperationKind::RewriteSteps,
        };
        self.apply_transition(
            &plan.state,
            plan.before.clone(),
            plan.summary.proposed_step.id().clone(),
            Some(plan.summary.target_layer_id.clone()),
            after.clone(),
            Some(merge::bundle_objects(plan.bundle.clone())?),
            None,
            kind,
            &plan.description,
            plan.summary.rewrite_map.clone(),
            &NoMaterializationFaults,
        )?;
        Ok(plan.summary.proposed_step.id().clone())
    }

    /// The plan that puts `bundle` on `layer`, whose head is `target`.
    #[allow(clippy::too_many_arguments)]
    fn rewrite_plan(
        &self,
        store: &NativeStoreOpen,
        state: WorkspaceState,
        layer: LayerId,
        kind: NativeRewriteKind,
        bundle: InstallationBundle,
        target: &StepId,
        map: Vec<RewriteTarget>,
        description: String,
    ) -> Result<NativeRewritePlan> {
        let before = self.read_step_projection_once_with(store, state.space.id(), target)?;
        let after = if bundle.conflicts.is_empty() {
            let reader = NativeScmReader::new(store)?;
            Some(proposed_projection(&reader, &bundle, target, &before)?)
        } else {
            None
        };
        let summary = NativeRewriteSummary {
            kind,
            expected_operation_id: state.operation.id().clone(),
            expected_view_id: state.view.id().clone(),
            target_heads_before: vec![target.clone()],
            target_layer_id: layer,
            proposed_step: bundle.step.clone(),
            rewrite_map: map,
            conflict_count: bundle.conflicts.len(),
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
