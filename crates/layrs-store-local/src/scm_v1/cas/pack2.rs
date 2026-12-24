//! Packs v2 of Store format 6 (ADR 0028, `docs/plans/store-format-6.md`).
//!
//! A pack is one immutable file `objects/packs/pack-<32 hex>.lp2`, written by
//! one batch and published by one no-clobber rename:
//!
//! 1. header: magic `LYRSPAK2`, version, reserved;
//! 2. blocks of records: at most 16 KiB of records each, a single record
//!    larger than that has a block of its own. A block is `flags u8,
//!    stored_len u32`, the stored bytes (a zstd frame, or the raw bytes when
//!    zstd does not shrink them, flag bit 0) and an 8-byte checksum (blake3 of
//!    the stored bytes, truncated). A record never spans blocks;
//! 3. metadata: the block table, the explicit records sorted by (kind, id),
//!    the file records (phase 3) with their ChunkId and manifest aliases, and
//!    the FileId section of the explicit manifests;
//! 4. footer: offset and size of the metadata, counts, blake3 of header and
//!    metadata, end magic.
//!
//! A record is `kind u8, codec u8, varint length, body`, without its id: ids
//! live only in the metadata, whose blake3 SQLite registers (`cas_packs`).
//! The metadata is still decoded as untrusted input (bounds, order,
//! uniqueness, ranges within blocks) and every read verifies its content
//! against the requested id (the caller does that, `compact.rs`).
//!
//! Admission ordinals: explicit record `i` (in metadata order) is logical
//! object `i`; file record `f` carries two logical objects, its chunk
//! (`explicit + 2f`) and its recipe manifest (`explicit + 2f + 1`).
//!
//! Version 4 (Store format 8, council s25, s27, s30) adds history records
//! (Operations, StepObservations) and their section (ordinal, sequence,
//! Space), and gives each block of the block table the blake3 of its raw
//! bytes, record headers included: the registered index digest commits to
//! every record's bytes, and a history record (whose id is not a content
//! address) is served only from a block checked against it.
//!
//! Version 3 (Store format 7, council s20) holds a Tree record of up to
//! `MAX_TREE_RECORD_BYTES` in a block of its own: a folder of more than
//! about 7,000 entries no longer becomes a loose uncompressed file. Every
//! other record keeps the 1 MiB bound. It holds `whole` records as version 2.
//!
//! Version 2 (Store format 7, council s13 Q5) adds the `whole` recipe: a
//! file record whose chunk is named by its FileId stores no ChunkId and is
//! left out of the ChunkId order (its FileId order is that order). Version 1
//! never holds a `whole` record.
use super::*;

pub(super) const PACK2_SUFFIX: &str = ".lp2";
const HEADER_MAGIC: &[u8; 8] = b"LYRSPAK2";
const FOOTER_MAGIC: &[u8; 8] = b"LYRSP2EN";
const PACK2_VERSION: u32 = 1;
/// Packs of Store format 7: `whole` file records (council s13 Q5).
const PACK2_VERSION_WHOLE: u32 = 2;
/// Packs Store format 7 writes now: version 2 with large Tree records
/// (council s20).
const PACK2_VERSION_LARGE_TREES: u32 = 3;
/// Packs of Store format 8: version 3 plus history records (Operations,
/// StepObservations) and their section (council s25, s27).
pub(super) const PACK2_VERSION_HISTORY: u32 = 4;
/// Kind code of an Operation record (packs v4).
pub(crate) const OPERATION_KIND: u8 = 11;
/// Kind code of a StepObservation record (packs v4).
pub(crate) const OBSERVATION_KIND: u8 = 12;
/// Longest Space id a history section names.
const MAX_SPACE_ID_BYTES: u64 = 4096;

/// Bytes of a history record's index key (draft 12, council s36 B): 128
/// bits, as an id names one record (every read checks the decoded id), not
/// content. A pack v4 stores only these; the rest of the key is zero.
pub(crate) const HISTORY_KEY_BYTES: usize = 16;

/// A history record's index key: derived from its kind and id, which are
/// not content addresses (every read checks the decoded id); its first
/// `HISTORY_KEY_BYTES`, then zeros.
pub(crate) fn history_key(code: u8, id: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(1 + id.len());
    input.push(code);
    input.extend_from_slice(id.as_bytes());
    let derived = blake3::derive_key("layrs history key v1", &input);
    let kept = history_key_bytes();
    let mut key = [0_u8; 32];
    key[..kept].copy_from_slice(&derived[..kept]);
    key
}

#[cfg(any(test, feature = "test-support"))]
static HISTORY_KEY_FORCED_BYTES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Test support: history keys keep only their first `bytes` (1 to 16)
/// derived bytes, so that ids collide on purpose; `None` restores
/// `HISTORY_KEY_BYTES`. For the whole process: only a test binary of its own
/// sets it.
#[cfg(any(test, feature = "test-support"))]
pub fn set_history_key_bytes(bytes: Option<usize>) {
    let bytes = bytes.map_or(0, |bytes| bytes.clamp(1, HISTORY_KEY_BYTES));
    HISTORY_KEY_FORCED_BYTES.store(bytes, std::sync::atomic::Ordering::Release);
}

/// `HISTORY_KEY_BYTES`, unless a test forced fewer.
fn history_key_bytes() -> usize {
    #[cfg(any(test, feature = "test-support"))]
    {
        let forced = HISTORY_KEY_FORCED_BYTES.load(std::sync::atomic::Ordering::Acquire);
        if forced != 0 {
            return forced;
        }
    }
    HISTORY_KEY_BYTES
}

/// The bytes a pack of `version` stores of a key of kind `code`.
fn stored_key_bytes(version: u32, code: u8) -> usize {
    if version >= PACK2_VERSION_HISTORY && is_history_code(code) {
        HISTORY_KEY_BYTES
    } else {
        32
    }
}

/// Whether `code` is a history record's kind.
pub(crate) fn is_history_code(code: u8) -> bool {
    code == OPERATION_KIND || code == OBSERVATION_KIND
}
pub(super) const HEADER_LEN: u64 = 16;
/// index offset, index length, explicit count, file count, digest, magic.
const FOOTER_LEN: u64 = 8 + 8 + 8 + 8 + 32 + 8;
/// Records whose header and body fit in this many bytes share blocks.
pub(super) const BLOCK_TARGET: usize = 16 * 1024;
/// Largest record body a pack holds; larger records stay loose files.
pub(super) const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// Largest Tree record body a version 3 pack holds (a folder of about
/// 400,000 entries); larger Trees stay loose files.
pub(super) const MAX_TREE_RECORD_BYTES: usize = 64 * 1024 * 1024;
/// A record header is at most 1 + 1 + a 3-byte varint for 1 MiB.
const MAX_RECORD_HEADER: usize = 1 + 1 + 10;
const MAX_RAW_BLOCK: usize = MAX_RECORD_BYTES + MAX_RECORD_HEADER;
const MAX_LARGE_RAW_BLOCK: usize = MAX_TREE_RECORD_BYTES + MAX_RECORD_HEADER;

/// Whether a pack of `version` holds `whole` records (2 and 3).
fn holds_whole(version: u32) -> bool {
    version >= PACK2_VERSION_WHOLE
}

/// The largest decompressed block a pack of `version` holds.
fn max_raw_block(version: u32) -> usize {
    if version >= PACK2_VERSION_LARGE_TREES {
        MAX_LARGE_RAW_BLOCK
    } else {
        MAX_RAW_BLOCK
    }
}

/// The largest body of a record of kind `code` in a pack of `version`.
pub(super) fn max_record_body(version: u32, code: u8) -> usize {
    if version >= PACK2_VERSION_LARGE_TREES
        && (code == kind_code(StoreObjectKind::Tree) || is_history_code(code))
    {
        MAX_TREE_RECORD_BYTES
    } else {
        MAX_RECORD_BYTES
    }
}

/// The largest body of an object of `kind` the packs of a Store keeping
/// `whole` records (format 7) or not hold; a larger one stays loose.
pub(super) fn max_packed_bytes(kind: StoreObjectKind, whole_files: bool) -> usize {
    max_record_body(version_for(whole_files), kind_code(kind))
}
const BLOCK_HEADER_LEN: u64 = 1 + 4;
const BLOCK_CHECKSUM_LEN: usize = 8;
/// Explicit records plus file records of one pack (a batch holds at most
/// 262,144 objects; this leaves room without trusting a footer blindly).
pub(super) const MAX_PACK_ENTRIES: u64 = 4_000_000;
pub(super) const MAX_PACK_BLOCKS: u64 = 4_000_000;
const MAX_METADATA_BYTES: u64 = 512 * 1024 * 1024;
/// Kind code of a file record (codes 1..=9 are `StoreObjectKind`s).
pub(super) const FILE_KIND: u8 = 10;
const CODEC_CANONICAL: u8 = 0;
/// Packs v4 (phases 3b and 3c, council s30): a record in its binary form
/// (`codec::encode_tree_binary` for Trees, `value_codec` for Steps, Views
/// and history records).
pub(super) const CODEC_BINARY: u8 = 1;

/// The one codec a record of kind `code` has in a pack of `version`: in
/// packs v4, binary for Trees (phase 3b) and for Steps, RepositoryViews,
/// Operations and StepObservations (phase 3c); canonical JCS (or raw
/// bytes) for everything else.
pub(super) fn record_codec(version: u32, code: u8) -> u8 {
    let binary = code == kind_code(StoreObjectKind::Tree)
        || code == kind_code(StoreObjectKind::Step)
        || code == kind_code(StoreObjectKind::RepositoryView)
        || is_history_code(code);
    if version >= PACK2_VERSION_HISTORY && binary {
        CODEC_BINARY
    } else {
        CODEC_CANONICAL
    }
}

/// Whether a Tree record of a pack of `version` is binary.
pub(super) fn binary_trees(version: u32) -> bool {
    version >= PACK2_VERSION_HISTORY
}
const FLAG_RAW: u8 = 1;
const ZSTD_LEVEL: i32 = 3;

pub(super) fn pack2_corruption(path: &Path, reason: impl Into<String>) -> CasError {
    CasError::PackCorruption {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

/// Where a record is: its block, the offset of its record header inside the
/// decompressed block, and the length of its body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Location {
    pub(super) block: u32,
    pub(super) offset: u32,
    pub(super) length: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct BlockInfo {
    /// File offset of the block header.
    pub(super) offset: u64,
    pub(super) flags: u8,
    pub(super) stored_len: u32,
    pub(super) raw_len: u32,
    /// Packs v4: the blake3 of the block's raw bytes (record headers
    /// included), committed by the index digest (council s30). A history
    /// record is served only from a block whose hash was checked.
    pub(super) raw_hash: Option<[u8; 32]>,
}

/// The two manifest recipes a file record can carry (phase 3): the standard
/// fixed chunking of captures, and `single`. Any other recipe is stored as
/// an explicit manifest record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Recipe {
    Fixed,
    Single,
    /// The chunk is named by the FileId (council s13 Q5; packs version 2).
    Whole,
}

impl Recipe {
    pub(super) fn code(self) -> u8 {
        match self {
            Self::Fixed => 0,
            Self::Single => 1,
            Self::Whole => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Fixed),
            1 => Some(Self::Single),
            2 => Some(Self::Whole),
            _ => None,
        }
    }

    pub(super) fn chunking(self) -> layrs_core::scm::ChunkingDescriptor {
        match self {
            Self::Fixed => layrs_core::scm::fixed_chunking(0),
            Self::Single => layrs_core::scm::ChunkingDescriptor::single(),
            Self::Whole => layrs_core::scm::ChunkingDescriptor::whole(),
        }
    }

    /// The recipe of `manifest` when it can be a file record: exactly one
    /// chunk covering at most `MAX_RECORD_BYTES`, and a recipe of this enum.
    pub(super) fn of(manifest: &FileManifest) -> Option<Self> {
        let [chunk] = manifest.chunks() else {
            return None;
        };
        if chunk.offset() != 0
            || chunk.byte_length() != manifest.byte_length()
            || manifest.byte_length() > MAX_RECORD_BYTES as u64
        {
            return None;
        }
        [Self::Fixed, Self::Single, Self::Whole]
            .into_iter()
            .find(|recipe| &recipe.chunking() == manifest.chunking())
    }
}

