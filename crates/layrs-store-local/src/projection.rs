//! Partial-checkout metadata. No incomplete object is admitted into the catalog
//! of a complete Store. Selective hydration and local patches never authorize
//! network access or synthesize incomplete SCM Operations.
mod capture;
pub use capture::{
    CAPTURE_CHUNK_BYTES, CaptureFaults, CapturePoint, CapturedChange, CapturedFile, CapturedPatch,
    CapturedTarget, MAX_CAPTURE_BYTES, MAX_CAPTURE_FILE_BYTES, MAX_PATCH_BYTES, NoCaptureFaults,
    VerifiedCapturedFile,
};
mod database;
mod directory_move;
pub use directory_move::DirectoryMovePreview;
mod conversion;
mod exchange;
mod file;
mod format;
mod install;
mod journal;
mod offline;
mod refresh;
mod retention;
mod selection;
mod shared;
pub use conversion::{ConversionFaults, ConversionPoint, ConversionReceipt, NoConversionFaults};
pub use offline::{
    NoPreparationFaults, OfflinePreparation, PreparationFaults, PreparationPoint, VersionDifference,
};
pub use refresh::{NoRefreshFaults, RefreshFaults, RefreshPoint};
pub use shared::{PartialStoreFamily, PartialStoreIdentity, SharedQuota, SharedUsage};
mod namespace;
pub use namespace::{
    NamespaceFaults, NamespaceMutation, NamespacePoint, NamespacePreview, NoNamespaceFaults,
};
mod maintenance;
pub use maintenance::{ProjectionCheck, ProjectionHistoryPage};
mod publication;
mod rebase;
mod rebase_preview;
mod restore;
pub use install::{InstallFaults, InstallPoint, NoInstallFaults};
pub use publication::{
    CompletedPublication, NoPublicationFaults, PendingPublication, PublicationFaults,
    PublicationPoint,
};
pub use rebase::{NoRebaseFaults, RebaseFaults, RebasePoint, RebasePreview};
pub use restore::{
    NoRestoreFaults, RestoreDestination, RestoreFaults, RestorePoint, RestorePreview,
    RestoreReceipt, RestoreSource,
};
#[cfg(test)]
mod tests;

use crate::lock::SessionMode;
pub use format::{
    CreationFaults, CreationPoint, NoCreationFaults, ProjectionInspection, ProjectionRecovery,
    ProjectionRecoveryReason, RecoveryBinding,
};
use layrs_core::{
    projection::ProjectionSnapshot,
    scm::{SpaceId, StoreId, WorktreeId},
};
use serde::{Deserialize, Serialize};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

pub type Result<T> = std::result::Result<T, ProjectionStoreError>;
#[derive(Debug)]
pub enum ProjectionStoreError {
    Io(io::Error),
    Database(rusqlite::Error),
    Invalid(String),
    Stale { expected: u64, actual: u64 },
}
impl fmt::Display for ProjectionStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Database(e) => e.fmt(f),
            Self::Invalid(e) => f.write_str(e),
            Self::Stale { expected, actual } => write!(
                f,
                "projection generation changed: expected {expected}, actual {actual}"
            ),
        }
    }
}
impl std::error::Error for ProjectionStoreError {}
impl From<io::Error> for ProjectionStoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for ProjectionStoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Database(e)
    }
}
impl From<layrs_core::projection::ProjectionError> for ProjectionStoreError {
    fn from(e: layrs_core::projection::ProjectionError) -> Self {
        Self::Invalid(e.to_string())
    }
}
fn invalid(e: impl ToString) -> ProjectionStoreError {
    ProjectionStoreError::Invalid(e.to_string())
}

/// Names something this process makes: digits and `-`, never twice the same.
fn unique_id() -> Result<String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Ok(format!(
        "{}-{}-{}",
        now.map_err(invalid)?.as_nanos(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectionIdentity {
    pub store_id: StoreId,
    pub worktree_id: WorktreeId,
    pub space_id: SpaceId,
    pub origin: String,
    pub principal_id: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionedProjection {
    pub generation: u64,
    pub digest: String,
    pub snapshot: ProjectionSnapshot,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ProjectionStore {
    root: PathBuf,
    marker: format::Marker,
}
impl ProjectionStore {
    pub fn install_projection(
        &self,
        expected_generation: u64,
        target: &ProjectionSnapshot,
        write_file: &mut dyn FnMut(&str, &mut dyn io::Write) -> io::Result<()>,
    ) -> Result<VersionedProjection> {
        self.install_projection_with_faults(
            expected_generation,
            target,
            write_file,
            &NoInstallFaults,
        )
    }
    pub fn install_projection_with_faults(
        &self,
        expected_generation: u64,
        target: &ProjectionSnapshot,
        write_file: &mut dyn FnMut(&str, &mut dyn io::Write) -> io::Result<()>,
        faults: &dyn InstallFaults,
    ) -> Result<VersionedProjection> {
        install::install(self, expected_generation, target, write_file, faults)
    }
    pub fn open(checkout_root: impl AsRef<Path>) -> Result<Self> {
        format::open(checkout_root.as_ref())
    }
    /// Read-only identity/schema inspection that permits pending operations.
    /// Does not replay journals, settle retention, or recover SQLite. The schema
    /// of another Layrs and an unready conversion are explicit errors.
    pub fn open_for_recovery(checkout_root: impl AsRef<Path>) -> Result<Self> {
        format::open_for_recovery(checkout_root.as_ref())
    }
    pub fn identity(&self) -> &ProjectionIdentity {
        &self.marker.identity
    }
    pub fn checkout_root(&self) -> &Path {
        &self.root
    }
    pub fn state(&self) -> Result<VersionedProjection> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, _| {
            database::require_idle(c)?;
            database::current(c)
        })
    }
    /// Moves on to `next`, whatever the checkout holds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn advance_generation(&self, next: &ProjectionSnapshot) -> Result<VersionedProjection> {
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, _| {
            let tx = c.transaction()?;
            let current = database::current(&tx)?;
            let after = database::advance(&tx, &current, next)?;
            tx.commit()?;
            Ok(after)
        })
    }
}
