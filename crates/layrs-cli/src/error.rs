use layrs_client_core::native_scm::NativeClientError;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    Success = 0,
    Runtime = 1,
    Usage = 2,
    /// A merge, a replay or a revert that has conflicts, recorded or not.
    Conflict = 3,
}

impl ExitCode {
    pub fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub message: String,
    pub exit_code: ExitCode,
}

impl CliError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            exit_code: ExitCode::Usage,
            message: message.into(),
        }
    }
    pub fn runtime(message: impl Into<String>) -> Self {
        Self {
            message: with_hint(message.into()),
            exit_code: ExitCode::Runtime,
        }
    }
}

/// A failure of the engine or the system, in its own words.
pub(crate) fn error(e: impl std::fmt::Display) -> CliError {
    CliError::runtime(e.to_string())
}

/// A failure to find the project of a folder.
pub(crate) fn not_found(e: NativeClientError) -> CliError {
    match e {
        NativeClientError::Missing("checkout .layrs directory") => {
            CliError::runtime("No Layrs project found here. Run `layrs init NAME` to create one.")
        }
        e => error(e),
    }
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for CliError {}

impl From<io::Error> for CliError {
    fn from(error: io::Error) -> Self {
        CliError::runtime(format!("Layrs CLI I/O failed: {error}"))
    }
}

/// A registered pack of the Store cannot be read: what the folder still has can
/// be stored again.
fn with_hint(message: String) -> String {
    let unreadable_pack = message.contains("corrupt CAS pack")
        && (message.contains("registered pack is missing")
            || message.contains("unreadable")
            || message.contains("checksum"));
    if unreadable_pack && !message.contains("layrs step --full") {
        format!(
            "{message}\nA pack of this Store cannot be read: `layrs step --full` stores again what this folder still holds."
        )
    } else {
        message
    }
}