/// Rebuilds the one-chunk manifest a file record stands for. Its id is
/// computed from these fields (canonical JCS), never from the record bytes.
pub(super) fn synthesize_manifest(
    file_id: &layrs_core::scm::FileId,
    chunk_id: &ChunkId,
    byte_length: u64,
    recipe: Recipe,
) -> Result<FileManifest, layrs_core::scm::ScmError> {
    FileManifest::new(
        file_id.clone(),
        byte_length,
        recipe.chunking(),
        vec![layrs_core::scm::FileChunk::new(
            chunk_id.clone(),
            0,
            byte_length,
        )?],
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileRecord {
    pub(super) file_id: [u8; 32],
    pub(super) location: Location,
    pub(super) chunk_id: [u8; 32],
    pub(super) recipe: Recipe,
    /// First 4 bytes of the recipe manifest's id: a lookup by manifest id
    /// narrows to these candidates, then recomputes the full id from the
    /// record's metadata (exact, and never hashes content).
    pub(super) manifest_prefix: [u8; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileIdEntry {
    pub(super) file_id: [u8; 32],
    /// Position of the manifest in the FileManifest run of the index.
    pub(super) manifest: u32,
    /// The manifest's file length, so a File's length is an index answer.
    pub(super) byte_length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KindRun {
    kind: u8,
    start: usize,
    end: usize,
    /// `fanout[b]`: entries of this kind whose first id byte is below `b`.
    fanout: Box<[u32; 257]>,
}

/// A decoded and validated pack v2 metadata area.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Pack2Index {
    /// 1, or 2 for a pack of Store format 7 (`whole` records).
    pub(super) version: u32,
    pub(super) file_len: u64,
    pub(super) digest: [u8; 32],
    pub(super) blocks: Vec<BlockInfo>,
    runs: Vec<KindRun>,
    ids: Vec<[u8; 32]>,
    locations: Vec<Location>,
    pub(super) files: Vec<FileRecord>,
    file_fanout: Box<[u32; 257]>,
    chunk_order: Vec<u32>,
    manifest_order: Vec<u32>,
    pub(super) fileid_section: Vec<FileIdEntry>,
    /// Packs v4: one entry per history record, sorted by (Space, sequence).
    pub(super) history: Vec<HistoryEntry>,
    /// Packs v4: the Space ids the history section names, sorted.
    pub(super) spaces: Vec<String>,
    /// Packs v4: each explicit record's entry in `history`, by ordinal
    /// (`NO_HISTORY` for the others).
    history_by_ordinal: Vec<u32>,
}

/// A history record's section entry: its explicit ordinal, its sequence in
/// the Store's history clock, and its Space (an index into `spaces`). Its
/// bytes are committed by its block's hash (council s30; the per-record
/// digest of s28 r2 is now only in the keys digest).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HistoryEntry {
    pub(crate) ordinal: u32,
    pub(crate) sequence: u64,
    pub(crate) space: Option<u32>,
}

/// A history record's logical digest, what the keys digest commits to: the
/// blake3 of its canonical JCS form (its body, with codec 0).
pub(crate) fn history_digest(body: &[u8]) -> [u8; 32] {
    *blake3::hash(body).as_bytes()
}

/// Checks a decompressed block against its registered hash (packs v4); a
/// pack without block hashes passes.
pub(super) fn check_block_hash(
    index: &Pack2Index,
    block: u32,
    raw: &[u8],
    path: &Path,
) -> CasResult<()> {
    let info = index
        .blocks
        .get(block as usize)
        .ok_or_else(|| pack2_corruption(path, "pack block does not exist"))?;
    match info.raw_hash {
        Some(hash) if *blake3::hash(raw).as_bytes() != hash => Err(pack2_corruption(
            path,
            format!("pack block {block} differs from its registered hash"),
        )),
        _ => Ok(()),
    }
}

fn fanout_of<'a>(ids: impl Iterator<Item = &'a [u8; 32]>) -> Box<[u32; 257]> {
    let mut fanout = Box::new([0_u32; 257]);
    for id in ids {
        fanout[usize::from(id[0]) + 1] += 1;
    }
    for byte in 1..257 {
        fanout[byte] += fanout[byte - 1];
    }
    fanout
}

fn search(ids: &[[u8; 32]], fanout: &[u32; 257], id: &[u8; 32]) -> Option<usize> {
    let low = fanout[usize::from(id[0])] as usize;
    let high = fanout[usize::from(id[0]) + 1] as usize;
    ids.get(low..high)?
        .binary_search(id)
        .ok()
        .map(|found| low + found)
}

impl Pack2Index {
    /// The section entry of the history record at explicit `ordinal`.
    pub(crate) fn history_entry(&self, ordinal: usize) -> Option<&HistoryEntry> {
        let position = *self.history_by_ordinal.get(ordinal)?;
        self.history.get(position as usize)
    }

    /// A history entry's Space id.
    pub(crate) fn space_of(&self, entry: &HistoryEntry) -> Option<&str> {
        entry
            .space
            .and_then(|index| self.spaces.get(index as usize))
            .map(String::as_str)
    }

    /// Explicit records (every kind but file records).
    pub(super) fn explicit_count(&self) -> usize {
        self.ids.len()
    }

    /// Logical objects of this pack: the length of an admission bitmap.
    pub(super) fn logical_count(&self) -> u64 {
        self.ids.len() as u64 + 2 * self.files.len() as u64
    }

    pub(super) fn find(&self, kind: u8, id: &[u8; 32]) -> Option<usize> {
        let run = self.runs.iter().find(|run| run.kind == kind)?;
        search(&self.ids[run.start..run.end], &run.fanout, id).map(|found| run.start + found)
    }

    /// Kind, id and location of explicit record `ordinal`.
    pub(super) fn explicit(&self, ordinal: usize) -> Option<(u8, &[u8; 32], Location)> {
        let run = self
            .runs
            .iter()
            .find(|run| (run.start..run.end).contains(&ordinal))?;
        Some((run.kind, &self.ids[ordinal], self.locations[ordinal]))
    }

    /// Explicit ordinals of one kind, in id order.
    pub(super) fn kind_range(&self, kind: u8) -> std::ops::Range<usize> {
        self.runs
            .iter()
            .find(|run| run.kind == kind)
            .map_or(0..0, |run| run.start..run.end)
    }

    pub(super) fn find_file(&self, file_id: &[u8; 32]) -> Option<usize> {
        let low = self.file_fanout[usize::from(file_id[0])] as usize;
        let high = self.file_fanout[usize::from(file_id[0]) + 1] as usize;
        self.files
            .get(low..high)?
            .binary_search_by(|record| record.file_id.cmp(file_id))
            .ok()
            .map(|found| low + found)
    }

    /// The file record standing for the chunk `chunk_id`: through the
    /// ChunkId order, or a `whole` record named by the same digest.
    pub(super) fn find_chunk_alias(&self, chunk_id: &[u8; 32]) -> Option<usize> {
        self.chunk_order
            .binary_search_by(|file| self.files[*file as usize].chunk_id.cmp(chunk_id))
            .ok()
            .map(|position| self.chunk_order[position] as usize)
            .or_else(|| {
                // Only a version 2 or 3 pack holds whole records.
                holds_whole(self.version)
                    .then(|| self.find_file(chunk_id))
                    .flatten()
                    .filter(|file| self.files[*file].recipe == Recipe::Whole)
            })
    }

    /// File records whose manifest id starts like `manifest_id`; the caller
    /// recomputes each candidate's full id.
    pub(super) fn manifest_alias_candidates(
        &self,
        manifest_id: &[u8; 32],
    ) -> impl Iterator<Item = usize> + '_ {
        let prefix = [
            manifest_id[0],
            manifest_id[1],
            manifest_id[2],
            manifest_id[3],
        ];
        let start = self
            .manifest_order
            .partition_point(|file| self.files[*file as usize].manifest_prefix < prefix);
        self.manifest_order[start..]
            .iter()
            .map(|file| *file as usize)
            .take_while(move |file| self.files[*file].manifest_prefix == prefix)
    }

    /// FileId section entries of `file_id` (explicit manifests), in manifest
    /// position order.
    pub(super) fn fileid_manifests(&self, file_id: &[u8; 32]) -> &[FileIdEntry] {
        let start = self
            .fileid_section
            .partition_point(|entry| &entry.file_id < file_id);
        let end =
            start + self.fileid_section[start..].partition_point(|entry| &entry.file_id == file_id);
        &self.fileid_section[start..end]
    }

    /// Explicit ordinal of the FileManifest at `position` in its run.
    pub(super) fn manifest_ordinal(&self, position: u32) -> Option<usize> {
        let range = self.kind_range(kind_code(StoreObjectKind::FileManifest));
        let ordinal = range.start + position as usize;
        range.contains(&ordinal).then_some(ordinal)
    }

    pub(super) fn chunk_alias_ordinal(&self, file: usize) -> u64 {
        self.ids.len() as u64 + 2 * file as u64
    }

    pub(super) fn manifest_alias_ordinal(&self, file: usize) -> u64 {
        self.ids.len() as u64 + 2 * file as u64 + 1
    }

    /// Every record of each block: explicit ordinals and file record
    /// indexes, for scrub (a damaged block names all of them).
    pub(super) fn records_by_block(&self) -> Vec<Vec<RecordRef>> {
        let mut blocks = vec![Vec::new(); self.blocks.len()];
        for (ordinal, location) in self.locations.iter().enumerate() {
            if let Some(records) = blocks.get_mut(location.block as usize) {
                records.push(RecordRef::Explicit(ordinal));
            }
        }
        for (file, record) in self.files.iter().enumerate() {
            if let Some(records) = blocks.get_mut(record.location.block as usize) {
                records.push(RecordRef::File(file));
            }
        }
        blocks
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordRef {
    Explicit(usize),
    File(usize),
}

/// The code of `kind` in the packs of every format: never renumbered.
#[inline]
pub(super) fn kind_code(kind: StoreObjectKind) -> u8 {
    match kind {
        StoreObjectKind::ChunkRaw => 1,
        StoreObjectKind::FileManifest => 2,
        StoreObjectKind::Tree => 3,
        StoreObjectKind::Symlink => 4,
        StoreObjectKind::Tombstone => 5,
        StoreObjectKind::Step => 6,
        StoreObjectKind::RepositoryView => 7,
        StoreObjectKind::Conflict => 8,
        StoreObjectKind::Product => 9,
    }
}

#[inline]
pub(super) fn kind_of_code(code: u8) -> Option<StoreObjectKind> {
    Some(match code {
        1 => StoreObjectKind::ChunkRaw,
        2 => StoreObjectKind::FileManifest,
        3 => StoreObjectKind::Tree,
        4 => StoreObjectKind::Symlink,
        5 => StoreObjectKind::Tombstone,
        6 => StoreObjectKind::Step,
        7 => StoreObjectKind::RepositoryView,
        8 => StoreObjectKind::Conflict,
        9 => StoreObjectKind::Product,
        _ => return None,
    })
}

/// The raw 32-byte digest of an object id (`blake3:<64 hex>`).
pub(super) fn raw_digest(object_id: &StoreObjectId) -> CasResult<[u8; 32]> {
    hex_digest(digest(object_id)?).ok_or_else(|| CasError::InvalidObjectId {
        kind: object_id.kind(),
        id: object_id.to_string(),
    })
}

pub(super) fn hex_digest(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut digest = [0_u8; 32];
    for (index, byte) in digest.iter_mut().enumerate() {
        let high = (bytes[2 * index] as char).to_digit(16)?;
        let low = (bytes[2 * index + 1] as char).to_digit(16)?;
        if bytes[2 * index].is_ascii_uppercase() || bytes[2 * index + 1].is_ascii_uppercase() {
            return None;
        }
        *byte = (high * 16 + low) as u8;
    }
    Some(digest)
}

pub(crate) fn digest_text(digest: &[u8; 32]) -> String {
    let mut text = String::with_capacity(71);
    text.push_str("blake3:");
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub(super) fn object_id_of(kind: StoreObjectKind, digest: &[u8; 32]) -> CasResult<StoreObjectId> {
    parse_object_id(kind, &digest_text(digest))
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn varint_len(value: u64) -> u64 {
    u64::from(value.checked_ilog2().unwrap_or(0) / 7 + 1)
}

fn record_header(kind: u8, codec: u8, length: usize) -> Vec<u8> {
    let mut header = Vec::with_capacity(MAX_RECORD_HEADER);
    header.push(kind);
    header.push(codec);
    put_varint(&mut header, length as u64);
    header
}

/// Strict little-endian/LEB128 reader over untrusted metadata.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    path: &'a Path,
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> CasResult<&'a [u8]> {
        let end = self
            .at
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| pack2_corruption(self.path, "pack metadata is truncated"))?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    fn u8(&mut self) -> CasResult<u8> {
        Ok(self.take(1)?[0])
    }

    fn id(&mut self) -> CasResult<[u8; 32]> {
        let mut id = [0_u8; 32];
        id.copy_from_slice(self.take(32)?);
        Ok(id)
    }

    /// A minimal LEB128 varint of at most `max`.
    #[inline]
    fn varint(&mut self, max: u64) -> CasResult<u64> {
        match self.bytes.get(self.at) {
            Some(&byte) if byte < 0x80 && u64::from(byte) <= max => {
                self.at += 1;
                Ok(u64::from(byte))
            }
            _ => self.long_varint(max),
        }
    }

    fn long_varint(&mut self, max: u64) -> CasResult<u64> {
        let mut value = 0_u64;
        for index in 0..10 {
            let Some(&byte) = self.bytes.get(self.at) else {
                return Err(pack2_corruption(self.path, "pack metadata is truncated"));
            };
            self.at += 1;
            let bits = u64::from(byte & 0x7f);
            if index == 9 && bits > 1 {
                break;
            }
            value |= bits << (7 * index);
            if byte & 0x80 == 0 {
                if index > 0 && byte == 0 {
                    return Err(pack2_corruption(self.path, "pack varint is not minimal"));
                }
                if value > max {
                    return Err(pack2_corruption(
                        self.path,
                        "pack metadata value is out of bounds",
                    ));
                }
                return Ok(value);
            }
        }
        Err(pack2_corruption(self.path, "pack varint is too long"))
    }

    fn count(&mut self, max: u64) -> CasResult<usize> {
        Ok(self.varint(max)? as usize)
    }
}

fn read_location(
    reader: &mut Reader<'_>,
    blocks: &[BlockInfo],
    max_length: usize,
) -> CasResult<Location> {
    let block = reader.varint(u64::from(u32::MAX))? as u32;
    let offset = reader.varint(u64::from(u32::MAX))? as u32;
    let length = reader.varint(max_length as u64)? as u32;
    let info = blocks
        .get(block as usize)
        .ok_or_else(|| pack2_corruption(reader.path, "pack index entry names no block"))?;
    let header = 2 + varint_len(u64::from(length));
    let end = u64::from(offset) + header + u64::from(length);
    if end > u64::from(info.raw_len) {
        return Err(pack2_corruption(
            reader.path,
            "pack index entry is outside its block",
        ));
    }
    Ok(location_of(block, offset, length))
}

fn location_of(block: u32, offset: u32, length: u32) -> Location {
    Location {
        block,
        offset,
        length,
    }
}

fn write_location(out: &mut Vec<u8>, location: Location) {
    put_varint(out, u64::from(location.block));
    put_varint(out, u64::from(location.offset));
    put_varint(out, u64::from(location.length));
}

fn header_bytes(version: u32) -> [u8; HEADER_LEN as usize] {
    let mut header = [0_u8; HEADER_LEN as usize];
    header[..8].copy_from_slice(HEADER_MAGIC);
    header[8..12].copy_from_slice(&version.to_le_bytes());
    header
}

/// The pack version a Store writes: 4 in format 8 (`history`), 3 when it
/// keeps `whole` records.
pub(super) fn version_for_store(whole_files: bool, history: bool) -> u32 {
    if history {
        PACK2_VERSION_HISTORY
    } else {
        version_for(whole_files)
    }
}

/// The pack version a Store writes: 3 when it keeps `whole` records.
fn version_for(whole_files: bool) -> u32 {
    if whole_files {
        PACK2_VERSION_LARGE_TREES
    } else {
        PACK2_VERSION
    }
}

fn le_u64(bytes: &[u8]) -> u64 {
    let mut value = [0_u8; 8];
    value.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(value)
}

/// Decodes and validates the metadata of a pack whose whole length is
/// `file_len`, given its header, footer and metadata bytes.
fn decode(
    path: &Path,
    file_len: u64,
    header: &[u8],
    footer: &[u8],
    metadata: &[u8],
) -> CasResult<Pack2Index> {
    let version = [
        PACK2_VERSION,
        PACK2_VERSION_WHOLE,
        PACK2_VERSION_LARGE_TREES,
        PACK2_VERSION_HISTORY,
    ]
    .into_iter()
    .find(|version| header == header_bytes(*version))
    .ok_or_else(|| pack2_corruption(path, "unknown pack header or version"))?;
    if &footer[64..72] != FOOTER_MAGIC {
        return Err(pack2_corruption(path, "pack footer magic is missing"));
    }
    // The checksum is computed while the metadata is decoded (a large
    // pack's index is megabytes); a mismatch wins over whatever the decoding
    // found, as when it was checked first.
    let (digest, decoded) = std::thread::scope(|scope| {
        let hashing = (metadata.len() >= 256 * 1024).then(|| {
            scope.spawn(|| {
                let mut hasher = blake3::Hasher::new();
                hasher.update(header);
                hasher.update(metadata);
                *hasher.finalize().as_bytes()
            })
        });
        let decoded =
            (hashing.is_some()).then(|| decode_checked(path, file_len, version, footer, metadata));
        let digest = match hashing {
            Some(hashing) => hashing.join().unwrap_or([0; 32]),
            None => {
                let mut hasher = blake3::Hasher::new();
                hasher.update(header);
                hasher.update(metadata);
                *hasher.finalize().as_bytes()
            }
        };
        (digest, decoded)
    });
    if digest[..] != footer[32..64] {
        return Err(pack2_corruption(path, "pack metadata checksum differs"));
    }
    match decoded {
        Some(decoded) => decoded,
        None => decode_checked(path, file_len, version, footer, metadata),
    }
}

/// `decode` after the header, footer magic and (by the caller) checksum.
fn decode_checked(
    path: &Path,
    file_len: u64,
    version: u32,
    footer: &[u8],
    metadata: &[u8],
) -> CasResult<Pack2Index> {
    let index_offset = le_u64(&footer[0..8]);
    let explicit_count = le_u64(&footer[16..24]);
    let file_count = le_u64(&footer[24..32]);
    let digest: [u8; 32] = footer[32..64]
        .try_into()
        .map_err(|_| pack2_corruption(path, "pack footer is out of bounds"))?;
    let mut reader = Reader {
        bytes: metadata,
        at: 0,
        path,
    };
    let block_count = reader.count(MAX_PACK_BLOCKS)?;
    let mut blocks = Vec::with_capacity(block_count.min(1 << 16));
    let mut offset = HEADER_LEN;
    for _ in 0..block_count {
        let flags = reader.u8()?;
        let raw_len = reader.varint(max_raw_block(version) as u64)? as u32;
        let stored_len = reader.varint(zstd_bound(max_raw_block(version)) as u64)? as u32;
        let valid = match flags {
            0 => raw_len > 0 && stored_len as usize <= zstd_bound(raw_len as usize),
            FLAG_RAW => raw_len > 0 && stored_len == raw_len,
            _ => false,
        };
        if !valid {
            return Err(pack2_corruption(path, "pack block table entry is invalid"));
        }
        let raw_hash = if version >= PACK2_VERSION_HISTORY {
            Some(reader.id()?)
        } else {
            None
        };
        blocks.push(BlockInfo {
            offset,
            flags,
            stored_len,
            raw_len,
            raw_hash,
        });
        offset += BLOCK_HEADER_LEN + u64::from(stored_len) + BLOCK_CHECKSUM_LEN as u64;
    }
    if offset != index_offset {
        return Err(pack2_corruption(
            path,
            "pack blocks do not end where the metadata starts",
        ));
    }
    let history_pack = version >= PACK2_VERSION_HISTORY;
    let kind_count = reader.count(if history_pack { 11 } else { 9 })?;
    let mut runs: Vec<KindRun> = Vec::with_capacity(kind_count);
    let mut ids: Vec<[u8; 32]> = Vec::new();
    let mut locations = Vec::new();
    for _ in 0..kind_count {
        let kind = reader.u8()?;
        let known = kind_of_code(kind).is_some() || (history_pack && is_history_code(kind));
        if !known || runs.last().is_some_and(|run| run.kind >= kind) {
            return Err(pack2_corruption(path, "pack index kinds are invalid"));
        }
        let count = reader.count(MAX_PACK_ENTRIES)?;
        if count == 0 || (ids.len() + count) as u64 > MAX_PACK_ENTRIES {
            return Err(pack2_corruption(path, "pack index kind count is invalid"));
        }
        let start = ids.len();
        let stored = stored_key_bytes(version, kind);
        // The keys first: a count past the metadata is refused before
        // anything is reserved for it.
        let keys = reader.take(count * stored)?;
        ids.extend(keys.chunks_exact(stored).map(|key| {
            let mut id = [0_u8; 32];
            id[..stored].copy_from_slice(key);
            id
        }));
        if ids[start..].windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(pack2_corruption(path, "pack index is not strictly sorted"));
        }
        locations.reserve(count);
        for _ in 0..count {
            locations.push(read_location(
                &mut reader,
                &blocks,
                max_record_body(version, kind),
            )?);
        }
        let fanout = fanout_of(ids[start..].iter());
        runs.push(KindRun {
            kind,
            start,
            end: ids.len(),
            fanout,
        });
    }
    let files_len = reader.count(MAX_PACK_ENTRIES)?;
    if (ids.len() + files_len) as u64 > MAX_PACK_ENTRIES
        || ids.len() as u64 != explicit_count
        || files_len as u64 != file_count
    {
        return Err(pack2_corruption(
            path,
            "pack index counts differ from the footer",
        ));
    }
    let mut files: Vec<FileRecord> = Vec::with_capacity(files_len);
    for _ in 0..files_len {
        let file_id = reader.id()?;
        if files.last().is_some_and(|last| last.file_id >= file_id) {
            return Err(pack2_corruption(
                path,
                "pack file records are not strictly sorted",
            ));
        }
        let location = read_location(&mut reader, &blocks, MAX_RECORD_BYTES)?;
        if location.length == 0 {
            return Err(pack2_corruption(path, "pack file record is empty"));
        }
        let (chunk_id, recipe) = if version == PACK2_VERSION {
            let chunk_id = reader.id()?;
            let recipe = Recipe::from_code(reader.u8()?)
                .filter(|recipe| *recipe != Recipe::Whole)
                .ok_or_else(|| pack2_corruption(path, "pack file record has an unknown recipe"))?;
            (chunk_id, recipe)
        } else {
            let recipe = Recipe::from_code(reader.u8()?)
                .ok_or_else(|| pack2_corruption(path, "pack file record has an unknown recipe"))?;
            // A whole record's chunk is named by its FileId.
            let chunk_id = if recipe == Recipe::Whole {
                file_id
            } else {
                reader.id()?
            };
            (chunk_id, recipe)
        };
        let prefix = reader.take(4)?;
        files.push(FileRecord {
            file_id,
            location,
            chunk_id,
            recipe,
            manifest_prefix: [prefix[0], prefix[1], prefix[2], prefix[3]],
        });
    }
    // Version 2 orders the ChunkIds of the records that are not whole only.
    let ordered: Vec<bool> = files
        .iter()
        .map(|file| file.recipe != Recipe::Whole)
        .collect();
    let chunk_order = read_order(&mut reader, &ordered)?;
    if chunk_order
        .windows(2)
        .any(|pair| files[pair[0] as usize].chunk_id >= files[pair[1] as usize].chunk_id)
    {
        return Err(pack2_corruption(
            path,
            "pack chunk aliases are not strictly sorted",
        ));
    }
    // A ChunkId names one record: never a whole record's FileId as well,
    // whether the other is a file record's chunk or an explicit chunk.
    let whole_named = |chunk: &[u8; 32]| {
        files
            .binary_search_by(|record| record.file_id.cmp(chunk))
            .is_ok_and(|found| files[found].recipe == Recipe::Whole)
    };
    let explicit_chunks = runs
        .iter()
        .find(|run| run.kind == kind_code(StoreObjectKind::ChunkRaw))
        .map_or(&ids[0..0], |run| &ids[run.start..run.end]);
    if holds_whole(version)
        && (chunk_order
            .iter()
            .any(|file| whole_named(&files[*file as usize].chunk_id))
            || explicit_chunks.iter().any(whole_named))
    {
        return Err(pack2_corruption(
            path,
            "a pack chunk alias is also a whole file record",
        ));
    }
    let manifest_order = read_permutation(&mut reader, files.len())?;
    if manifest_order.windows(2).any(|pair| {
        (files[pair[0] as usize].manifest_prefix, pair[0])
            >= (files[pair[1] as usize].manifest_prefix, pair[1])
    }) {
        return Err(pack2_corruption(
            path,
            "pack manifest aliases are not sorted",
        ));
    }
    let manifests = runs
        .iter()
        .find(|run| run.kind == kind_code(StoreObjectKind::FileManifest))
        .map_or(0, |run| run.end - run.start);
    let section_len = reader.count(MAX_PACK_ENTRIES)?;
    if section_len != manifests {
        return Err(pack2_corruption(
            path,
            "pack FileId section does not cover every manifest",
        ));
    }
    let mut seen = vec![false; manifests];
    let mut fileid_section: Vec<FileIdEntry> = Vec::with_capacity(section_len);
    for _ in 0..section_len {
        let file_id = reader.id()?;
        let manifest = reader.varint(manifests.saturating_sub(1) as u64)? as u32;
        let byte_length = reader.varint(u64::MAX)?;
        if std::mem::replace(&mut seen[manifest as usize], true) {
            return Err(pack2_corruption(
                path,
                "pack FileId section repeats a manifest",
            ));
        }
        if fileid_section
            .last()
            .is_some_and(|last| (last.file_id, last.manifest) >= (file_id, manifest))
        {
            return Err(pack2_corruption(path, "pack FileId section is not sorted"));
        }
        fileid_section.push(FileIdEntry {
            file_id,
            manifest,
            byte_length,
        });
    }
    let (history, history_by_ordinal, spaces) = if history_pack {
        decode_history(&mut reader, &runs)?
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };
    if reader.at != metadata.len() {
        return Err(pack2_corruption(path, "pack metadata has trailing bytes"));
    }
    let file_fanout = fanout_of(files.iter().map(|file| &file.file_id));
    Ok(Pack2Index {
        version,
        file_len,
        digest,
        blocks,
        runs,
        ids,
        locations,
        files,
        file_fanout,
        chunk_order,
        manifest_order,
        fileid_section,
        history,
        spaces,
        history_by_ordinal,
    })
}

/// No history entry: an ordinal of `history_by_ordinal` that is no record of
/// history (a pack has at most `MAX_PACK_ENTRIES` entries).
const NO_HISTORY: u32 = u32::MAX;

/// Packs v4: the Space table, then one entry per history record (ordinal,
/// sequence, Space), sorted by (Space, sequence). Every history record has
/// exactly one entry, every entry names one, and sequences are positive and
/// unique in the pack.
fn decode_history(
    reader: &mut Reader<'_>,
    runs: &[KindRun],
) -> CasResult<(Vec<HistoryEntry>, Vec<u32>, Vec<String>)> {
    let path = reader.path;
    let space_count = reader.count(MAX_PACK_ENTRIES)?;
    let mut spaces: Vec<String> = Vec::with_capacity(space_count.min(1 << 12));
    for _ in 0..space_count {
        let length = reader.count(MAX_SPACE_ID_BYTES)?;
        let bytes = reader.take(length)?;
        let space = std::str::from_utf8(bytes)
            .map_err(|_| pack2_corruption(path, "pack history Space is not UTF-8"))?;
        if space.is_empty() || spaces.last().is_some_and(|last| last.as_str() >= space) {
            return Err(pack2_corruption(path, "pack history Spaces are not sorted"));
        }
        spaces.push(space.to_owned());
    }
    let history_runs: Vec<&KindRun> = runs
        .iter()
        .filter(|run| is_history_code(run.kind))
        .collect();
    let records: usize = history_runs.iter().map(|run| run.end - run.start).sum();
    let count = reader.count(MAX_PACK_ENTRIES)?;
    if count != records {
        return Err(pack2_corruption(
            path,
            "pack history section does not cover every history record",
        ));
    }
    let explicit = runs.last().map_or(0, |run| run.end);
    let mut by_ordinal = vec![NO_HISTORY; explicit];
    let mut history: Vec<HistoryEntry> = Vec::with_capacity(count);
    for _ in 0..count {
        let ordinal = reader.varint(explicit.saturating_sub(1) as u64)? as u32;
        let sequence = reader.varint(i64::MAX as u64)?;
        let space = reader.varint(spaces.len() as u64)? as u32;
        let space = space.checked_sub(1);
        let is_history = history_runs
            .iter()
            .any(|run| (run.start..run.end).contains(&(ordinal as usize)));
        let position = history.len() as u32;
        if !is_history
            || std::mem::replace(&mut by_ordinal[ordinal as usize], position) != NO_HISTORY
        {
            return Err(pack2_corruption(
                path,
                "pack history entry names no history record or repeats one",
            ));
        }
        if sequence == 0 {
            return Err(pack2_corruption(path, "pack history sequence is invalid"));
        }
        let key = (space.map_or(0, |space| u64::from(space) + 1), sequence);
        if history.last().is_some_and(|last: &HistoryEntry| {
            (
                last.space.map_or(0, |space| u64::from(space) + 1),
                last.sequence,
            ) >= key
        }) {
            return Err(pack2_corruption(path, "pack history section is not sorted"));
        }
        history.push(HistoryEntry {
            ordinal,
            sequence,
            space,
        });
    }
    let mut sequences: Vec<u64> = history.iter().map(|entry| entry.sequence).collect();
    sequences.sort_unstable();
    if sequences.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(pack2_corruption(path, "pack history sequence is invalid"));
    }
    Ok((history, by_ordinal, spaces))
}

/// A permutation of the records `ordered` marks (every record in version 1,
/// those that are not whole in version 2).
fn read_order(reader: &mut Reader<'_>, ordered: &[bool]) -> CasResult<Vec<u32>> {
    let count = ordered.iter().filter(|listed| **listed).count();
    let mut seen = vec![false; ordered.len()];
    let mut order = Vec::with_capacity(count);
    for _ in 0..count {
        let file = reader.varint(ordered.len().saturating_sub(1) as u64)? as usize;
        if !ordered[file] || std::mem::replace(&mut seen[file], true) {
            return Err(pack2_corruption(
                reader.path,
                "pack alias order repeats or lists a whole record",
            ));
        }
        order.push(file as u32);
    }
    Ok(order)
}

fn read_permutation(reader: &mut Reader<'_>, length: usize) -> CasResult<Vec<u32>> {
    let mut seen = vec![false; length];
    let mut order = Vec::with_capacity(length);
    for _ in 0..length {
        let file = reader.varint(length.saturating_sub(1) as u64)? as usize;
        if std::mem::replace(&mut seen[file], true) {
            return Err(pack2_corruption(
                reader.path,
                "pack alias order repeats a record",
            ));
        }
        order.push(file as u32);
    }
    Ok(order)
}

fn zstd_bound(raw_len: usize) -> usize {
    zstd::zstd_safe::compress_bound(raw_len)
}

/// Positional exact read; a short read is corruption of a registered pack.
pub(super) fn read_at(
    file: &fs::File,
    path: &Path,
    offset: u64,
    buffer: &mut [u8],
) -> CasResult<()> {
    let mut done = 0usize;
    while done < buffer.len() {
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(
            file,
            &mut buffer[done..],
            offset + done as u64,
        );
        #[cfg(unix)]
        let read =
            std::os::unix::fs::FileExt::read_at(file, &mut buffer[done..], offset + done as u64);
        match read {
            Ok(0) => return Err(pack2_corruption(path, "pack is truncated")),
            Ok(count) => done += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error("read CAS pack", path, error)),
        }
    }
    Ok(())
}

