//! What can go wrong in the CAS, and where a test can make it.
use super::*;
use std::error::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasError {
    Io {
        operation: &'static str,
        path: PathBuf,
        message: String,
    },
    InvalidObjectId {
        kind: StoreObjectKind,
        id: String,
    },
    NotFound {
        kind: StoreObjectKind,
        id: String,
    },
    KindMismatch {
        expected: StoreObjectKind,
        actual: String,
    },
    IdMismatch {
        expected: StoreObjectId,
        actual: String,
    },
    Corruption {
        kind: StoreObjectKind,
        id: String,
        reason: String,
    },
    ExistingObjectMismatch {
        kind: StoreObjectKind,
        id: String,
    },
    InvalidStagingPath(PathBuf),
    InjectedFault {
        point: CasFaultPoint,
        message: String,
    },
    /// A registered pack is damaged: its bytes or metadata do not match what
    /// SQLite registered. Corruption, never absence.
    PackCorruption {
        path: PathBuf,
        reason: String,
    },
}

impl CasError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Io { .. } => "cas_io_error",
            Self::InvalidObjectId { .. } => "cas_invalid_object_id",
            Self::NotFound { .. } => "cas_object_not_found",
            Self::KindMismatch { .. } => "cas_kind_mismatch",
            Self::IdMismatch { .. } => "cas_id_mismatch",
            Self::Corruption { .. } => "cas_corruption",
            Self::ExistingObjectMismatch { .. } => "cas_existing_object_mismatch",
            Self::InvalidStagingPath(_) => "cas_invalid_staging_path",
            Self::InjectedFault { .. } => "cas_injected_fault",
            Self::PackCorruption { .. } => "cas_pack_corruption",
        }
    }
}

impl fmt::Display for CasError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                operation,
                path,
                message,
            } => write!(formatter, "{operation} {}: {message}", path.display()),
            Self::InvalidObjectId { kind, id } => {
                write!(formatter, "invalid {kind} object id {id}")
            }
            Self::NotFound { kind, id } => write!(formatter, "{kind} object {id} was not found"),
            Self::KindMismatch { expected, actual } => {
                write!(formatter, "expected {expected} envelope, found {actual}")
            }
            Self::IdMismatch { expected, actual } => {
                write!(formatter, "expected object id {expected}, found {actual}")
            }
            Self::Corruption { kind, id, reason } => {
                write!(formatter, "corrupt {kind} object {id}: {reason}")
            }
            Self::ExistingObjectMismatch { kind, id } => write!(
                formatter,
                "existing {kind} object {id} differs byte-for-byte from the candidate"
            ),
            Self::InvalidStagingPath(path) => {
                write!(
                    formatter,
                    "staging path escapes its directory: {}",
                    path.display()
                )
            }
            Self::InjectedFault { point, message } => {
                write!(formatter, "injected fault at {point:?}: {message}")
            }
            Self::PackCorruption { path, reason } => {
                write!(formatter, "corrupt CAS pack {}: {reason}", path.display())
            }
        }
    }
}

impl Error for CasError {}

pub type CasResult<T> = std::result::Result<T, CasError>;

pub(super) fn corruption(expected: &StoreObjectId, reason: impl Into<String>) -> CasError {
    CasError::Corruption {
        kind: expected.kind(),
        id: expected.to_string(),
        reason: reason.into(),
    }
}

pub(super) fn io_error(operation: &'static str, path: &Path, error: io::Error) -> CasError {
    CasError::Io {
        operation,
        path: path.to_path_buf(),
        message: error.to_string(),
    }
}

pub(super) fn catalog_connection_error(
    layout: &NativeStoreLayout,
    error: impl fmt::Display,
) -> CasError {
    io_error(
        "open SQLite for the CAS catalog",
        layout.sqlite_path(),
        io::Error::other(error.to_string()),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CasFaultPoint {
    BeforeStagingSync,
    AfterStagingSync,
    AfterStagingValidation,
    BeforePublication,
    AfterPublication,
    AfterObjectDirectorySync,
    BeforeStagingCleanup,
    AfterStagingCleanup,
    AfterStagingDirectorySync,
    /// A sealed and verified staging pack is about to be renamed into
    /// `objects/packs`.
    BeforePackPublication,
    /// The pack is published and identified; its directory is not yet
    /// durable.
    AfterPackPublication,
}

/// Injectable durable-boundary hook. Production callers normally use the
/// default no-op implementation; tests may return a descriptive failure.
pub trait CasFaultInjector: Send + Sync {
    fn check(&self, point: CasFaultPoint) -> std::result::Result<(), String>;
}

#[derive(Debug, Default)]
pub(super) struct NoFaults;

impl CasFaultInjector for NoFaults {
    fn check(&self, _point: CasFaultPoint) -> std::result::Result<(), String> {
        Ok(())
    }
}
