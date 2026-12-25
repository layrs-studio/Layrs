//! A Worktree advances its own Operation without consuming another history.
use super::{NativeClientError, Result, WorkspaceState};
use layrs_core::scm::*;
use layrs_store::scm::*;
use std::collections::BTreeSet;

/// The references that the next Operation of a Worktree moves, as they were
/// read. The Store refuses the batch that moves them if one has changed since.
pub(super) struct Frontier<'s> {
    source: &'s WorkspaceState,
    current: CurrentRepositoryView,
    heads: Vec<OperationId>,
}

impl<'s> Frontier<'s> {
    /// Refuses when the Worktree has advanced since `source` was read.
    pub(super) fn read(reader: &impl ScmReader, source: &'s WorkspaceState) -> Result<Self> {
        let active = reader.worktree_active_operation(source.worktree.id())?;
        if active.as_ref() != Some(source.operation.id()) {
            return Err(NativeClientError::StaleCapture);
        }
        Ok(Self {
            source,
            current: reader
                .current_repository_view(source.space.id())?
                .ok_or(NativeClientError::Missing("current View"))?,
            heads: reader.operation_heads(source.space.id())?,
        })
    }

    /// Moves them to `operation`, whose result is `view`.
    pub(super) fn advance(
        &self,
        view: &RepositoryView,
        operation: &OperationId,
    ) -> Result<Vec<StoreMutation>> {
        let (space, parent) = (self.source.space.id(), self.source.operation.id());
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
                self.source.worktree.id().clone(),
                parent.clone(),
                operation.clone(),
            )?),
        ])
    }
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
    let view = &source.view;
    let layers = (view.layer_heads().iter())
        .map(|heads| {
            if heads.layer_id() == layer {
                LayerHeadSet::new(layer.clone(), vec![step.id().clone()])
            } else {
                Ok(heads.clone())
            }
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let worktrees = (view.worktrees().iter())
        .map(|state| {
            let moved = state.worktree_id() == source.worktree.id()
                && state.active_layer_id() == Some(layer);
            let (base, tree, status) = match (moved, conflicted) {
                (false, _) => return state.clone(),
                (true, true) => (
                    state.base_step_id(),
                    state.materialized_tree_id(),
                    WorktreeStatus::Conflicted,
                ),
                (true, false) => (
                    Some(step.id()),
                    Some(step.root_tree_id()),
                    WorktreeStatus::Ready,
                ),
            };
            WorktreeViewState::new(
                state.worktree_id().clone(),
                Some(layer.clone()),
                base.cloned(),
                tree.cloned(),
                status,
            )
        })
        .collect();
    Ok(RepositoryView::new(
        source.space.id().clone(),
        layers,
        view.marker_ids().to_vec(),
        view.release_ids().to_vec(),
        worktrees,
    )?)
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

/// Preserve every observed frontier of the captured Layer. The new Step has
/// exactly `base` as its parent: remove only ancestors subsumed by that Step.
pub(super) fn capture_layer_heads(
    reader: &impl ScmReader,
    view: &RepositoryView,
    heads: &[OperationId],
    layer: &LayerId,
    base: &StepId,
    next: &StepId,
) -> Result<LayerHeadSet> {
    let mut candidates = BTreeSet::new();
    for operation_id in heads {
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
        if let Some(h) = other.layer_heads().iter().find(|h| h.layer_id() == layer) {
            candidates.extend(h.step_ids().iter().cloned());
        }
    }
    if let Some(h) = view.layer_heads().iter().find(|h| h.layer_id() == layer) {
        candidates.extend(h.step_ids().iter().cloned());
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