/// Where a pack's bytes are: its file, or its whole image in memory (a
/// small pack registered inline in SQLite, council s7 Q1). The same
/// validation applies to both.
#[derive(Clone, Copy)]
pub(super) enum PackSource<'a> {
    File(&'a fs::File),
    Image(&'a [u8]),
}

impl PackSource<'_> {
    fn len(&self, path: &Path) -> CasResult<u64> {
        match self {
            Self::File(file) => Ok(file
                .metadata()
                .map_err(|error| io_error("stat CAS pack", path, error))?
                .len()),
            Self::Image(image) => Ok(image.len() as u64),
        }
    }

    fn read_at(&self, path: &Path, offset: u64, buffer: &mut [u8]) -> CasResult<()> {
        match self {
            Self::File(file) => read_at(file, path, offset, buffer),
            Self::Image(image) => {
                let bytes = usize::try_from(offset)
                    .ok()
                    .and_then(|start| image.get(start..start.checked_add(buffer.len())?))
                    .ok_or_else(|| pack2_corruption(path, "pack is truncated"))?;
                buffer.copy_from_slice(bytes);
                Ok(())
            }
        }
    }
}

/// Reads and validates the metadata of the pack open in `file`. The caller
/// compares `digest` with the digest SQLite registered.
pub(super) fn load(file: &fs::File, path: &Path) -> CasResult<Pack2Index> {
    load_from(PackSource::File(file), path)
}

