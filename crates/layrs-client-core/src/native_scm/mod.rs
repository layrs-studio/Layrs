//! Native SCM preparation and admission, shared by the CLI and Desktop.
//!
//! Disk capture verifies checkout identity and bounded reads before preparing
//! a mutation. Materialization requires a separate recoverable write protocol.
//! No direct SQL is performed here. Prepared changes carry exact expectations
//! and remain retryable after a lost commit response.

mod admin;
mod capture;
mod commands;
mod credentials;
mod filesystem;
pub use admin::{
    AdministrationCommand, NativeArchiveTeamRequest, NativeTeamRequest, NativeTeamRole,
};
mod collaboration;
pub use collaboration::{
    CancelRunRequest, CollaborationCommand, CorrectCommentRequest, PublishReleaseRequest,
    ReviewAction, ReviewAnchor, ReviewDecision, ReviewProposal, RevokeReleaseRequest,
};
pub use credentials::{execute_remote, NativeRemoteAction, NativeRemoteRequest};
mod diagnostics;
mod diff;
pub use diagnostics::diagnose_checkout;
mod history;
mod workflow_merge;
pub use history::{
    OperationHistoryCursor, OperationHistoryFilter, OperationHistoryPage, StepHistoryCursor,
    StepHistoryFilter, StepHistoryPage,
};
pub use workflow_merge::{NativeMerge, NativeMergePlan};
mod local_identity;
pub use local_identity::LocalIdentity;
mod maintenance;
pub use maintenance::{
    run_detached_maintenance, run_maintenance_passes, start_due_maintenance, MaintenancePasses,
    MAINTENANCE_COMMAND,
};
mod merge;
mod rewrite;
pub use rewrite::{NativeRewriteKind, NativeRewritePlan, NativeRewriteSummary};
mod references;
mod restore;
pub use restore::{RestoredStep, RestoredView};
#[cfg(test)]
mod overtaken_tests;
mod restore_preview;
mod restore_projection;
pub use restore_preview::{NativeRestorePreview, RestoreCollision, RestoreExpectation};
mod prepare;
mod projection;
pub mod remote;
mod remote_choose;
mod remote_products;
#[cfg(test)]
#[path = "../../tests/temp_dir/mod.rs"]
mod temp_dir;
mod tree_projection;
pub use remote_choose::NativeChoosePreview;
mod transfer_control;
pub use transfer_control::{NativeTransferCancelStatus, NativeTransferControl};
mod selection;
mod snapshot;
mod undo;
mod vfs_source;
mod workspace;
pub use vfs_source::{VerifiedVfsSnapshot, VerifiedVfsSnapshotBinding};
#[cfg(windows)]
mod vfs_capture;
#[cfg(windows)]
mod vfs_commands;
#[cfg(windows)]
mod vfs_host;
#[cfg(windows)]
mod vfs_worktree;
#[cfg(windows)]
pub use vfs_capture::{VfsCaptureCounts, VfsFileRecord};
#[cfg(windows)]
pub use vfs_commands::{execute_vfs_control, prepare_vfs_host, VfsControlRequest, VfsLaunchAction};
#[cfg(windows)]
pub use vfs_host::{VfsHost, VfsHostClient, VfsHostCommand, VfsHostResponse, VfsHostTicket};
#[cfg(windows)]
pub use vfs_worktree::{
    inspect_vfs_checkout, is_vfs_worktree, verify_registered_vfs_root, NoVfsWorktreeFaults,
    VfsCaptureBlockedReason, VfsCaptureReport, VfsExportReport, VfsWorktree, VfsWorktreeFaults,
    VfsWorktreeLocator, VfsWorktreeStatus,
};
mod worktrees;
pub use worktrees::{NoWorktreeCreationFaults, WorktreeCreationFaults};
mod room_location;
pub use room_location::{
    set_user_rooms_location, user_rooms_location, user_rooms_location_file, RoomsLocation,
    RoomsLocationSource,
};
mod rooms;
pub use rooms::{
    default_rooms_parent, is_folder_gone, is_virtual_room_root, room_layer_name, room_on,
    unregister_virtual_room, virtual_room_origin, RoomKind, RoomRecord, StagedRoomUpdate,
};
mod worktree_operations;
pub use remote::{
    NativeDevicePoll, NativeDeviceStart, NativeInlinePolicyRules, NativePolicyPreview,
    NativePolicyReplacement, NativePolicyRulesEntry, NativePolicyRulesSnapshot,
    NativeProjectionDirectoryPreview, NativeProjectionNamespaceMutation,
    NativeProjectionNamespacePreview, NativeRemote, NativeRemoteError, NativeRemoteSession,
    ReceiveReport, RemoteProvisionedSpace, ScopedProjectionPublicationOutcome, ScopedReviewCommand,
};

