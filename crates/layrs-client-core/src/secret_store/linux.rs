//! The desktop's Secret Service, or a private file in a session without one.
//!
//! A change made through the service removes the file, so a file that exists is
//! newer than what the service holds: it is read first, and an empty one tells
//! that the user signed out. A service that refuses (locked, prompt dismissed)
//! is an error, never a reason to write the token in clear.
#[path = "linux/private_file.rs"]
mod private_file;
#[path = "linux/secret_service.rs"]
mod secret_service;

use super::{SecretStoreError, SecretStoreStatus};
use private_file::PrivateFiles;
use secret_service::SecretService;

pub fn status(target_name: &str) -> SecretStoreStatus {
    location(target_name).unwrap_or_else(|error| SecretStoreStatus {
        available: false,
        provider: "unavailable",
        message: error.to_string(),
    })
}

fn location(target_name: &str) -> Result<SecretStoreStatus, SecretStoreError> {
    let files = PrivateFiles::of_user();
    let in_file = files
        .as_ref()
        .is_ok_and(|files| files.holds_token(target_name));
    if !in_file && SecretService::of_session()?.is_some() {
        return Ok(SecretStoreStatus {
            available: true,
            provider: "secret-service",
            message: "The desktop's keyring keeps the Layrs token.".to_string(),
        });
    }
    Ok(SecretStoreStatus {
        available: true,
        provider: "private-file",
        message: format!(
            "No keyring keeps the Layrs token: it is NOT ENCRYPTED, in the file {}, \
             which only your account can read.",
            files?.path(target_name).display()
        ),
    })
}

pub fn set_secret(target_name: &str, secret: &str) -> Result<(), SecretStoreError> {
    match SecretService::of_session()? {
        Some(service) => {
            service.store(target_name, secret)?;
            delete_file(target_name)
        }
        None => PrivateFiles::of_user()?.write(target_name, secret),
    }
}

pub fn get_secret(target_name: &str) -> Result<Option<String>, SecretStoreError> {
    if let Ok(files) = PrivateFiles::of_user() {
        if let Some(secret) = files.read(target_name)? {
            return Ok(Some(secret).filter(|secret| !secret.is_empty()));
        }
    }
    match SecretService::of_session()? {
        Some(service) => service.lookup(target_name),
        None => Ok(None),
    }
}

pub fn delete_secret(target_name: &str) -> Result<(), SecretStoreError> {
    match SecretService::of_session()? {
        Some(service) => {
            service.clear(target_name)?;
            delete_file(target_name)
        }
        None => PrivateFiles::of_user()?.write(target_name, ""),
    }
}

fn delete_file(target_name: &str) -> Result<(), SecretStoreError> {
    match PrivateFiles::of_user() {
        Ok(files) => files.delete(target_name),
        // Without a configuration folder there never was a file.
        Err(_) => Ok(()),
    }
}
