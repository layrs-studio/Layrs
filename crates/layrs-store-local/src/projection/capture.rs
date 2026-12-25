//! Durable, base-relative local patches; never incomplete SCM admission.
pub(super) mod scan;
pub(super) mod storage;
use super::*;
use layrs_core::{
    projection::{EntryState, ProjectionEntry},
    scm::{FileId, FileManifest, RepoPath, TreeEntryTarget, canonical_json},
};
use std::collections::BTreeMap;

pub const MAX_PATCH_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CAPTURE_FILE_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_CAPTURE_BYTES: u64 = 4 * MAX_CAPTURE_FILE_BYTES;
pub const CAPTURE_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_CHANGES: usize = 1024;
const MAX_DOCUMENT: usize = 8 * 1024 * 1024;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedFile {
    pub file_id: FileId,
    pub executable: bool,
    pub bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedTarget {
    pub file_id: FileId,
    pub executable: bool,
}
/// What tells two versions of a file apart: its bytes and its mode.
pub(super) type Content<'a> = (&'a FileId, bool);
impl From<Content<'_>> for CapturedTarget {
    fn from((file_id, executable): Content) -> Self {
        Self {
            file_id: file_id.clone(),
            executable,
        }
    }
}
impl CapturedTarget {
    pub(super) fn content(&self) -> Content<'_> {
        (&self.file_id, self.executable)
    }
}
impl CapturedFile {
    pub(super) fn content(&self) -> Content<'_> {
        (&self.file_id, self.executable)
    }
}
/// The checkout answers for what is at this path.
fn is_tracked(entry: &ProjectionEntry) -> bool {
    !matches!(entry.state, EntryState::Reserved | EntryState::Unavailable)
        && !matches!(entry.target, Some(TreeEntryTarget::Tree { .. }))
}
/// A file, or its explicit absence.
pub(super) fn is_regular(entry: &ProjectionEntry) -> bool {
    matches!(
        (&entry.state, &entry.target),
        (EntryState::Materialized, Some(TreeEntryTarget::File { .. })) | (EntryState::Absent, None)
    )
}
/// The file of a snapshot at the path of `entry`, or None for its absence.
pub(super) fn expected(entry: &ProjectionEntry) -> Result<Option<Content<'_>>> {
    match &entry.target {
        Some(TreeEntryTarget::File { file_id }) => Ok(Some((file_id, entry.executable))),
        None if entry.state == EntryState::Absent => Ok(None),
        _ => Err(invalid(format!("{} is not a regular file", entry.path))),
    }
}
/// The checkout can be captured on `snapshot` once an operation leaves these
/// `files`. This is known before anything durable says that the operation runs.
pub(super) fn require_budget(
    snapshot: &ProjectionSnapshot,
    files: &BTreeMap<String, Option<CapturedFile>>,
) -> Result<()> {
    let (mut changes, mut bytes) = (0usize, 0u64);
    for entry in snapshot.entries.iter().filter(|e| is_tracked(e)) {
        let file = files
            .get(entry.path.as_str())
            .ok_or_else(|| invalid(format!("the checkout says nothing of {}", entry.path)))?;
        if file.as_ref().map(CapturedFile::content) != expected(entry)? {
            if !entry.writable {
                return Err(invalid(format!("{} is read-only", entry.path)));
            }
            changes += 1;
            bytes = bytes.saturating_add(file.as_ref().map_or(0, |f| f.bytes));
        }
    }
    if changes > MAX_CHANGES || bytes > MAX_CAPTURE_BYTES {
        return Err(invalid("the change would exceed the capture budget"));
    }
    Ok(())
}
/// Full-file verification witness without an open handle or database lock.
/// Private fields prevent substituting an unverified manifest.
pub struct VerifiedCapturedFile {
    sequence: u64,
    path: RepoPath,
    capture_digest: String,
    manifest: FileManifest,
}
impl VerifiedCapturedFile {
    pub fn manifest(&self) -> &FileManifest {
        &self.manifest
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedChange {
    pub path: RepoPath,
    /// None means explicit absence, never unknown content.
    pub expected: Option<CapturedTarget>,
    pub replacement: Option<CapturedFile>,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CapturedPatch {
    pub schema_version: String,
    pub sequence: u64,
    pub previous_patch_digest: Option<String>,
    pub projection_generation: u64,
    pub projection_digest: String,
    pub identity: ProjectionIdentity,
    /// Full diff against the exact remote projection, not the previous capture.
    pub changes: Vec<CapturedChange>,
    pub digest: String,
}
impl CapturedPatch {
    pub(in crate::projection) fn computed_digest(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.digest.clear();
        let bytes = canonical_json(&copy).map_err(invalid)?;
        if bytes.len() > MAX_DOCUMENT {
            return Err(invalid("capture document exceeds 8MiB"));
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"layrs-projection-capture-v1\0");
        hasher.update(&bytes);
        Ok(format!("blake3:{}", hasher.finalize()))
    }
}

impl ProjectionStore {
    /// Capture known writable leaves only. Unknown paths require a fresh explicit
    /// server observation; local absence never grants permission to create.
    /// This performs no network I/O and does not modify checkout files.
    /// An error can follow a durable commit (including retention settlement
    /// contention). Inspect the latest capture or retry the unchanged image;
    /// exact retry deduplicates instead of appending a second patch.
    pub fn capture_patch(&self, expected_generation: u64) -> Result<CapturedPatch> {
        self.capture_patch_with_faults(expected_generation, &NoCaptureFaults)
    }
    pub fn capture_patch_with_faults(
        &self,
        expected_generation: u64,
        faults: &dyn CaptureFaults,
    ) -> Result<CapturedPatch> {
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, held| {
            database::require_mutable(c)?;
            let state = database::current(c)?;
            if state.generation != expected_generation {
                return Err(ProjectionStoreError::Stale {
                    expected: expected_generation,
                    actual: state.generation,
                });
            }
            let first = scan::scan(c, held, &state.snapshot)?;
            faults.check(CapturePoint::FirstScan)?;
            let captured = scan::scan(c, held, &state.snapshot)?;
            if first.files != captured.files {
                return Err(invalid("checkout changed during partial capture; retry"));
            }
            held.validate(c)?;
            let result = storage::persist(c, held, &state, captured, faults)?;
            Ok(result)
        })
    }
    pub fn captured_patch(&self, sequence: u64) -> Result<CapturedPatch> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let patch = storage::load(c, held, sequence)?;
            Ok(patch)
        })
    }
    pub fn latest_captured_patch(&self) -> Result<Option<CapturedPatch>> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let sequence: Option<u64> =
                c.query_row("SELECT MAX(sequence) FROM projection_captures", [], |r| {
                    r.get(0)
                })?;
            let result = sequence.map(|n| storage::load(c, held, n)).transpose()?;
            Ok(result)
        })
    }
    /// Reopen immutable captured bytes, not current live checkout contents.
    /// The callback runs under a local read lock; prepare bytes before network I/O.
    pub fn write_captured_file(
        &self,
        sequence: u64,
        path: &RepoPath,
        out: &mut dyn io::Write,
    ) -> Result<()> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let patch = storage::load(c, held, sequence)?;
            let file = patch
                .changes
                .iter()
                .find(|c| &c.path == path)
                .and_then(|c| c.replacement.as_ref())
                .ok_or_else(|| invalid("capture has no replacement file at this path"))?;
            storage::stream_file(c, held, file, out)?;
            Ok(())
        })
    }
    pub fn captured_file_manifest(&self, sequence: u64, path: &RepoPath) -> Result<FileManifest> {
        Ok(self.verify_captured_file(sequence, path)?.manifest)
    }
    pub fn verify_captured_file(
        &self,
        sequence: u64,
        path: &RepoPath,
    ) -> Result<VerifiedCapturedFile> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let patch = storage::load_metadata(c, held, sequence)?;
            let file = replacement(&patch, path)?;
            let manifest = storage::file_manifest(c, held, file)?;
            Ok(VerifiedCapturedFile {
                sequence,
                path: path.clone(),
                capture_digest: patch.digest,
                manifest,
            })
        })
    }
    pub fn read_verified_captured_chunk(
        &self,
        verified: &VerifiedCapturedFile,
        ordinal: usize,
        out: &mut dyn io::Write,
    ) -> Result<()> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let patch = storage::load_metadata(c, held, verified.sequence)?;
            let file = replacement(&patch, &verified.path)?;
            if patch.digest != verified.capture_digest
                || &file.file_id != verified.manifest.file_id()
                || file.bytes != verified.manifest.byte_length()
            {
                return Err(invalid("verified capture binding changed"));
            }
            let chunk = verified
                .manifest
                .chunks()
                .get(ordinal)
                .ok_or_else(|| invalid("capture chunk ordinal out of range"))?;
            storage::read_chunk(c, held, file, ordinal, chunk, out)?;
            Ok(())
        })
    }
}
fn replacement<'a>(patch: &'a CapturedPatch, path: &RepoPath) -> Result<&'a CapturedFile> {
    patch
        .changes
        .iter()
        .find(|c| &c.path == path)
        .and_then(|c| c.replacement.as_ref())
        .ok_or_else(|| invalid("capture has no replacement file at this path"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePoint {
    FirstScan,
    BeforeCommit,
    AfterCommit,
}
pub trait CaptureFaults {
    fn check(&self, point: CapturePoint) -> io::Result<()>;
}
pub struct NoCaptureFaults;
impl CaptureFaults for NoCaptureFaults {
    fn check(&self, _: CapturePoint) -> io::Result<()> {
        Ok(())
    }
}
