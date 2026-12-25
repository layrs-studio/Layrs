use crate::scm_v1::format::WAY_OUT;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, ScmSchemaError>;

#[derive(Debug)]
pub enum ScmSchemaError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    AlreadyExists(PathBuf),
    NotFound(PathBuf),
    UncheckpointedWal(PathBuf),
    InvalidStagedDatabase {
        path: PathBuf,
        reason: String,
    },
    ForeignDatabase {
        path: PathBuf,
        tables: Vec<String>,
    },
    MagicMismatch {
        expected: String,
        actual: String,
    },
    UnsupportedSchema {
        found: u32,
        supported: u32,
    },
    ChecksumMismatch {
        expected: String,
        actual: String,
    },
    SchemaStructureMismatch {
        missing_tables: Vec<String>,
        unexpected_tables: Vec<String>,
    },
    SchemaFingerprintMismatch {
        expected: String,
        actual: String,
    },
    EmbeddedChecksumMismatch {
        published: String,
        actual: String,
    },
    InvalidMetadata(String),
    PragmaMismatch {
        name: &'static str,
        expected: String,
        actual: String,
    },
}

impl fmt::Display for ScmSchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::Sqlite(error) => write!(formatter, "SQLite error: {error}"),
            Self::AlreadyExists(path) => {
                write!(
                    formatter,
                    "native SCM database already exists: {}",
                    path.display()
                )
            }
            Self::NotFound(path) => {
                write!(
                    formatter,
                    "native SCM database does not exist: {}",
                    path.display()
                )
            }
            Self::UncheckpointedWal(path) => write!(
                formatter,
                "the WAL of a native SCM database is not checkpointed: {}",
                path.display()
            ),
            Self::InvalidStagedDatabase { path, reason } => write!(
                formatter,
                "invalid staged native SCM database {}: {reason}",
                path.display()
            ),
            Self::ForeignDatabase { path, tables } => write!(
                formatter,
                "database {} is not a native SCM Store (tables: {})",
                path.display(),
                tables.join(", ")
            ),
            Self::MagicMismatch { expected, actual } => {
                write!(
                    formatter,
                    "schema magic mismatch: expected {expected}, got {actual}"
                )
            }
            Self::UnsupportedSchema { found, supported } => write!(
                formatter,
                "the database of this Store has schema {found}, and this Layrs reads only schema \
                 {supported}. {WAY_OUT}"
            ),
            Self::ChecksumMismatch { expected, actual } => write!(
                formatter,
                "the database of this Store was made by another Layrs (schema checksum: expected \
                 {expected}, got {actual}). {WAY_OUT}"
            ),
            Self::SchemaStructureMismatch {
                missing_tables,
                unexpected_tables,
            } => write!(
                formatter,
                "native SCM table set mismatch: missing [{}], unexpected [{}]",
                missing_tables.join(", "),
                unexpected_tables.join(", ")
            ),
            Self::SchemaFingerprintMismatch { expected, actual } => write!(
                formatter,
                "the database of this Store was made by another Layrs, or altered (sqlite_schema \
                 fingerprint: expected {expected}, got {actual}). {WAY_OUT}"
            ),
            Self::EmbeddedChecksumMismatch { published, actual } => write!(
                formatter,
                "embedded SCM baseline changed without publishing its checksum: expected {published}, got {actual}"
            ),
            Self::InvalidMetadata(message) => write!(formatter, "invalid SCM metadata: {message}"),
            Self::PragmaMismatch {
                name,
                expected,
                actual,
            } => write!(
                formatter,
                "SQLite PRAGMA {name} mismatch: expected {expected}, got {actual}"
            ),
        }
    }
}

impl Error for ScmSchemaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ScmSchemaError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for ScmSchemaError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}