/// `load` from either source.
pub(super) fn load_from(source: PackSource<'_>, path: &Path) -> CasResult<Pack2Index> {
    let file_len = source.len(path)?;
    if file_len < HEADER_LEN + FOOTER_LEN {
        return Err(pack2_corruption(
            path,
            "pack is shorter than its header and footer",
        ));
    }
    let mut header = [0_u8; HEADER_LEN as usize];
    source.read_at(path, 0, &mut header)?;
    let mut footer = [0_u8; FOOTER_LEN as usize];
    source.read_at(path, file_len - FOOTER_LEN, &mut footer)?;
    let index_offset = le_u64(&footer[0..8]);
    let index_len = le_u64(&footer[8..16]);
    if index_len > MAX_METADATA_BYTES
        || index_offset < HEADER_LEN
        || index_offset.checked_add(index_len) != Some(file_len - FOOTER_LEN)
    {
        return Err(pack2_corruption(path, "pack footer is out of bounds"));
    }
    let mut metadata = vec![0_u8; index_len as usize];
    source.read_at(path, index_offset, &mut metadata)?;
    decode(path, file_len, &header, &footer, &metadata)
}

/// Reads one block, checks its header against the table and its checksum,
/// and decompresses it into exactly its registered raw length.
pub(super) fn read_block(
    file: &fs::File,
    path: &Path,
    index: &Pack2Index,
    block: u32,
) -> CasResult<Vec<u8>> {
    read_block_from(PackSource::File(file), path, index, block)
}

/// `read_block` from either source.
pub(super) fn read_block_from(
    source: PackSource<'_>,
    path: &Path,
    index: &Pack2Index,
    block: u32,
) -> CasResult<Vec<u8>> {
    let info = index
        .blocks
        .get(block as usize)
        .ok_or_else(|| pack2_corruption(path, "pack block does not exist"))?;
    let stored_len = info.stored_len as usize;
    let mut bytes = vec![0_u8; BLOCK_HEADER_LEN as usize + stored_len + BLOCK_CHECKSUM_LEN];
    source.read_at(path, info.offset, &mut bytes)?;
    if bytes[0] != info.flags || bytes[1..5] != info.stored_len.to_le_bytes() {
        return Err(pack2_corruption(
            path,
            format!("pack block {block} header differs from the block table"),
        ));
    }
    let stored = &bytes[BLOCK_HEADER_LEN as usize..BLOCK_HEADER_LEN as usize + stored_len];
    let checksum = &bytes[BLOCK_HEADER_LEN as usize + stored_len..];
    if blake3::hash(stored).as_bytes()[..BLOCK_CHECKSUM_LEN] != *checksum {
        return Err(pack2_corruption(
            path,
            format!("pack block {block} checksum differs"),
        ));
    }
    let raw = if info.flags & FLAG_RAW != 0 {
        stored.to_vec()
    } else {
        zstd::bulk::decompress(stored, info.raw_len as usize).map_err(|error| {
            pack2_corruption(
                path,
                format!("pack block {block} does not decompress: {error}"),
            )
        })?
    };
    if raw.len() != info.raw_len as usize {
        return Err(pack2_corruption(
            path,
            format!("pack block {block} has another length than registered"),
        ));
    }
    Ok(raw)
}

/// The body of the record at `location` in decompressed `block` of a pack
/// of `version`, after checking its header against the index (kind, the
/// kind's codec in that version, length).
pub(super) fn record_body<'a>(
    block: &'a [u8],
    location: Location,
    kind: u8,
    version: u32,
    path: &Path,
) -> CasResult<&'a [u8]> {
    let expected = record_header(kind, record_codec(version, kind), location.length as usize);
    let start = location.offset as usize;
    let body_start = start + expected.len();
    let end = body_start + location.length as usize;
    if block.get(start..body_start) != Some(&expected[..]) || end > block.len() {
        return Err(pack2_corruption(
            path,
            "pack record header differs from its index entry",
        ));
    }
    Ok(&block[body_start..end])
}

/// One block compressed (or kept raw), ready to append.
pub(super) struct EncodedBlock {
    flags: u8,
    stored: Vec<u8>,
    raw_len: u32,
    raw_hash: blake3::Hash,
}

