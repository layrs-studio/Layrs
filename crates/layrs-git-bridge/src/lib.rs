//! Explicit Git interoperability boundary. Native capture/admission never call
//! this crate. Plumbing commands read/write object bytes without checkout,
//! filters, credential helpers, hooks or network access.
use base64::{Engine, engine::general_purpose::STANDARD};
use layrs_client_core::native_scm::SnapshotChunkSpool;
use layrs_core::scm::*;
use layrs_store::scm::CanonicalObject;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

mod expected_state;
mod export;
mod import;
mod install;
mod objects;
mod pack;
mod process;
mod scan_checkpoint;
pub use expected_state::ExpectedBridgeState;
pub use export::{
    ExportMode, ExportReport, export_workspace, export_workspace_reviewed,
    review_export_destination,
};
pub use import::{scan_git_selected, scan_git_selected_with_progress};
pub use install::ImportOutcome;
pub use layrs_store_local::anchored_export::ExportDestination;
pub use scan_checkpoint::{
    GitScanCheckpoint, prepare_git_scan_checkpoint, resume_git_scan_checkpoint,
};

#[derive(Debug)]
pub enum BridgeError {
    Io(std::io::Error),
    Invalid(String),
    Unsupported(String),
    Limit(&'static str),
    Git(String),
    Cancelled,
}
impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Invalid(reason) | Self::Unsupported(reason) | Self::Git(reason) => {
                f.write_str(reason)
            }
            Self::Limit(what) => write!(
                f,
                "{what}: over a limit of the Git bridge; select fewer references (--ref) or allow more time (--timeout-seconds)"
            ),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}
impl std::error::Error for BridgeError {}
impl From<std::io::Error> for BridgeError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
pub type Result<T> = std::result::Result<T, BridgeError>;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BridgePhase {
    ScanReferences,
    ImportCommits,
    ImportComplete,
    ExportPlan,
    ExportCommits,
    ExportReferences,
    ExportComplete,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeProgress {
    pub phase: BridgePhase,
    pub completed: usize,
    pub total: Option<usize>,
    pub objects: usize,
    pub bytes: usize,
    pub elapsed_ms: u64,
    pub git_processes: usize,
}
pub type ProgressCallback<'a> = dyn FnMut(&BridgeProgress) -> bool + 'a;
/// How a long command tells its caller how far it is; the answer may stop it.
struct Progress<'a, 'b> {
    callback: &'a mut ProgressCallback<'b>,
    started: std::time::Instant,
    /// The Git processes started so far.
    git_processes: usize,
}
impl<'a, 'b> Progress<'a, 'b> {
    fn start(callback: &'a mut ProgressCallback<'b>) -> Self {
        Self {
            callback,
            started: std::time::Instant::now(),
            git_processes: 0,
        }
    }
    fn tell(
        &mut self,
        phase: BridgePhase,
        completed: usize,
        total: Option<usize>,
        objects: usize,
        bytes: usize,
    ) -> Result<()> {
        let proceed = (self.callback)(&BridgeProgress {
            phase,
            completed,
            total,
            objects,
            bytes,
            elapsed_ms: self.started.elapsed().as_millis().min(u64::MAX as u128) as u64,
            git_processes: self.git_processes,
        });
        proceed.then_some(()).ok_or(BridgeError::Cancelled)
    }
}
fn invalid(e: impl std::fmt::Display) -> BridgeError {
    BridgeError::Invalid(e.to_string())
}

/// The largest Git object, read or written: an import keeps a blob as one chunk.
const MAX_OBJECT_BYTES: usize = MAX_FIXED_CHUNK_BYTES as usize;

#[derive(Debug, Clone, Copy)]
pub struct GitBridgeLimits {
    pub max_commits: usize,
    pub max_objects: usize,
    pub max_paths: usize,
    pub max_depth: usize,
    /// Commits, tags and Trees of an import, which stay in memory until its
    /// batch is written.
    pub max_history_bytes: usize,
    /// File contents of an import, which pass through a private file.
    pub max_content_bytes: usize,
    /// Any single list or report, and everything an export writes.
    pub max_total_bytes: usize,
    pub max_duration_ms: u64,
}
impl Default for GitBridgeLimits {
    fn default() -> Self {
        Self {
            max_commits: 10_000,
            max_objects: 100_000,
            max_paths: layrs_core::scm::MAX_CHECKOUT_ENTRIES,
            max_depth: 64,
            max_history_bytes: 256 * 1024 * 1024,
            max_content_bytes: 4 * 1024 * 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            max_duration_ms: 60_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitCommitMapping {
    pub git_id: String,
    pub step_id: StepId,
    pub parent_git_ids: Vec<String>,
    /// Exact Git commit bytes retained as provenance, not Step identity.
    pub raw_commit_base64: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GitRefMapping {
    pub git_ref: String,
    pub git_id: String,
    pub step_id: StepId,
    pub annotated_tag_base64: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportReport {
    pub import_id: String,
    pub object_format: String,
    pub commits: Vec<GitCommitMapping>,
    pub references: Vec<GitRefMapping>,
    pub warnings: Vec<String>,
    pub source_bytes: usize,
}
pub struct ImportPlan {
    pub(crate) report: ImportReport,
    /// What the import writes, but the file contents: their ids are in here.
    pub(crate) objects: Vec<CanonicalObject>,
    pub(crate) contents: SnapshotChunkSpool,
}
#[derive(Debug, Clone)]
pub enum ImportSelection {
    AllLocalReferences,
    /// Exact full refs/heads/... or refs/tags/... names, with all ancestors.
    References(Vec<String>),
}
impl ImportPlan {
    pub fn report(&self) -> &ImportReport {
        &self.report
    }
}

fn hex_id(text: &str) -> Result<&str> {
    if ![40, 64].contains(&text.len())
        || !text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid("expected full lowercase Git object ID"));
    }
    Ok(text)
}
/// Whether an import or an export may name this reference.
fn is_branch_or_tag(name: &str) -> bool {
    name.starts_with("refs/heads/") || name.starts_with("refs/tags/")
}
/// The raw commit or tag that a report keeps.
fn decode_provenance(encoded: &str) -> Result<Vec<u8>> {
    if encoded.len() > MAX_OBJECT_BYTES.div_ceil(3) * 4 {
        return Err(BridgeError::Limit("Git provenance bytes"));
    }
    STANDARD.decode(encoded).map_err(invalid)
}
fn utf8(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(invalid)
}
fn signature_start(bytes: &[u8]) -> Option<usize> {
    [
        b"-----BEGIN PGP SIGNATURE-----".as_slice(),
        b"-----BEGIN SSH SIGNATURE-----",
        b"-----BEGIN SIGNED MESSAGE-----",
    ]
    .iter()
    .filter_map(|marker| {
        bytes
            .windows(marker.len())
            .position(|window| window == *marker)
    })
    .min()
}
fn component(name: &[u8]) -> Result<RepoPathComponent> {
    let text = utf8(name)?;
    if [".git", ".layrs"]
        .iter()
        .any(|reserved| text.eq_ignore_ascii_case(reserved))
    {
        return Err(BridgeError::Unsupported(
            "reserved metadata path in Git tree".into(),
        ));
    }
    RepoPathComponent::parse(text).map_err(invalid)
}
fn metadata_value<'a>(metadata: &'a Metadata, key: &str) -> Option<&'a str> {
    metadata
        .entries()
        .iter()
        .find(|entry| entry.key() == key)
        .map(MetadataEntry::value)
}

#[cfg(test)]
mod tests;
