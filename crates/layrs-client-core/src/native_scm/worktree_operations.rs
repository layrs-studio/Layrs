//! A Worktree advances its own Operation without consuming another history.
use super::rooms::heads_beside;
use super::workspace::visit_operations_of;
use super::{NativeClientError, Result, WorkspaceState};
use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::{NativeScmReader, NativeStoreOpen};
use std::collections::BTreeSet;

/// The references that the next Operation of a Worktree moves, as they were
/// read. The Store refuses the batch that moves them if one has changed since.
pub(super) struct Frontier<'s> {
    pub(super) worktree: &'s Worktree,
    pub(super) current: CurrentRepositoryView,
    pub(super) heads: Vec<OperationId>,
}

impl<'s> Frontier<'s> {
    /// Refuses when the Worktree has advanced since `source` was read.
    pub(super) fn read(reader: &impl ScmReader, source: &'s WorkspaceState) -> Result<Self> {
        let active = reader.worktree_active_operation(source.worktree.id())?;
        if active.as_ref() != Some(source.operation.id()) {
            return Err(NativeClientError::StaleCapture);
        }
        Self::of(reader, &source.worktree)
    }

    /// For a `worktree` read by `reader` itself.
    pub(super) fn of(reader: &impl ScmReader, worktree: &'s Worktree) -> Result<Self> {
        Ok(Self {
            worktree,
            current: reader
                .current_repository_view(worktree.space_id())?
                .ok_or(NativeClientError::Missing("current View"))?,
            heads: reader.operation_heads(worktree.space_id())?,
        })
    }

    /// Moves them to `operation`, whose result is `view`.
    pub(super) fn advance(
        &self,
        view: &RepositoryView,
        operation: &OperationId,
    ) -> Result<Vec<StoreMutation>> {
        let space = self.worktree.space_id();
        let parent = self.worktree.active_operation_id();
        Ok(vec![
            StoreMutation::RepositoryView(RepositoryViewCas::new(
                space.clone(),
                self.current.generation(),
                self.current.view_id().cloned(),
                view.id().clone(),
            )?),
            StoreMutation::OperationHeads(OperationHeadsCas::new(
                space.clone(),
                self.heads.clone(),
                operation.clone(),
                advance_heads(&self.heads, parent, operation),
            )?),
            StoreMutation::WorktreeActiveOperation(WorktreeActiveOperationCas::new(
                self.worktree.id().clone(),
                parent.clone(),
                operation.clone(),
            )?),
        ])
    }
}

/// Refuses a Worktree whose files are not those of its Step.
pub(super) fn check_ready(state: &WorktreeViewState) -> Result<()> {
    match state.status() {
        WorktreeStatus::Ready => Ok(()),
        WorktreeStatus::Conflicted => Err(NativeClientError::Refused(ON_A_CONFLICT.into())),
        WorktreeStatus::Stale => Err(NativeClientError::Refused(
            "this folder is still being made: if that stopped, `layrs room resume` ends it".into(),
        )),
        WorktreeStatus::NeedsRepair => Err(NativeClientError::NeedsRepair),
    }
}

pub(super) const ON_A_CONFLICT: &str =
    "the folder stands on a conflict: resolve it first (see `layrs weave conflicts`), or go back with `layrs undo`, which keeps your edits";

pub(super) const EDITS_ON_A_CONFLICT: &str =
    "the folder has edits beside its conflict: put them aside, or go back with `layrs undo`, which keeps them";

/// The state in `source` of its own Worktree.
pub(super) fn own_worktree(source: &WorkspaceState) -> Result<&WorktreeViewState> {
    let own = source.own_worktree();
    own.ok_or(NativeClientError::Missing("Worktree state"))
}

/// Its state once it holds the files of `step`, whose root is `tree`.
pub(super) fn ready_on(
    source: &WorkspaceState,
    layer: &LayerId,
    step: &StepId,
    tree: &TreeId,
) -> WorktreeViewState {
    WorktreeViewState::new(
        source.worktree.id().clone(),
        Some(layer.clone()),
        Some(step.clone()),
        Some(tree.clone()),
        WorktreeStatus::Ready,
    )
}

/// Its state while it keeps its files and waits for conflicts to be resolved.
pub(super) fn waiting(own: &WorktreeViewState) -> WorktreeViewState {
    WorktreeViewState::new(
        own.worktree_id().clone(),
        own.active_layer_id().cloned(),
        own.base_step_id().cloned(),
        own.materialized_tree_id().cloned(),
        WorktreeStatus::Conflicted,
    )
}

/// The Layer heads of `source` once `step` is the only head of `layer`.
pub(super) fn moved_heads(
    source: &WorkspaceState,
    layer: &LayerId,
    step: &StepId,
) -> Result<Vec<LayerHeadSet>> {
    let moved = |heads: &LayerHeadSet| {
        if heads.layer_id() == layer {
            LayerHeadSet::new(layer.clone(), vec![step.clone()])
        } else {
            Ok(heads.clone())
        }
    };
    let layers: std::result::Result<Vec<_>, _> =
        source.view.layer_heads().iter().map(moved).collect();
    Ok(layers?)
}