pub use commands::{execute_workspace, WorkspaceAction};
mod partial;
mod projection_offline_commands;
pub use diff::{NativeDiffLine, NativeFileChange, StatusReport};
pub use layrs_graph::scm::{ReferenceSelector, StepSelector};
pub use layrs_weave::graph_merge::ConflictReplacement;
pub use merge::{
    BlockResolutionChoice, NativeAcceptedMerge, NativeAcceptedResolution, NativeMergePreview,
    NativeResolutionPreview,
};
pub use partial::{checkout_kind, execute_projection, ProjectionAction};
pub use prepare::{
    prepare_initialize, CaptureBase, CapturePlan, MutationStamp, NativeClient, PreparedMutation,
};
pub use projection::warm_step_projections;
pub use projection_offline_commands::{execute_projection_offline, ProjectionOfflineAction};
pub use selection::ResolvedStep;
#[cfg(any(test, feature = "test-support"))]
pub use snapshot::SnapshotBuilder;
pub use snapshot::{PreparedSnapshot, SnapshotChunkSpool};
pub use workspace::{NativeWorkspace, WorkspaceState};

use std::fmt;

#[derive(Debug)]
pub enum NativeClientError {
    Filesystem(std::io::Error),
    Core(layrs_core::scm::ScmError),
    Store(layrs_store::scm::StoreError),
    Format(layrs_store_local::scm_v1::NativeStoreError),
    InvalidSnapshot(String),
    Missing(&'static str),
    NeedsIntegration,
    /// The Layer holds the Steps to merge already.
    NothingToMerge,
    StaleCapture,
    /// Each of the attempts at it was overtaken: it is not to be retried.
    Overtaken,
    NeedsRepair,
    InvalidState(&'static str),
    /// A rule that the command would break, in a sentence for people.
    Refused(String),
    Selector(layrs_graph::scm::SelectorError),
    /// A new project whose Store holds nothing yet, and why.
    CreationStopped(Box<Self>),
}

pub type Result<T> = std::result::Result<T, NativeClientError>;

impl NativeClientError {
    pub fn code(&self) -> &str {
        match self {
            Self::Filesystem(_) => "checkout_unavailable_or_unstable",
            Self::Core(_) => "invalid_canonical_input",
            Self::Store(error) => error.code(),
            Self::Format(_) => "native_store_unavailable",
            Self::InvalidSnapshot(_) => "invalid_snapshot",
            Self::Missing(_) => "missing_native_state",
            Self::NeedsIntegration => "operation_integration_required",
            Self::NothingToMerge => "nothing_to_merge",
            Self::StaleCapture | Self::Overtaken => "stale_capture_base",
            Self::NeedsRepair => "worktree_needs_repair",
            Self::InvalidState(_) | Self::Refused(_) => "invalid_worktree_state",
            Self::Selector(_) => "invalid_selector",
            Self::CreationStopped(cause) => cause.code(),
        }
    }
}

impl fmt::Display for NativeClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Filesystem(e) => e.fmt(f),
            Self::Core(e) => e.fmt(f),
            Self::Store(e) => e.fmt(f),
            Self::Format(e) => e.fmt(f),
            Self::InvalidSnapshot(reason) => write!(f, "invalid snapshot: {reason}"),
            Self::Missing(kind) => write!(f, "missing native {kind}"),
            Self::NeedsIntegration => write!(
                f,
                "the Layer has several heads: `layrs status` says how to join them"
            ),
            Self::NothingToMerge => write!(f, "nothing to merge: the Layer holds it already"),
            Self::InvalidState(reason) => write!(f, "invalid Worktree state: {reason}"),
            Self::Refused(rule) => f.write_str(rule),
            Self::StaleCapture => write!(
                f,
                "the folder or the project changed while it was read: run the command again"
            ),
            Self::Overtaken => write!(
                f,
                "the folder or the project kept changing while it was read: run the command again once what writes there has ended"
            ),
            Self::NeedsRepair => write!(
                f,
                "a write to this folder stopped part way: run `layrs recover`"
            ),
            Self::Selector(error) => error.fmt(f),
            Self::CreationStopped(cause) => {
                write!(
                    f,
                    "{cause}; {}",
                    layrs_store_local::scm_v1::INTERRUPTED_CREATION
                )
            }
        }
    }
}
impl std::error::Error for NativeClientError {}
impl From<std::io::Error> for NativeClientError {
    fn from(e: std::io::Error) -> Self {
        // One of ours, raised while a file was read, keeps its type.
        e.downcast().unwrap_or_else(Self::Filesystem)
    }
}
impl From<layrs_graph::scm::SelectorError> for NativeClientError {
    fn from(e: layrs_graph::scm::SelectorError) -> Self {
        Self::Selector(e)
    }
}
impl From<layrs_core::scm::ScmError> for NativeClientError {
    fn from(e: layrs_core::scm::ScmError) -> Self {
        Self::Core(e)
    }
}
impl From<layrs_store::scm::StoreError> for NativeClientError {
    fn from(e: layrs_store::scm::StoreError) -> Self {
        Self::Store(e)
    }
}
impl From<layrs_store_local::scm_v1::NativeStoreError> for NativeClientError {
    fn from(e: layrs_store_local::scm_v1::NativeStoreError) -> Self {
        Self::Format(e)
    }
}
