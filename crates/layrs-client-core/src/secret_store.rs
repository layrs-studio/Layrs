//! Where the access tokens of this computer's user are kept: the credential
//! store of the system, or on Linux a private file when the session has none.
use std::{error::Error, fmt};

#[cfg_attr(target_os = "windows", path = "secret_store/windows.rs")]
#[cfg_attr(target_os = "linux", path = "secret_store/linux.rs")]
#[cfg_attr(
    not(any(target_os = "windows", target_os = "linux")),
    path = "secret_store/unsupported.rs"
)]
mod platform;

const SERVICE_NAME: &str = "dev.layrs.studio.desktop";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SecretStoreStatus {
    pub available: bool,
    pub provider: &'static str,
    pub message: String,
}

#[derive(Debug)]
pub enum SecretStoreError {
    Unavailable(String),
    OperationFailed(String),
    InvalidSecret(String),
}

impl fmt::Display for SecretStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(message) => write!(f, "OS credential store unavailable: {message}"),
            Self::OperationFailed(message) => write!(f, "{message}"),
            Self::InvalidSecret(message) => write!(f, "{message}"),
        }
    }
}

impl Error for SecretStoreError {}

pub trait SecretStore {
    /// Where the token of this device is, or would go.
    fn status(&self, device_id: &str) -> SecretStoreStatus;
    fn set_token(&self, device_id: &str, token: &str) -> Result<(), SecretStoreError>;
    fn get_token(&self, device_id: &str) -> Result<Option<String>, SecretStoreError>;
    fn delete_token(&self, device_id: &str) -> Result<(), SecretStoreError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OsSecretStore;

impl OsSecretStore {
    pub fn new() -> Self {
        Self
    }
}

impl SecretStore for OsSecretStore {
    fn status(&self, device_id: &str) -> SecretStoreStatus {
        platform::status(&target_name(device_id))
    }

    fn set_token(&self, device_id: &str, token: &str) -> Result<(), SecretStoreError> {
        if token.trim().is_empty() {
            return Err(SecretStoreError::InvalidSecret(
                "Layrs refused to store an empty desktop token.".to_string(),
            ));
        }

        platform::set_secret(&target_name(device_id), token)
    }

    fn get_token(&self, device_id: &str) -> Result<Option<String>, SecretStoreError> {
        platform::get_secret(&target_name(device_id))
    }

    fn delete_token(&self, device_id: &str) -> Result<(), SecretStoreError> {
        platform::delete_secret(&target_name(device_id))
    }
}

fn target_name(device_id: &str) -> String {
    format!("{SERVICE_NAME}:device:{device_id}")
}
