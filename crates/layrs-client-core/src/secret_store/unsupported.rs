use super::{SecretStoreError, SecretStoreStatus};

pub fn status(_: &str) -> SecretStoreStatus {
    SecretStoreStatus {
        available: false,
        provider: "unavailable",
        message: unsupported().to_string(),
    }
}

pub fn set_secret(_: &str, _: &str) -> Result<(), SecretStoreError> {
    Err(unsupported())
}

pub fn get_secret(_: &str) -> Result<Option<String>, SecretStoreError> {
    Err(unsupported())
}

pub fn delete_secret(_: &str) -> Result<(), SecretStoreError> {
    Err(unsupported())
}

fn unsupported() -> SecretStoreError {
    SecretStoreError::Unavailable("Layrs has none for this system.".to_string())
}