/// The View of `source` with those `layers`, and that state for its own Worktree.
pub(super) fn next_view(
    source: &WorkspaceState,
    layers: Vec<LayerHeadSet>,
    worktree: WorktreeViewState,
) -> Result<RepositoryView> {
    moved_view(&source.view, layers, worktree)
}

/// `view` with those `layers`, and that state for its Worktree.
pub(super) fn moved_view(
    view: &RepositoryView,
    layers: Vec<LayerHeadSet>,
    worktree: WorktreeViewState,
) -> Result<RepositoryView> {
    let mut worktrees = view.worktrees().to_vec();
    worktrees.retain(|state| state.worktree_id() != worktree.worktree_id());
    worktrees.push(worktree);
    Ok(RepositoryView::new(
        view.space_id().clone(),
        layers,
        view.marker_ids().to_vec(),
        view.release_ids().to_vec(),
        worktrees,
    )?)
}

/// The View of `source` once `layer` stands on `step`. Its own Worktree, if it
/// is on that Layer, holds the files of the Step; while the Step has conflicts
/// it keeps its files and waits for their resolution.
pub(super) fn view_on_step(
    source: &WorkspaceState,
    layer: &LayerId,
    step: &Step,
    conflicted: bool,
) -> Result<RepositoryView> {
    let own = own_worktree(source)?;
    let worktree = if own.active_layer_id() != Some(layer) {
        own.clone()
    } else if conflicted {
        waiting(own)
    } else {
        ready_on(source, layer, step.id(), step.root_tree_id())
    };
    next_view(source, moved_heads(source, layer, step.id())?, worktree)
}

/// The parent may already be an ancestor of a different Worktree's head.
/// Only an actual parent head is replaced; all independent heads survive.
pub(super) fn advance_heads(
    heads: &[OperationId],
    parent: &OperationId,
    next: &OperationId,
) -> Vec<OperationId> {
    let mut result: BTreeSet<_> = heads.iter().filter(|id| *id != parent).cloned().collect();
    result.insert(next.clone());
    result.into_iter().collect()
}

/// Whether `worktree` had `step` as a last Step of `layer`: if it no longer has, it left
/// it, by an undo or a squash.
fn had_as_last(
    reader: &NativeScmReader<'_>,
    worktree: &Worktree,
    layer: &LayerId,
    step: &StepId,
) -> Result<bool> {
    let mut had = false;
    visit_operations_of(reader, worktree, usize::MAX, |reader, operation| {
        let view = reader.get_repository_view(operation.resulting_view_id())?;
        let view = view.ok_or(NativeClientError::Missing("earlier View"))?;
        had = view.heads_of(layer).contains(step);
        Ok(!had)
    })?;
    Ok(had)
}

/// Preserve every observed frontier of the captured Layer. The new Step has
/// exactly `base` as its parent: remove only ancestors subsumed by that Step.
pub(super) fn capture_layer_heads(
    store: &NativeStoreOpen,
    view: &RepositoryView,
    frontier: &Frontier<'_>,
    layer: &LayerId,
    base: &StepId,
    next: &StepId,
) -> Result<LayerHeadSet> {
    let reader = &NativeScmReader::new(store)?;
    let mut others = BTreeSet::new();
    for operation_id in &frontier.heads {
        let operation = reader
            .get_operation(operation_id)?
            .ok_or(NativeClientError::Missing("Operation head"))?;
        if operation.space_id() != view.space_id() {
            return Err(NativeClientError::InvalidState(
                "cross-Space Operation head",
            ));
        }
        let other = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("head View"))?;
        for step in other.heads_of(layer) {
            if step != base && !reader.is_step_ancestor(step, base)? {
                others.insert(step.clone());
            }
        }
    }
    let mut candidates: BTreeSet<_> = view.heads_of(layer).iter().cloned().collect();
    others.retain(|step| !candidates.contains(step));
    if !others.is_empty() {
        let beside = heads_beside(store, frontier.worktree.id(), layer)?;
        others.retain(|step| beside.contains(step));
    }
    for step in others {
        if !had_as_last(reader, frontier.worktree, layer, &step)? {
            candidates.insert(step);
        }
    }
    let mut preserved = Vec::new();
    let mut next_subsumed = false;
    let next_exists = reader.get_step(next)?.is_some();
    for candidate in &candidates {
        if candidate == next || candidate == base || reader.is_step_ancestor(candidate, base)? {
            continue;
        }
        if next_exists && reader.is_step_ancestor(next, candidate)? {
            next_subsumed = true;
        }
        let mut subsumed = false;
        for other in &candidates {
            if other != candidate && reader.is_step_ancestor(candidate, other)? {
                subsumed = true;
                break;
            }
        }
        if !subsumed {
            preserved.push(candidate.clone());
        }
    }
    if !next_subsumed {
        preserved.push(next.clone());
    }
    Ok(LayerHeadSet::new(layer.clone(), preserved)?)
}
