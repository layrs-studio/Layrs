//! Immutable, pinned cache of Git acquisition, independent of the native Store. Replay
//! revalidates raw Git objects and runs the regular native converter; no saved
//! native object or claimed import report is trusted as an installation plan.
use super::*;
use crate::Result;
use import::{FrozenMetadata, GitBytes};
use objects::{KINDS, ObjectReader, ObjectSource, git_id, verify_git_id};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::PathBuf,
};

#[path = "scan_checkpoint_validation.rs"]
mod validation;

const MAGIC: &[u8] = b"LAYRS-GIT-SCAN\0\x01";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GitScanCheckpoint {
    pub path: PathBuf,
    /// Pin returned to the caller, required separately when reopening the file.
    pub digest: String,
    pub commits: usize,
    pub objects: usize,
    pub references: Vec<String>,
}

/// Acquires one complete immutable source snapshot. The new destination must
/// be outside the source repository. Once this returns, source Git is no longer
/// needed for conversion or retries; a later source change is a new snapshot.
pub fn prepare_git_scan_checkpoint(
    source: impl AsRef<Path>,
    destination: impl AsRef<Path>,
    selection: &ImportSelection,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
) -> Result<GitScanCheckpoint> {
    let mut progress = Progress::start(callback);
    let source = fs::canonicalize(source)?;
    let destination = std::path::absolute(destination)?;
    let parent = fs::canonicalize(
        destination
            .parent()
            .ok_or_else(|| invalid("checkpoint parent missing"))?,
    )?;
    let destination = parent.join(
        destination
            .file_name()
            .ok_or_else(|| invalid("checkpoint filename missing"))?,
    );
    let source_git = process::Git::for_import(&source, limits)?;
    let common = source_git.import_common_path()?;
    if within(&destination, &source) || within(&destination, common) {
        return Err(invalid("scan checkpoint must be outside the Git source"));
    }
    let publication =
        layrs_store_local::anchored_export::ScanCheckpointDestination::capture(&destination)?;
    let mut objects = ObjectReader::open(&source_git)?;
    let (metadata, references) =
        import::acquire(&source_git, &mut objects, selection, limits, &mut progress)?;
    validation::validate(&metadata, &mut objects, limits)?;
    let smaller = metadata.smaller();
    let ids = source_git.reachable(&references.tips, limits);
    let ids = ids.map_err(|error| error.or_select(smaller))?;
    let header = canonical_json(&metadata).map_err(invalid)?;
    if header.len() > limits.max_total_bytes {
        return Err(header_too_long(limits).or_select(smaller));
    }
    // Amortize the retained-parent verification across serialized fragments;
    // the underlying writer still guards every physical write and publication.
    let mut file = BufWriter::with_capacity(1024 * 1024, publication.begin()?);
    let mut hash = Sha256::new();
    let mut emit = |bytes: &[u8]| -> Result<()> {
        file.write_all(bytes)?;
        hash.update(bytes);
        Ok(())
    };
    emit(MAGIC)?;
    emit(&(header.len() as u64).to_be_bytes())?;
    emit(&header)?;
    emit(&(ids.len() as u64).to_be_bytes())?;
    let mut read = GitBytes::default();
    let asked: Vec<_> = ids.iter().map(String::as_str).collect();
    objects.read_each(&asked, |id, kind, bytes| {
        let added = read.add(kind, bytes.len(), limits);
        added.map_err(|error| error.or_select(smaller))?;
        let code = KINDS.iter().position(|known| *known == kind);
        let code = code.ok_or_else(|| invalid("checkpoint object kind"))? as u8 + 1;
        emit(&[code, id.len() as u8])?;
        emit(id.as_bytes())?;
        emit(&(bytes.len() as u64).to_be_bytes())?;
        emit(&bytes)
    })?;
    references.verify(&source_git, limits)?;
    let digest = hash.finalize();
    file.write_all(&digest)?;
    file.flush()?;
    file.into_inner()
        .map_err(|error| error.into_error())?
        .publish()?;
    Ok(GitScanCheckpoint {
        path: destination,
        digest: format!("sha256:{digest:x}"),
        commits: metadata.commits.len(),
        objects: ids.len(),
        references: metadata.references.into_iter().map(|r| r.0).collect(),
    })
}

/// Reconstructs the native plan from the pinned cache with zero Git processes
/// and no source-directory reads. Conversion restarts from its first commit;
/// this is a persisted acquisition checkpoint, not a serialized allocator.
pub fn resume_git_scan_checkpoint(
    checkpoint: impl AsRef<Path>,
    expected_digest: &str,
    limits: GitBridgeLimits,
    callback: &mut ProgressCallback<'_>,
) -> Result<ImportPlan> {
    let mut progress = Progress::start(callback);
    let (metadata, mut objects) = open(checkpoint.as_ref(), expected_digest, limits)?;
    validation::validate(&metadata, &mut objects, limits)?;
    import::convert(metadata, &mut objects, limits, &mut progress, || Ok(()))
}