impl EncodedBlock {
    pub(super) fn encode(raw: &[u8]) -> io::Result<Self> {
        let compressed = zstd::bulk::compress(raw, ZSTD_LEVEL)?;
        let (flags, stored) = if compressed.len() < raw.len() {
            (0, compressed)
        } else {
            (FLAG_RAW, raw.to_vec())
        };
        Ok(Self {
            flags,
            stored,
            raw_len: u32::try_from(raw.len()).map_err(io::Error::other)?,
            raw_hash: blake3::hash(raw),
        })
    }

    /// One record alone in its block (bodies larger than a shared block),
    /// with the codec of its kind in a pack of `version`.
    pub(super) fn single_record(kind: u8, version: u32, body: &[u8]) -> io::Result<Self> {
        let mut raw = record_header(kind, record_codec(version, kind), body.len());
        raw.extend_from_slice(body);
        Self::encode(&raw)
    }
}

/// Whether a record body gets a block of its own.
pub(super) fn is_large(body_len: usize) -> bool {
    record_header(0, CODEC_CANONICAL, body_len).len() + body_len > BLOCK_TARGET
}

/// The identities a file record stands for (raw digests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileIdentity {
    pub(super) file_id: [u8; 32],
    pub(super) chunk_id: [u8; 32],
    pub(super) recipe: Recipe,
    pub(super) manifest_id: [u8; 32],
}

/// Streams a pack v2: records into blocks, then metadata and footer.
pub(super) struct Pack2Builder {
    /// `PACK2_VERSION`, or `PACK2_VERSION_LARGE_TREES` in Store format 7.
    version: u32,
    /// Raw bytes records share a block up to (`BLOCK_TARGET`, or more for a
    /// consolidated pack: `set_block_target`).
    block_target: usize,
    block: Vec<u8>,
    /// Records of the open block: (explicit index or file index, offset).
    blocks: Vec<BlockInfo>,
    block_hashes: Vec<blake3::Hash>,
    written: u64,
    /// The index of the open block.
    open_index: u32,
    /// Full blocks for the caller to encode, then `append_encoded`
    /// (`hand_out_blocks`); `None`: they are encoded here.
    handed: Option<Vec<(u32, Vec<u8>)>>,
    /// Blocks encoded before an earlier one was: written after it.
    early: std::collections::BTreeMap<u32, EncodedBlock>,
    explicit: Vec<(u8, [u8; 32], Location)>,
    files: Vec<(FileRecord, [u8; 32])>,
    fileid: Vec<([u8; 32], [u8; 32], u64)>,
    /// History records: (kind code, key, sequence, Space, body digest).
    history: Vec<HistoryRecord>,
    /// Each history record's sequence, body digest and Space, by (code,
    /// key): a second copy must equal the first (consolidation).
    history_copies: HistoryCopies,
}

/// A history record of a pack being built: (code, key, sequence, Space,
/// body digest).
type HistoryRecord = (u8, [u8; 32], u64, Option<String>, [u8; 32]);

/// A pack's history copies by (code, key): (sequence, body digest, Space).
type HistoryCopies = std::collections::HashMap<(u8, [u8; 32]), (u64, [u8; 32], Option<String>)>;

/// What `Pack2Builder::finish` wrote, for the reread check and registration.
#[derive(Debug)]
pub(super) struct SealedPack2 {
    pub(super) digest: [u8; 32],
    pub(super) logical: u64,
    pub(super) explicit: u64,
    pub(super) files: u64,
    pub(super) block_hashes: Vec<blake3::Hash>,
    /// Its keys row (council s17, B1b), registered with it.
    pub(super) keys: super::keys::PackKeys,
}

impl Pack2Builder {
    /// A pack of a Store that keeps `whole` records (format 7) or not.
    pub(super) fn start(out: &mut impl Write, whole_files: bool) -> io::Result<Self> {
        Self::start_version(out, version_for(whole_files))
    }

    /// A pack of a Store of format 8 (`history`: packs v4) or not.
    pub(super) fn start_for(
        out: &mut impl Write,
        whole_files: bool,
        history: bool,
    ) -> io::Result<Self> {
        Self::start_version(out, version_for_store(whole_files, history))
    }

    fn start_version(out: &mut impl Write, version: u32) -> io::Result<Self> {
        out.write_all(&header_bytes(version))?;
        Ok(Self {
            version,
            block_target: BLOCK_TARGET,
            block: Vec::with_capacity(BLOCK_TARGET),
            blocks: Vec::new(),
            block_hashes: Vec::new(),
            written: HEADER_LEN,
            open_index: 0,
            handed: None,
            early: std::collections::BTreeMap::new(),
            explicit: Vec::new(),
            files: Vec::new(),
            fileid: Vec::new(),
            history: Vec::new(),
            history_copies: std::collections::HashMap::new(),
        })
    }

