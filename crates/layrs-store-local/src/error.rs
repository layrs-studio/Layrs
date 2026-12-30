//! Error boundary shared by metadata, locking, recovery, and fsck.

use std::fmt;
use std::io;
use std::path::PathBuf;

pub type StoreResult<T> = Result<T, StoreError>;

#[derive(Debug)]
pub enum StoreError {
    Io(io::Error),
    LockBusy(PathBuf),
    ReentrantLock(PathBuf),
    InvalidState(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::LockBusy(path) => write!(formatter, "store lock is busy: {}", path.display()),
            Self::ReentrantLock(path) => write!(
                formatter,
                "incompatible process-local lock: {}",
                path.display()
            ),
            Self::InvalidState(message) => write!(formatter, "invalid state: {message}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}
