//! The local state that a transfer starts from, and what it must still be when
//! the transfer ends.
use super::*;
use crate::native_scm::worktree_operations::own_worktree;

/// Whether some Layer has several heads, of which none is the state to follow.
pub(super) fn is_divergent(heads: &[LayerHeadSet]) -> bool {
    heads.iter().any(|heads| heads.step_ids().len() > 1)
}

pub(super) fn is_edited(workspace: &NativeWorkspace, state: &WorkspaceState) -> RemoteResult<bool> {
    if workspace.needs_repair()? {
        return Err(NativeRemoteError::Local(NativeClientError::NeedsRepair));
    }
    let files = workspace.capture_projection_streaming(state, SnapshotLimits::streaming())?;
    Ok(own_worktree(state)?.materialized_tree_id() != Some(files.root_tree_id()))
}

pub(super) fn require_unedited(
    workspace: &NativeWorkspace,
    state: &WorkspaceState,
) -> RemoteResult<()> {
    if !is_edited(workspace, state)? {
        return Ok(());
    }
    if !is_same_state(state, &workspace.state()?) {
        return Err(NativeRemoteError::Local(NativeClientError::StaleCapture));
    }
    Err(NativeRemoteError::Invalid(
        "checkout has edits; capture, resolve or preserve them first",
    ))
}

/// The state that holds the files of the checkout, captured from `state`. With
/// several heads or a conflict nothing tells which head the edits continue: an
/// edited checkout is then refused, never claimed by one of them.
pub(super) fn captured(
    workspace: &NativeWorkspace,
    state: WorkspaceState,
) -> RemoteResult<WorkspaceState> {
    let conflicted = own_worktree(&state)?.status() == WorktreeStatus::Conflicted;
    if conflicted || is_divergent(state.view.layer_heads()) {
        require_unedited(workspace, &state)?;
        return Ok(state);
    }
    workspace.capture()?;
    Ok(workspace.state()?)
}

/// Whether no operation came between two readings of a project.
pub(super) fn is_same_state(one: &WorkspaceState, other: &WorkspaceState) -> bool {
    one.operation.id() == other.operation.id()
        && one.view.id() == other.view.id()
        && one.worktree == other.worktree
}

/// The state and the binding from which a transfer goes on without their lock.
pub(super) struct Source {
    pub(super) state: WorkspaceState,
    binding: Option<Vec<u8>>,
}

impl Source {
    pub(super) fn read(workspace: &NativeWorkspace, state: WorkspaceState) -> RemoteResult<Self> {
        Ok(Self {
            state,
            binding: binding_bytes(workspace)?,
        })
    }

    /// Refuses when another process has moved either, or when files were edited.
    pub(super) fn require_unchanged(&self, workspace: &NativeWorkspace) -> RemoteResult<()> {
        let current = workspace.state()?;
        if binding_bytes(workspace)? != self.binding || !is_same_state(&current, &self.state) {
            return Err(NativeRemoteError::Local(NativeClientError::StaleCapture));
        }
        require_unedited(workspace, &current)
    }
}