    /// One history record (packs v4): an Operation or a StepObservation,
    /// keyed by its derived key, with its sequence and Space. A second copy
    /// of a key is not written again when its sequence and bytes are equal
    /// (`Ok(false)`), and is refused (`InvalidData`) when they differ
    /// (council s27: never choose one of two conflicting copies).
    pub(super) fn add_history_record(
        &mut self,
        out: &mut impl Write,
        code: u8,
        key: [u8; 32],
        body: &[u8],
        sequence: u64,
        space: Option<String>,
    ) -> io::Result<bool> {
        if self.version < PACK2_VERSION_HISTORY || !is_history_code(code) {
            return Err(io::Error::other("a history record belongs in a pack v4"));
        }
        if sequence == 0 || sequence > i64::MAX as u64 {
            return Err(io::Error::other("a history sequence is positive"));
        }
        let digest = history_digest(body);
        // Packs v4 store it binary (phase 3c), decoded back to `body` before
        // it is written (council s30).
        // Readers refuse a canonical form past the record limit: so does the
        // writer, before encoding (council s33).
        let limit = max_record_body(self.version, code);
        if body.len() > limit {
            return Err(io::Error::other(
                "a history record exceeds the pack record limit",
            ));
        }
        let stored = if record_codec(self.version, code) == CODEC_BINARY {
            let binary = encode_value_binary(body, None)
                .ok_or_else(|| io::Error::other("a history record is not JSON"))?;
            if decode_value_binary(&binary, None, limit as u64).as_deref() != Some(body) {
                return Err(io::Error::other("a history record does not decode back"));
            }
            std::borrow::Cow::Owned(binary)
        } else {
            std::borrow::Cow::Borrowed(body)
        };
        if let Some(copy) = self.history_copies.get(&(code, key)) {
            if *copy == (sequence, digest, space.clone()) {
                return Ok(false);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "two copies of a history record differ",
            ));
        }
        let location = self.place(out, code, &stored, None)?;
        self.explicit.push((code, key, location));
        self.history
            .push((code, key, sequence, space.clone(), digest));
        self.history_copies
            .insert((code, key), (sequence, digest, space));
        Ok(true)
    }

    /// Leaves the encoding of full blocks to the caller, who shares this
    /// builder under a lock (`take_handed`), or takes it back.
    pub(super) fn hand_out_blocks(&mut self, hand_out: bool) {
        self.handed = hand_out.then(Vec::new);
    }

    pub(super) fn take_handed(&mut self) -> Vec<(u32, Vec<u8>)> {
        self.handed.as_mut().map(std::mem::take).unwrap_or_default()
    }

    /// Writes the encoded block `index` once every block before it is.
    pub(super) fn append_encoded(
        &mut self,
        out: &mut impl Write,
        index: u32,
        block: EncodedBlock,
    ) -> io::Result<()> {
        self.early.insert(index, block);
        while let Some(block) = self.early.remove(&(self.blocks.len() as u32)) {
            self.append_block(out, block)?;
        }
        Ok(())
    }

    /// The open block's index, now closed.
    fn close_index(&mut self) -> io::Result<u32> {
        let index = self.open_index;
        self.open_index = index
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many blocks in a pack"))?;
        Ok(index)
    }

    fn append_block(&mut self, out: &mut impl Write, block: EncodedBlock) -> io::Result<()> {
        let stored_len = u32::try_from(block.stored.len()).map_err(io::Error::other)?;
        out.write_all(&[block.flags])?;
        out.write_all(&stored_len.to_le_bytes())?;
        out.write_all(&block.stored)?;
        out.write_all(&blake3::hash(&block.stored).as_bytes()[..BLOCK_CHECKSUM_LEN])?;
        self.blocks.push(BlockInfo {
            offset: self.written,
            flags: block.flags,
            stored_len,
            raw_len: block.raw_len,
            raw_hash: (self.version >= PACK2_VERSION_HISTORY).then(|| *block.raw_hash.as_bytes()),
        });
        self.block_hashes.push(block.raw_hash);
        self.written += BLOCK_HEADER_LEN + u64::from(stored_len) + BLOCK_CHECKSUM_LEN as u64;
        Ok(())
    }

    fn flush(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.block.is_empty() {
            return Ok(());
        }
        let raw = std::mem::replace(&mut self.block, Vec::with_capacity(BLOCK_TARGET));
        let index = self.close_index()?;
        if let Some(handed) = &mut self.handed {
            handed.push((index, raw));
            return Ok(());
        }
        self.append_encoded(out, index, EncodedBlock::encode(&raw)?)
    }

    /// Lets records share blocks of up to `target` raw bytes (at most a
    /// record's limit, which every reader accepts as a block): a
    /// consolidated pack whose versions of one folder sit together compresses
    /// them against each other (council s24, phase 1).
    pub(super) fn set_block_target(&mut self, target: usize) {
        self.block_target = target.clamp(BLOCK_TARGET, MAX_RECORD_BYTES);
    }

    /// Ends the block being filled: the next record starts a new one.
    pub(super) fn cut_block(&mut self, out: &mut impl Write) -> io::Result<()> {
        self.flush(out)
    }

    /// Whether a record of `body_len` bytes gets a block of its own here.
    fn alone(&self, body_len: usize) -> bool {
        record_header(0, CODEC_CANONICAL, body_len).len() + body_len > self.block_target
    }

    /// Appends one record and returns where it is. A large body is encoded
    /// here unless the caller already did (`encoded`, outside any lock).
    fn place(
        &mut self,
        out: &mut impl Write,
        kind: u8,
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<Location> {
        if body.len() > max_record_body(self.version, kind) {
            return Err(io::Error::other("record exceeds the pack record limit"));
        }
        let length = body.len() as u32;
        if self.alone(body.len()) {
            // Flushing first keeps every block index final once assigned.
            self.flush(out)?;
            let block = match encoded {
                Some(block) => block,
                None => EncodedBlock::single_record(kind, self.version, body)?,
            };
            let index = self.close_index()?;
            self.append_encoded(out, index, block)?;
            return Ok(location_of(index, 0, length));
        }
        let header = record_header(kind, record_codec(self.version, kind), body.len());
        if self.block.len() + header.len() + body.len() > self.block_target {
            self.flush(out)?;
        }
        let offset = self.block.len() as u32;
        self.block.extend_from_slice(&header);
        self.block.extend_from_slice(body);
        Ok(location_of(self.open_index, offset, length))
    }

    /// This pack's version (its records' codecs follow from it).
    pub(super) fn version(&self) -> u32 {
        self.version
    }

    pub(super) fn add_record(
        &mut self,
        out: &mut impl Write,
        kind: StoreObjectKind,
        id: [u8; 32],
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<()> {
        let code = kind_code(kind);
        let location = self.place(out, code, body, encoded)?;
        self.explicit.push((code, id, location));
        Ok(())
    }

    /// The FileId section entry of an explicit manifest record.
    pub(super) fn add_manifest_file(
        &mut self,
        file_id: [u8; 32],
        manifest_id: [u8; 32],
        length: u64,
    ) {
        self.fileid.push((file_id, manifest_id, length));
    }

    /// One file record: the raw bytes of a single-chunk File, keyed by its
    /// FileId, standing for its chunk and its recipe manifest.
    pub(super) fn add_file(
        &mut self,
        out: &mut impl Write,
        identity: FileIdentity,
        body: &[u8],
        encoded: Option<EncodedBlock>,
    ) -> io::Result<()> {
        if body.is_empty() {
            return Err(io::Error::other("a file record holds at least one byte"));
        }
        if identity.recipe == Recipe::Whole
            && (!holds_whole(self.version) || identity.chunk_id != identity.file_id)
        {
            return Err(io::Error::other(
                "a whole file record is named by its FileId, in a format 7 pack",
            ));
        }
        let location = self.place(out, FILE_KIND, body, encoded)?;
        let manifest_id = identity.manifest_id;
        self.files.push((
            FileRecord {
                file_id: identity.file_id,
                location,
                chunk_id: identity.chunk_id,
                recipe: identity.recipe,
                manifest_prefix: [
                    manifest_id[0],
                    manifest_id[1],
                    manifest_id[2],
                    manifest_id[3],
                ],
            },
            manifest_id,
        ));
        Ok(())
    }

    /// Flushes the last block, writes metadata and footer.
    pub(super) fn finish(mut self, out: &mut impl Write) -> io::Result<SealedPack2> {
        self.flush(out)?;
        let invalid = |reason: &str| io::Error::other(reason.to_owned());
        if self.blocks.len() != self.open_index as usize {
            return Err(invalid("a block of the pack was never encoded"));
        }
        self.explicit
            .sort_unstable_by(|left, right| (left.0, left.1).cmp(&(right.0, right.1)));
        if self
            .explicit
            .windows(2)
            .any(|pair| (pair[0].0, pair[0].1) == (pair[1].0, pair[1].1))
        {
            return Err(invalid("duplicate record in a pack"));
        }
        self.files
            .sort_unstable_by(|left, right| left.0.file_id.cmp(&right.0.file_id));
        if self
            .files
            .windows(2)
            .any(|pair| pair[0].0.file_id == pair[1].0.file_id)
        {
            return Err(invalid("duplicate file record in a pack"));
        }
        let manifest_code = kind_code(StoreObjectKind::FileManifest);
        let manifest_ids: Vec<[u8; 32]> = self
            .explicit
            .iter()
            .filter(|entry| entry.0 == manifest_code)
            .map(|entry| entry.1)
            .collect();
        if self.fileid.len() != manifest_ids.len() {
            return Err(invalid("every explicit manifest needs its FileId entry"));
        }
        let mut section = Vec::with_capacity(self.fileid.len());
        for (file_id, manifest_id, length) in &self.fileid {
            let position = manifest_ids
                .binary_search(manifest_id)
                .map_err(|_| invalid("FileId entry of a manifest outside the pack"))?;
            section.push((*file_id, position as u32, *length));
        }
        section.sort_unstable();
        if section.windows(2).any(|pair| pair[0].1 == pair[1].1) {
            return Err(invalid("a manifest has two FileId entries"));
        }

        let mut metadata = Vec::new();
        put_varint(&mut metadata, self.blocks.len() as u64);
        for block in &self.blocks {
            metadata.push(block.flags);
            put_varint(&mut metadata, u64::from(block.raw_len));
            put_varint(&mut metadata, u64::from(block.stored_len));
            if let Some(hash) = &block.raw_hash {
                metadata.extend_from_slice(hash);
            }
        }
        let mut kinds: Vec<u8> = self.explicit.iter().map(|entry| entry.0).collect();
        kinds.dedup();
        put_varint(&mut metadata, kinds.len() as u64);
        for kind in kinds {
            let run: Vec<_> = self
                .explicit
                .iter()
                .filter(|entry| entry.0 == kind)
                .collect();
            metadata.push(kind);
            put_varint(&mut metadata, run.len() as u64);
            let stored = stored_key_bytes(self.version, kind);
            for entry in &run {
                if entry.1[stored..].iter().any(|byte| *byte != 0) {
                    return Err(invalid("a history key longer than a pack stores"));
                }
                metadata.extend_from_slice(&entry.1[..stored]);
            }
            for entry in &run {
                write_location(&mut metadata, entry.2);
            }
        }
        put_varint(&mut metadata, self.files.len() as u64);
        for (file, _) in &self.files {
            metadata.extend_from_slice(&file.file_id);
            write_location(&mut metadata, file.location);
            if self.version == PACK2_VERSION {
                metadata.extend_from_slice(&file.chunk_id);
                metadata.push(file.recipe.code());
            } else {
                metadata.push(file.recipe.code());
                if file.recipe != Recipe::Whole {
                    metadata.extend_from_slice(&file.chunk_id);
                }
            }
            metadata.extend_from_slice(&file.manifest_prefix);
        }
        // Version 2 orders the ChunkIds of the records that are not whole.
        let mut chunk_order: Vec<u32> = (0..self.files.len() as u32)
            .filter(|file| self.files[*file as usize].0.recipe != Recipe::Whole)
            .collect();
        chunk_order.sort_unstable_by(|left, right| {
            self.files[*left as usize]
                .0
                .chunk_id
                .cmp(&self.files[*right as usize].0.chunk_id)
        });
        let whole_named = |chunk: &[u8; 32]| {
            self.files
                .binary_search_by(|record| record.0.file_id.cmp(chunk))
                .is_ok_and(|found| self.files[found].0.recipe == Recipe::Whole)
        };
        let chunk_code = kind_code(StoreObjectKind::ChunkRaw);
        if chunk_order.windows(2).any(|pair| {
            self.files[pair[0] as usize].0.chunk_id == self.files[pair[1] as usize].0.chunk_id
        }) || chunk_order
            .iter()
            .any(|file| whole_named(&self.files[*file as usize].0.chunk_id))
            || self
                .explicit
                .iter()
                .any(|entry| entry.0 == chunk_code && whole_named(&entry.1))
        {
            return Err(invalid("two file records share a chunk"));
        }
        for file in &chunk_order {
            put_varint(&mut metadata, u64::from(*file));
        }
        let mut manifest_order: Vec<u32> = (0..self.files.len() as u32).collect();
        manifest_order
            .sort_unstable_by_key(|file| (self.files[*file as usize].0.manifest_prefix, *file));
        for file in &manifest_order {
            put_varint(&mut metadata, u64::from(*file));
        }
        put_varint(&mut metadata, section.len() as u64);
        for (file_id, position, length) in &section {
            metadata.extend_from_slice(file_id);
            put_varint(&mut metadata, u64::from(*position));
            put_varint(&mut metadata, *length);
        }
        let history = self.history_entries()?;
        if self.version >= PACK2_VERSION_HISTORY {
            put_varint(&mut metadata, history.1.len() as u64);
            for space in &history.1 {
                put_varint(&mut metadata, space.len() as u64);
                metadata.extend_from_slice(space.as_bytes());
            }
            put_varint(&mut metadata, history.0.len() as u64);
            for entry in &history.0 {
                put_varint(&mut metadata, u64::from(entry.ordinal));
                put_varint(&mut metadata, entry.sequence);
                put_varint(
                    &mut metadata,
                    entry.space.map_or(0, |space| u64::from(space) + 1),
                );
            }
        }
        let keys = self.keys(&section, &history.0, &history.1, &history.2)?;

        let mut hasher = blake3::Hasher::new();
        hasher.update(&header_bytes(self.version));
        hasher.update(&metadata);
        let digest = *hasher.finalize().as_bytes();
        let mut footer = Vec::with_capacity(FOOTER_LEN as usize);
        footer.extend_from_slice(&self.written.to_le_bytes());
        footer.extend_from_slice(&(metadata.len() as u64).to_le_bytes());
        footer.extend_from_slice(&(self.explicit.len() as u64).to_le_bytes());
        footer.extend_from_slice(&(self.files.len() as u64).to_le_bytes());
        footer.extend_from_slice(&digest);
        footer.extend_from_slice(FOOTER_MAGIC);
        out.write_all(&metadata)?;
        out.write_all(&footer)?;
        Ok(SealedPack2 {
            digest,
            logical: self.explicit.len() as u64 + 2 * self.files.len() as u64,
            explicit: self.explicit.len() as u64,
            files: self.files.len() as u64,
            block_hashes: self.block_hashes,
            keys,
        })
    }

    /// The history section of the sealed pack (explicit records sorted):
    /// its entries sorted by (Space, sequence), and its Space table.
    #[allow(clippy::type_complexity)]
    fn history_entries(
        &self,
    ) -> io::Result<(
        Vec<HistoryEntry>,
        Vec<String>,
        std::collections::HashMap<u32, [u8; 32]>,
    )> {
        let invalid = |reason: &str| io::Error::other(reason.to_owned());
        let mut spaces: Vec<String> = self
            .history
            .iter()
            .filter_map(|record| record.3.clone())
            .collect();
        spaces.sort_unstable();
        spaces.dedup();
        let mut sequences = std::collections::HashSet::with_capacity(self.history.len());
        let mut entries = Vec::with_capacity(self.history.len());
        let mut digests = std::collections::HashMap::with_capacity(self.history.len());
        for (code, key, sequence, space, digest) in &self.history {
            let ordinal = self
                .explicit
                .binary_search_by(|entry| (entry.0, entry.1).cmp(&(*code, *key)))
                .map_err(|_| invalid("a history record is not in the pack"))?;
            if !sequences.insert(*sequence) {
                return Err(invalid("two history records share a sequence"));
            }
            let space = match space {
                Some(space) => Some(
                    spaces
                        .binary_search(space)
                        .map_err(|_| invalid("a history Space is not in the table"))?
                        as u32,
                ),
                None => None,
            };
            entries.push(HistoryEntry {
                ordinal: ordinal as u32,
                sequence: *sequence,
                space,
            });
            digests.insert(ordinal as u32, *digest);
        }
        entries.sort_unstable_by_key(|entry| {
            (
                entry.space.map_or(0, |space| u64::from(space) + 1),
                entry.sequence,
            )
        });
        Ok((entries, spaces, digests))
    }

    /// The keys row of the sealed pack, from its records in index order:
    /// explicit records sorted by kind and id, then file records by FileId,
    /// each with its chunk and manifest aliases (the ordinals of the
    /// admission bitmaps), the FileId section, and (packs v4) each history
    /// record's sequence and Space, with one key per Space with history.
    fn keys(
        &self,
        section: &[([u8; 32], u32, u64)],
        history: &[HistoryEntry],
        spaces: &[String],
        digests: &std::collections::HashMap<u32, [u8; 32]>,
    ) -> io::Result<super::keys::PackKeys> {
        use super::keys::{self, Ordinal, SectionEntry};
        let by_ordinal: std::collections::HashMap<u32, &HistoryEntry> =
            history.iter().map(|entry| (entry.ordinal, entry)).collect();
        let mut ordinals = Vec::with_capacity(self.explicit.len() + 2 * self.files.len());
        let mut tagged =
            Vec::with_capacity(self.explicit.len() + 3 * self.files.len() + section.len());
        for (ordinal, (code, id, _)) in self.explicit.iter().enumerate() {
            match by_ordinal.get(&(ordinal as u32)) {
                Some(entry) => ordinals.push(Ordinal::History {
                    kind_code: *code,
                    id,
                    sequence: entry.sequence,
                    space: entry
                        .space
                        .and_then(|space| spaces.get(space as usize))
                        .map(String::as_str),
                    digest: digests
                        .get(&(ordinal as u32))
                        .ok_or_else(|| io::Error::other("a history record has no digest"))?,
                }),
                None => ordinals.push(Ordinal::Explicit {
                    kind_code: *code,
                    id,
                }),
            }
            tagged.push(keys::explicit_key(*code, id));
        }
        for space in spaces {
            tagged.push(keys::space_history_key(space));
        }
        for (file, manifest_id) in &self.files {
            ordinals.push(Ordinal::ChunkAlias {
                file_id: &file.file_id,
                chunk_id: &file.chunk_id,
                recipe: file.recipe.code(),
                length: u64::from(file.location.length),
            });
            ordinals.push(Ordinal::ManifestAlias {
                file_id: &file.file_id,
                manifest_id,
            });
            tagged.push(keys::key(keys::FILE_RECORD_TAG, &file.file_id));
            // A whole record's chunk is named by its FileId: the record key
            // answers for it.
            if file.recipe != Recipe::Whole {
                tagged.push(keys::key(keys::CHUNK_ALIAS_TAG, &file.chunk_id));
            }
            tagged.push(keys::key(keys::MANIFEST_ALIAS_TAG, manifest_id));
        }
        let entries: Vec<SectionEntry<'_>> = section
            .iter()
            .map(|(file_id, position, length)| SectionEntry {
                file_id,
                manifest_position: *position,
                length: *length,
            })
            .collect();
        for (file_id, _, _) in section {
            tagged.push(keys::key(keys::FILEID_SECTION_TAG, file_id));
        }
        keys::PackKeys::build(&ordinals, &entries, tagged, keys::RICE_BITS)
    }
}

/// Rereads a sealed pack: its metadata must decode to the written digest and
/// every block must decompress to the raw bytes written.
pub(super) fn verify_written(
    file: &fs::File,
    path: &Path,
    sealed: &SealedPack2,
) -> CasResult<Pack2Index> {
    verify_written_from(PackSource::File(file), path, sealed)
}

/// `verify_written` from either source: an inline image is validated as
/// untrusted input exactly as a reread file (council s7 Q1).
pub(super) fn verify_written_from(
    source: PackSource<'_>,
    path: &Path,
    sealed: &SealedPack2,
) -> CasResult<Pack2Index> {
    let index = load_from(source, path)?;
    if index.digest != sealed.digest
        || index.explicit_count() as u64 != sealed.explicit
        || index.files.len() as u64 != sealed.files
        || index.blocks.len() != sealed.block_hashes.len()
    {
        return Err(pack2_corruption(
            path,
            "pack reread differs from the written one",
        ));
    }
    for (block, hash) in sealed.block_hashes.iter().enumerate() {
        if blake3::hash(&read_block_from(source, path, &index, block as u32)?) != *hash {
            return Err(pack2_corruption(
                path,
                "pack block reread differs from the written one",
            ));
        }
    }
    Ok(index)
}

pub(super) fn valid_pack2_name(name: &OsStr) -> bool {
    let Some(hex) = name
        .to_str()
        .and_then(|text| text.strip_prefix("pack-"))
        .and_then(|text| text.strip_suffix(PACK2_SUFFIX))
    else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub(super) fn new_pack2_name() -> std::ffi::OsString {
    let hash = blake3::hash(staging_name().as_bytes());
    std::ffi::OsString::from(format!("pack-{}{PACK2_SUFFIX}", &hash.to_hex()[..32]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "layrs-pack2-test-{}-{name}-{}",
            std::process::id(),
            STAGING_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    struct Written {
        path: PathBuf,
        file: fs::File,
        sealed: SealedPack2,
    }

    impl Drop for Written {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    fn write(name: &str, build: impl FnOnce(&mut Pack2Builder, &mut fs::File)) -> Written {
        write_version(name, false, build)
    }

    /// `write` of a pack version 2 (Store format 7) when `whole_files`.
    fn write_version(
        name: &str,
        whole_files: bool,
        build: impl FnOnce(&mut Pack2Builder, &mut fs::File),
    ) -> Written {
        let path = temp_path(name);
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut builder = Pack2Builder::start(&mut file, whole_files).unwrap();
        build(&mut builder, &mut file);
        let sealed = builder.finish(&mut file).unwrap();
        file.sync_all().unwrap();
        Written { path, file, sealed }
    }

    fn chunk(text: &str) -> Chunk {
        Chunk::new(text.as_bytes().to_vec()).unwrap()
    }

    /// Packs v4 hold history records with their section: one entry per
    /// record, sorted by (Space, sequence), Spaces in a sorted table; a pack
    /// of another version refuses them (council s27).
    #[test]
    fn history_records_round_trip_with_their_section() {
        let path = temp_path("history");
        let mut file = fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut builder = Pack2Builder::start_for(&mut file, true, true).unwrap();
        let empty = Tree::new(vec![]).unwrap();
        let tree = CanonicalObject::Tree(empty.clone());
        let tree_id = id_of(&tree.object_id());
        // Packs v4 hold Trees in their binary form (phase 3b).
        builder
            .add_record(
                &mut file,
                StoreObjectKind::Tree,
                tree_id,
                &encode_tree_binary(&empty),
                None,
            )
            .unwrap();
        let records = [
            (OPERATION_KIND, short(7), 5, Some("space:b")),
            (OBSERVATION_KIND, short(3), 6, None),
            (OPERATION_KIND, short(1), 9, Some("space:a")),
            (OBSERVATION_KIND, short(9), 2, Some("space:b")),
        ];
        for (code, key, sequence, space) in records {
            builder
                .add_history_record(
                    &mut file,
                    code,
                    key,
                    format!("{{\"n\":{sequence}}}").as_bytes(),
                    sequence,
                    space.map(str::to_owned),
                )
                .unwrap();
        }
        builder.finish(&mut file).unwrap();
        file.sync_all().unwrap();
        let index = load(&file, &path).unwrap();
        assert_eq!(index.version, PACK2_VERSION_HISTORY);
        assert_eq!(index.spaces, ["space:a", "space:b"]);
        let listed: Vec<(u8, [u8; 32], u64, Option<&str>)> = index
            .history
            .iter()
            .map(|entry| {
                let (code, key, _) = index.explicit(entry.ordinal as usize).unwrap();
                (code, *key, entry.sequence, index.space_of(entry))
            })
            .collect();
        assert_eq!(
            listed,
            [
                (OBSERVATION_KIND, short(3), 6, None),
                (OPERATION_KIND, short(1), 9, Some("space:a")),
                (OBSERVATION_KIND, short(9), 2, Some("space:b")),
                (OPERATION_KIND, short(7), 5, Some("space:b")),
            ]
        );
        // Every block's raw bytes are committed by the index (council s30):
        // a record's bytes changed in its block fail the check.
        for entry in &index.history {
            let (code, _, location) = index.explicit(entry.ordinal as usize).unwrap();
            let mut block = read_block(&file, &path, &index, location.block).unwrap();
            check_block_hash(&index, location.block, &block, &path).unwrap();
            let body = record_body(&block, location, code, index.version, &path).unwrap();
            // Stored binary (phase 3c), its canonical bytes as written.
            assert_eq!(
                history_canonical(index.version, code, body, &path).unwrap(),
                format!("{{\"n\":{}}}", entry.sequence).as_bytes()
            );
            let last = block.len() - 1;
            block[last] ^= 1;
            assert!(check_block_hash(&index, location.block, &block, &path).is_err());
        }
        assert!(index.blocks.iter().all(|block| block.raw_hash.is_some()));
        let _ = fs::remove_file(&path);

        // A pack v3 refuses a history record; two records may not share a
        // sequence.
        let mut sink = Vec::new();
        let mut older = Pack2Builder::start_for(&mut sink, true, false).unwrap();
        assert!(
            older
                .add_history_record(&mut sink, OPERATION_KIND, short(1), b"{\"x\":1}", 1, None)
                .is_err()
        );
        let mut sink = Vec::new();
        let mut twice = Pack2Builder::start_for(&mut sink, true, true).unwrap();
        twice
            .add_history_record(&mut sink, OPERATION_KIND, short(1), b"{\"x\":1}", 4, None)
            .unwrap();
        twice
            .add_history_record(&mut sink, OBSERVATION_KIND, short(2), b"{\"y\":1}", 4, None)
            .unwrap();
        assert!(twice.finish(&mut sink).is_err());
        // A history key is stored in 16 bytes (draft 12): the index holds
        // them, not 32, and a key with more is refused.
        let metadata = |key: [u8; 32]| {
            let mut sink = Vec::new();
            let mut builder = Pack2Builder::start_for(&mut sink, true, true).unwrap();
            builder
                .add_history_record(&mut sink, OPERATION_KIND, key, b"{\"x\":1}", 1, None)
                .unwrap();
            builder.finish(&mut sink).map(|_| {
                let footer = sink.len() - FOOTER_LEN as usize;
                let at = |from: usize| {
                    u64::from_le_bytes(sink[footer + from..footer + from + 8].try_into().unwrap())
                        as usize
                };
                sink[at(0)..at(0) + at(8)].to_vec()
            })
        };
        let stored = metadata(short(5)).unwrap();
        assert!(
            stored
                .windows(HISTORY_KEY_BYTES)
                .any(|window| window == [5; 16])
        );
        assert!(!stored.windows(32).any(|window| window == short(5)));
        let mut long = short(5);
        long[31] = 1;
        assert!(metadata(long).is_err());
    }

    /// A history key as `history_key` makes them: 16 bytes, then zeros.
    fn short(byte: u8) -> [u8; 32] {
        let mut key = [0_u8; 32];
        key[..HISTORY_KEY_BYTES].fill(byte);
        key
    }

    fn id_of(object: &StoreObjectId) -> [u8; 32] {
        raw_digest(object).unwrap()
    }

    /// Phases 3b and 3c: each record's header carries its kind's one codec
    /// in its pack's version; Trees, Steps, Views and history records are
    /// binary in packs v4, the other kinds JCS, and either spelling in the
    /// other version is refused.
    #[test]
    fn record_headers_carry_the_codec_of_their_version() {
        let tree = kind_code(StoreObjectKind::Tree);
        let step = kind_code(StoreObjectKind::Step);
        let manifest = kind_code(StoreObjectKind::FileManifest);
        let path = Path::new("pack");
        let location = location_of(0, 0, 3);
        let block = |kind: u8, codec: u8| [vec![kind, codec, 3], b"abc".to_vec()].concat();
        for (version, kind, codec, accepted) in [
            (PACK2_VERSION_HISTORY, tree, CODEC_BINARY, true),
            (PACK2_VERSION_HISTORY, tree, CODEC_CANONICAL, false),
            (PACK2_VERSION_LARGE_TREES, tree, CODEC_CANONICAL, true),
            (PACK2_VERSION_LARGE_TREES, tree, CODEC_BINARY, false),
            (PACK2_VERSION_HISTORY, step, CODEC_BINARY, true),
            (PACK2_VERSION_HISTORY, step, CODEC_CANONICAL, false),
            (PACK2_VERSION_HISTORY, OPERATION_KIND, CODEC_BINARY, true),
            (
                PACK2_VERSION_HISTORY,
                OPERATION_KIND,
                CODEC_CANONICAL,
                false,
            ),
            (PACK2_VERSION_HISTORY, manifest, CODEC_CANONICAL, true),
            (PACK2_VERSION_HISTORY, manifest, CODEC_BINARY, false),
            (PACK2_VERSION_LARGE_TREES, step, CODEC_CANONICAL, true),
        ] {
            assert_eq!(
                record_body(&block(kind, codec), location, kind, version, path).is_ok(),
                accepted,
                "version {version}, kind {kind}, codec {codec}"
            );
        }
    }

    fn read(written: &Written, index: &Pack2Index, kind: u8, location: Location) -> Vec<u8> {
        let block = read_block(&written.file, &written.path, index, location.block).unwrap();
        record_body(&block, location, kind, index.version, &written.path)
            .unwrap()
            .to_vec()
    }

    #[test]
    fn mixed_kinds_round_trip_across_block_boundaries() {
        // ~300 records of ~100 bytes overflow two 16 KiB blocks; a 20 KiB
        // record gets a block of its own.
        let chunks: Vec<Chunk> = (0..300)
            .map(|index| chunk(&format!("{index:04} {}", "x".repeat(90 + index % 7))))
            .collect();
        let large = Chunk::new(vec![7_u8; 20 * 1024]).unwrap();
        let written = write("mixed", |builder, file| {
            for value in &chunks {
                let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
                builder
                    .add_record(file, StoreObjectKind::ChunkRaw, id, value.bytes(), None)
                    .unwrap();
            }
            let id = id_of(&StoreObjectId::ChunkRaw(large.id().clone()));
            let encoded = EncodedBlock::single_record(1, PACK2_VERSION, large.bytes()).unwrap();
            builder
                .add_record(
                    file,
                    StoreObjectKind::ChunkRaw,
                    id,
                    large.bytes(),
                    Some(encoded),
                )
                .unwrap();
            builder
                .add_record(file, StoreObjectKind::Tree, [3; 32], b"{\"tree\":1}", None)
                .unwrap();
        });
        let index = verify_written(&written.file, &written.path, &written.sealed).unwrap();
        assert!(index.blocks.len() >= 3, "{} blocks", index.blocks.len());
        assert!(
            index
                .blocks
                .iter()
                .all(|block| block.raw_len as usize <= BLOCK_TARGET
                    || block.raw_len as usize > 20 * 1024)
        );
        assert_eq!(index.logical_count(), 302);
        for value in chunks.iter().chain([&large]) {
            let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
            let ordinal = index.find(1, &id).unwrap();
            let (kind, found, location) = index.explicit(ordinal).unwrap();
            assert_eq!((kind, found), (1, &id));
            assert_eq!(read(&written, &index, 1, location), value.bytes());
        }
        let tree = index.find(3, &[3; 32]).unwrap();
        assert_eq!(
            tree, 301,
            "kind-major ordinals: the tree follows every chunk"
        );
        assert!(index.find(3, &[4; 32]).is_none());
        assert!(index.find(2, &[3; 32]).is_none());
    }

    #[test]
    fn incompressible_blocks_are_stored_raw() {
        let mut noise = Vec::with_capacity(30 * 1024);
        let mut state = 0x1234_5678_u32;
        for _ in 0..30 * 1024 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            noise.push((state >> 24) as u8);
        }
        let written = write("raw", |builder, file| {
            builder
                .add_record(file, StoreObjectKind::ChunkRaw, [1; 32], &noise, None)
                .unwrap();
        });
        let index = verify_written(&written.file, &written.path, &written.sealed).unwrap();
        assert_eq!(index.blocks[0].flags, FLAG_RAW);
        let location = index.explicit(0).unwrap().2;
        assert_eq!(read(&written, &index, 1, location), noise);
    }

    #[test]
    fn file_records_answer_by_file_chunk_and_manifest_id() {
        let bytes = b"hello file record".to_vec();
        let value = chunk("hello file record");
        let file_id = layrs_core::scm::FileId::from_bytes(&bytes);
        let manifest =
            FileManifest::from_chunks(Recipe::Fixed.chunking(), &[value.clone()]).unwrap();
        assert_eq!(Recipe::of(&manifest), Some(Recipe::Fixed));
        let other = chunk("explicit manifest file");
        let other_manifest = FileManifest::from_chunks(
            layrs_core::scm::ChunkingDescriptor::deterministic_fixed(512 * 1024).unwrap(),
            &[other.clone()],
        )
        .unwrap();
        assert_eq!(Recipe::of(&other_manifest), None);
        let manifest_id = id_of(&StoreObjectId::FileManifest(manifest.id().clone()));
        let written = write("files", |builder, file| {
            builder
                .add_file(
                    file,
                    FileIdentity {
                        file_id: id_of_file(&file_id),
                        chunk_id: id_of(&StoreObjectId::ChunkRaw(value.id().clone())),
                        recipe: Recipe::Fixed,
                        manifest_id,
                    },
                    &bytes,
                    None,
                )
                .unwrap();
            let other_manifest_id =
                id_of(&StoreObjectId::FileManifest(other_manifest.id().clone()));
            let encoded =
                encode_object(&CanonicalObject::FileManifest(other_manifest.clone())).unwrap();
            builder
                .add_record(
                    file,
                    StoreObjectKind::FileManifest,
                    other_manifest_id,
                    &encoded,
                    None,
                )
                .unwrap();
            builder.add_manifest_file(
                id_of_file(other_manifest.file_id()),
                other_manifest_id,
                other_manifest.byte_length(),
            );
        });
        let index = verify_written(&written.file, &written.path, &written.sealed).unwrap();
        assert_eq!(index.logical_count(), 3);
        let file = index.find_file(&id_of_file(&file_id)).unwrap();
        assert_eq!(index.chunk_alias_ordinal(file), 1);
        assert_eq!(index.manifest_alias_ordinal(file), 2);
        let record = index.files[file];
        assert_eq!(read(&written, &index, FILE_KIND, record.location), bytes);
        assert_eq!(
            index.find_chunk_alias(&id_of(&StoreObjectId::ChunkRaw(value.id().clone()))),
            Some(file)
        );
        assert!(index.find_chunk_alias(&[9; 32]).is_none());
        let candidates: Vec<_> = index.manifest_alias_candidates(&manifest_id).collect();
        assert_eq!(candidates, vec![file]);
        let rebuilt =
            synthesize_manifest(&file_id, value.id(), bytes.len() as u64, record.recipe).unwrap();
        assert_eq!(rebuilt, manifest);
        let entries = index.fileid_manifests(&id_of_file(other_manifest.file_id()));
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].byte_length, other_manifest.byte_length());
        assert_eq!(index.manifest_ordinal(entries[0].manifest), Some(0));
        assert!(index.fileid_manifests(&id_of_file(&file_id)).is_empty());
    }

    fn id_of_file(file_id: &layrs_core::scm::FileId) -> [u8; 32] {
        hex_digest(file_id.as_str().strip_prefix("blake3:").unwrap()).unwrap()
    }

    #[test]
    fn a_damaged_block_fails_alone() {
        let first: Vec<Chunk> = (0..200)
            .map(|i| chunk(&format!("first {i} {}", "a".repeat(100))))
            .collect();
        let written = write("damaged", |builder, file| {
            for value in &first {
                let id = id_of(&StoreObjectId::ChunkRaw(value.id().clone()));
                builder
                    .add_record(file, StoreObjectKind::ChunkRaw, id, value.bytes(), None)
                    .unwrap();
            }
        });
        let index = verify_written(&written.file, &written.path, &written.sealed).unwrap();
        assert!(index.blocks.len() >= 2);
        // Flip a stored byte of block 0.
        let at = index.blocks[0].offset + BLOCK_HEADER_LEN + 3;
        let mut byte = [0_u8; 1];
        read_at(&written.file, &written.path, at, &mut byte).unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&written.path)
            .unwrap();
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(&[byte[0] ^ 0x40]).unwrap();
        drop(file);
        let error = read_block(&written.file, &written.path, &index, 0).unwrap_err();
        assert!(matches!(error, CasError::PackCorruption { .. }), "{error}");
        assert!(read_block(&written.file, &written.path, &index, 1).is_ok());
        let by_block = index.records_by_block();
        assert!(!by_block[0].is_empty() && !by_block[1].is_empty());
        // The metadata is untouched: it still loads.
        assert!(load(&written.file, &written.path).is_ok());
    }

    #[test]
    fn damaged_or_truncated_metadata_is_corruption() {
        let written = write("index", |builder, file| {
            builder
                .add_record(file, StoreObjectKind::Tree, [5; 32], b"tree", None)
                .unwrap();
        });
        let length = written.file.metadata().unwrap().len();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .open(&written.path)
            .unwrap();
        // One flipped metadata byte breaks the checksum.
        file.seek(SeekFrom::Start(length - FOOTER_LEN - 3)).unwrap();
        file.write_all(&[0xee]).unwrap();
        let error = load(&written.file, &written.path).unwrap_err();
        assert!(matches!(error, CasError::PackCorruption { .. }), "{error}");
        file.set_len(length - 5).unwrap();
        drop(file);
        let error = load(&written.file, &written.path).unwrap_err();
        assert!(matches!(error, CasError::PackCorruption { .. }), "{error}");
    }

    #[test]
    fn untrusted_metadata_is_bounded_and_ordered() {
        let path = Path::new("pack");
        let header = header_bytes(PACK2_VERSION);
        let footer = |metadata: &[u8], explicit: u64, files: u64| {
            let mut hasher = blake3::Hasher::new();
            hasher.update(&header);
            hasher.update(metadata);
            let mut footer = Vec::new();
            footer.extend_from_slice(&HEADER_LEN.to_le_bytes());
            footer.extend_from_slice(&(metadata.len() as u64).to_le_bytes());
            footer.extend_from_slice(&explicit.to_le_bytes());
            footer.extend_from_slice(&files.to_le_bytes());
            footer.extend_from_slice(hasher.finalize().as_bytes());
            footer.extend_from_slice(FOOTER_MAGIC);
            footer
        };
        let decode_with = |metadata: Vec<u8>, explicit: u64| {
            decode(
                path,
                HEADER_LEN + metadata.len() as u64 + FOOTER_LEN,
                &header,
                &footer(&metadata, explicit, 0),
                &metadata,
            )
        };
        // No blocks, one tree kind with two unsorted ids.
        let mut unsorted = vec![0, 1, 3, 2];
        unsorted.extend_from_slice(&[2; 32]);
        unsorted.extend_from_slice(&[1; 32]);
        assert!(decode_with(unsorted, 2).is_err());
        // An entry naming a missing block.
        let mut missing = vec![0, 1, 3, 1];
        missing.extend_from_slice(&[1; 32]);
        missing.extend_from_slice(&[0, 0, 1, 0, 0, 0, 0]);
        assert!(decode_with(missing, 1).is_err());
        // A non-minimal varint.
        assert!(decode_with(vec![0x80, 0x00, 0, 0, 0, 0], 0).is_err());
        // Empty but well formed: no block, no kind, no file, no FileId.
        assert!(decode_with(vec![0, 0, 0, 0], 0).is_ok());
        // Trailing bytes.
        assert!(decode_with(vec![0, 0, 0, 0, 0], 0).is_err());
    }

    /// `written`'s metadata decoded under `version`, after `patch`, with a
    /// checksum that matches: only the structural refusals can catch it.
    fn resealed(
        written: &Written,
        version: u32,
        patch: impl FnOnce(&mut Vec<u8>),
    ) -> CasResult<Pack2Index> {
        let bytes = fs::read(&written.path).unwrap();
        let end = bytes.len() - FOOTER_LEN as usize;
        let mut footer = bytes[end..].to_vec();
        let mut metadata = bytes[le_u64(&footer[0..8]) as usize..end].to_vec();
        patch(&mut metadata);
        let header = header_bytes(version);
        let mut hasher = blake3::Hasher::new();
        hasher.update(&header);
        hasher.update(&metadata);
        footer[32..64].copy_from_slice(hasher.finalize().as_bytes());
        decode(
            Path::new("resealed"),
            bytes.len() as u64,
            &header,
            &footer,
            &metadata,
        )
    }

    fn replace_id(metadata: &mut [u8], from: [u8; 32], to: [u8; 32]) -> usize {
        let at = metadata
            .windows(32)
            .position(|window| window == from)
            .expect("the id is in the metadata");
        metadata[at..at + 32].copy_from_slice(&to);
        at
    }

    fn refused(decoded: CasResult<Pack2Index>, reason: &str) {
        match decoded {
            Err(CasError::PackCorruption { reason: found, .. }) => {
                assert!(found.contains(reason), "{found}")
            }
            other => panic!("expected {reason:?}, got {other:?}"),
        }
    }

    /// Packs version 2 (council s13 Q5): a whole record, a single-chunk
    /// record and an explicit chunk round-trip; a ChunkId equal to a whole
    /// record's FileId, as a record's chunk or an explicit chunk, and a whole
    /// recipe in a version 1 pack are refused (council s16 r3).
    #[test]
    fn version_2_records_round_trip_and_ambiguous_ids_are_refused() {
        let id = |label: &str| *blake3::hash(label.as_bytes()).as_bytes();
        let (whole, single, single_chunk, explicit) = (
            id("whole"),
            id("single"),
            id("single chunk"),
            id("explicit"),
        );
        let written = write_version("whole", true, |builder, file| {
            builder
                .add_file(
                    file,
                    FileIdentity {
                        file_id: whole,
                        chunk_id: whole,
                        recipe: Recipe::Whole,
                        manifest_id: id("whole manifest"),
                    },
                    b"whole bytes",
                    None,
                )
                .unwrap();
            builder
                .add_file(
                    file,
                    FileIdentity {
                        file_id: single,
                        chunk_id: single_chunk,
                        recipe: Recipe::Single,
                        manifest_id: id("single manifest"),
                    },
                    b"single bytes",
                    None,
                )
                .unwrap();
            builder
                .add_record(file, StoreObjectKind::ChunkRaw, explicit, b"explicit", None)
                .unwrap();
        });
        let index = verify_written(&written.file, &written.path, &written.sealed).unwrap();
        assert_eq!(index.version, PACK2_VERSION_LARGE_TREES);
        let whole_file = index.find_file(&whole).unwrap();
        assert_eq!(index.files[whole_file].recipe, Recipe::Whole);
        assert_eq!(index.find_chunk_alias(&whole), Some(whole_file));
        assert_eq!(
            index.find_chunk_alias(&single_chunk),
            index.find_file(&single)
        );
        assert!(index.find_chunk_alias(&explicit).is_none());
        assert!(resealed(&written, PACK2_VERSION_WHOLE, |_| ()).is_ok());
        refused(
            resealed(&written, PACK2_VERSION_WHOLE, |metadata| {
                replace_id(metadata, explicit, whole);
            }),
            "also a whole file record",
        );
        refused(
            resealed(&written, PACK2_VERSION_WHOLE, |metadata| {
                replace_id(metadata, single_chunk, whole);
            }),
            "also a whole file record",
        );
        // Version 1: the record's chunk id, then its recipe code.
        let written = write("whole-in-v1", |builder, file| {
            builder
                .add_file(
                    file,
                    FileIdentity {
                        file_id: single,
                        chunk_id: single_chunk,
                        recipe: Recipe::Single,
                        manifest_id: id("single manifest"),
                    },
                    b"single bytes",
                    None,
                )
                .unwrap();
        });
        assert!(resealed(&written, PACK2_VERSION, |_| ()).is_ok());
        refused(
            resealed(&written, PACK2_VERSION, |metadata| {
                let at = replace_id(metadata, single_chunk, single_chunk);
                metadata[at + 32] = Recipe::Whole.code();
            }),
            "unknown recipe",
        );
    }

    #[test]
    fn pack2_names_are_strict() {
        assert!(valid_pack2_name(OsStr::new(
            "pack-0123456789abcdef0123456789abcdef.lp2"
        )));
        assert!(!valid_pack2_name(OsStr::new(
            "pack-0123456789abcdef0123456789abcdef.lpk"
        )));
        assert!(!valid_pack2_name(OsStr::new("pack-0123.lp2")));
        assert!(valid_pack2_name(&new_pack2_name()));
    }
}