/// The objects of a pinned scan, read from its file when asked for.
struct PinnedObjects {
    file: File,
    /// The kind of each, and where its bytes are.
    index: BTreeMap<String, (&'static str, u64, usize)>,
}
impl ObjectSource for PinnedObjects {
    fn read(&mut self, id: &str) -> Result<(&'static str, Vec<u8>)> {
        let (kind, offset, size) = self
            .index
            .get(id)
            .ok_or_else(|| invalid(format!("Git object {id} is missing")))?;
        let mut bytes = vec![0; *size];
        self.file.seek(SeekFrom::Start(*offset))?;
        self.file.read_exact(&mut bytes)?;
        verify_git_id(kind, id, &bytes)?;
        Ok((kind, bytes))
    }
}

fn header_too_long(limits: GitBridgeLimits) -> BridgeError {
    more_than(limits.max_total_bytes, "bytes of references and tags")
}

/// Reads the whole file once against its pin, and keeps where objects are.
fn open(
    path: &Path,
    expected: &str,
    limits: GitBridgeLimits,
) -> Result<(FrozenMetadata, PinnedObjects)> {
    if !expected.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err(invalid(
            "expected full lowercase scan checkpoint SHA256 pin",
        ));
    }
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || is_reparse(&metadata) {
        return Err(invalid("scan checkpoint must be a regular non-link file"));
    }
    let max = limits
        .max_history_bytes
        .checked_add(limits.max_content_bytes)
        .and_then(|n| n.checked_add(limits.max_total_bytes))
        .and_then(|n| n.checked_add(limits.max_objects.checked_mul(74)?))
        .and_then(|n| n.checked_add(128))
        .unwrap_or(usize::MAX);
    if metadata.len() > max as u64 {
        return Err(more_than(max, "bytes in a scan cache"));
    }
    let mut file = HashedFile {
        file: BufReader::with_capacity(1024 * 1024, File::open(path)?),
        hash: Sha256::new(),
        position: 0,
    };
    if file.take(MAGIC.len())? != MAGIC {
        return Err(invalid("scan checkpoint magic/version"));
    }
    let size = file.number()?;
    if size > limits.max_total_bytes {
        return Err(header_too_long(limits));
    }
    let header = file.take(size)?;
    let metadata: FrozenMetadata = serde_json::from_slice(&header).map_err(invalid)?;
    if canonical_json(&metadata).map_err(invalid)? != header {
        return Err(invalid("noncanonical scan checkpoint header"));
    }
    let count = file.number()?;
    if count > limits.max_objects {
        return Err(more_than(limits.max_objects, "Git objects"));
    }
    let width = match metadata.format.as_str() {
        "sha1" => 40,
        "sha256" => 64,
        _ => return Err(invalid("checkpoint Git format")),
    };
    let mut index = BTreeMap::new();
    for _ in 0..count {
        let code = file.take(2)?;
        let kind = usize::from(code[0])
            .checked_sub(1)
            .and_then(|position| KINDS.get(position))
            .ok_or_else(|| invalid("checkpoint object kind"))?;
        let len = usize::from(code[1]);
        if len != width {
            return Err(invalid("checkpoint Git ID length"));
        }
        let id = file.take(len)?;
        let id = hex_id(utf8(&id)?)?.to_owned();
        if index
            .last_key_value()
            .is_some_and(|(prior, _)| prior >= &id)
        {
            return Err(invalid("checkpoint object order/duplicate"));
        }
        let size = file.number()?;
        if size > MAX_OBJECT_BYTES {
            return Err(more_than(MAX_OBJECT_BYTES, "bytes in a Git object"));
        }
        index.insert(id, (*kind, file.position, size));
        file.take(size)?;
    }
    let HashedFile { mut file, hash, .. } = file;
    let mut trailer = [0u8; 32];
    file.read_exact(&mut trailer)?;
    let mut suffix = [0u8; 1];
    if file.read(&mut suffix)? != 0 {
        return Err(invalid("scan checkpoint trailing data"));
    }
    let actual = hash.finalize();
    if actual.as_slice() != trailer || format!("sha256:{actual:x}") != expected {
        return Err(invalid("scan checkpoint digest mismatch"));
    }
    let file = file.into_inner();
    Ok((metadata, PinnedObjects { file, index }))
}

struct HashedFile {
    file: BufReader<File>,
    hash: Sha256,
    position: u64,
}
impl HashedFile {
    fn take(&mut self, length: usize) -> Result<Vec<u8>> {
        let mut bytes = vec![0; length];
        self.file.read_exact(&mut bytes)?;
        self.hash.update(&bytes);
        self.position += length as u64;
        Ok(bytes)
    }
    fn number(&mut self) -> Result<usize> {
        let bytes: [u8; 8] = self
            .take(8)?
            .try_into()
            .map_err(|_| invalid("checkpoint integer framing"))?;
        usize::try_from(u64::from_be_bytes(bytes)).map_err(invalid)
    }
}
fn within(path: &Path, directory: &Path) -> bool {
    if cfg!(windows) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
            .starts_with(PathBuf::from(directory.to_string_lossy().to_lowercase()))
    } else {
        path.starts_with(directory)
    }
}
fn is_reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}
