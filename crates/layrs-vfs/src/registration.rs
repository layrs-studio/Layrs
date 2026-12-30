use crate::{Error, Result};
use layrs_core::scm::FileId;
use std::path::{Path, PathBuf};

/// Persist this ticket outside the sync root before forgetting a session.
/// Reconnect compares it with CFAPI registration AND native directory identity.
/// It is an ownership guard, not an authorization/security boundary.
#[derive(Debug, Clone)]
pub struct Registration {
    pub(crate) root: PathBuf,
    pub(crate) root_id: [u8; 16],
    pub(crate) catalog_id: FileId,
    pub(crate) volume: u32,
    pub(crate) file_index: u64,
}
impl Registration {
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn root_id(&self) -> [u8; 16] {
        self.root_id
    }
    pub fn catalog_id(&self) -> &FileId {
        &self.catalog_id
    }
    pub fn filesystem_identity(&self) -> String {
        format!("fs:v1:{:016x}:{:016x}", self.volume, self.file_index)
    }
    /// Checks the owned native registration without opening a connection.
    #[cfg(windows)]
    pub fn verify(&self, catalog: &crate::Catalog) -> Result<()> {
        crate::windows::verify_registration(self, catalog)
    }
    /// Point-in-time verification of this ticket against the native root and
    /// ready registration. Does not validate a serving source or control file,
    /// retain guards, connect a provider, or read placeholder content.
    #[cfg(windows)]
    pub fn verify_root_identity(&self) -> Result<()> {
        crate::windows::verify_root_identity(self)
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = b"LYRTICK1".to_vec();
        bytes.extend_from_slice(&self.root_id);
        bytes.extend_from_slice(self.catalog_id.as_str().as_bytes());
        bytes.extend_from_slice(&self.volume.to_le_bytes());
        bytes.extend_from_slice(&self.file_index.to_le_bytes());
        bytes.extend_from_slice(self.root.to_str().expect("validated root").as_bytes());
        bytes
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 110 || bytes.len() > 32_768 || &bytes[..8] != b"LYRTICK1" {
            return Err(Error::IdentityMismatch);
        }
        let catalog_id =
            std::str::from_utf8(&bytes[24..95]).map_err(|_| Error::IdentityMismatch)?;
        let root = std::str::from_utf8(&bytes[107..]).map_err(|_| Error::IdentityMismatch)?;
        Ok(Self {
            root: PathBuf::from(root),
            root_id: bytes[8..24].try_into().unwrap(),
            catalog_id: FileId::parse(catalog_id).map_err(|_| Error::IdentityMismatch)?,
            volume: u32::from_le_bytes(bytes[95..99].try_into().unwrap()),
            file_index: u64::from_le_bytes(bytes[99..107].try_into().unwrap()),
        })
    }
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn root_blob(&self, ready: bool) -> Vec<u8> {
        let mut bytes = b"LYRROOT1".to_vec();
        bytes.push(u8::from(ready));
        bytes.extend_from_slice(&self.root_id);
        bytes.extend_from_slice(self.catalog_id.as_str().as_bytes());
        bytes.extend_from_slice(&self.volume.to_le_bytes());
        bytes.extend_from_slice(&self.file_index.to_le_bytes());
        bytes
    }
}

#[cfg(test)]
#[path = "registration_tests.rs"]
mod tests;
