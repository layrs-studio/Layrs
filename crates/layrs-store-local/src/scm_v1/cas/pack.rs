//! The pack: one immutable image of many small records.
//!
//! A pack is a file `objects/packs/pack-<32 hex>.pack`, written by one batch
//! under a staging name and published under its own, never over another file
//! (`staging::publish_no_clobber`), or, when small, the same image in a row of
//! `cas_pack_inline`:
//!
//! 1. header: magic `LYRSPACK`, version;
//! 2. blocks of records: at most 16 KiB of records each, a single record
//!    larger than that has a block of its own. A block is a zstd frame, or the
//!    raw bytes when zstd does not shrink them. A record never spans blocks;
//! 3. metadata: the block table (each block's raw and stored length and the
//!    blake3 of its raw bytes), the explicit records sorted by (kind, id), the
//!    file records with their ChunkId and manifest aliases, the FileId section
//!    of the explicit manifests, the history section (each Operation's and
//!    StepObservation's ordinal, sequence and Space), and the Trees stored as
//!    deltas, each with its base (`tree_delta`);
//! 4. the length of the metadata, a little-endian u64.
//!
//! A record is its body alone: its id, kind and length live only in the
//! metadata, whose blake3 SQLite registers (`cas_packs`). That digest commits
//! to every byte of the pack, through the hash of each block, which every read
//! checks. The metadata is still decoded as untrusted input (bounds, order,
//! uniqueness, ranges within blocks), and every read verifies its content
//! against the requested id (the caller does that).
//!
//! A `whole` file record's chunk is named by its FileId: it stores no ChunkId
//! and is left out of the ChunkId order (its FileId order is that order).
//!
//! Admission ordinals: explicit record `i` (in metadata order) is logical
//! object `i`; file record `f` carries two logical objects, its chunk
//! (`explicit + 2f`) and its recipe manifest (`explicit + 2f + 1`).
use super::super::varint::{Reader, put_varint};
use super::*;
use metadata::{MAX_METADATA_BYTES, MetadataReader};
use tree_delta::TreeDeltas;

mod blocks;
mod builder;
mod explicit;
mod files;
mod history;
mod identity;
mod manifests;
mod metadata;
#[cfg(test)]
mod tests;
pub(super) mod tree_delta;

pub(super) use blocks::{
    BLOCK_TARGET, BlockInfo, EncodedBlock, MAX_PACK_BLOCKS, PackSource, is_large, read_block,
    record_body,
};
pub(super) use builder::{PackBuilder, SealedPack, verify_written};
pub(super) use explicit::ExplicitRecords;
pub(super) use files::{FileIdentity, FileRecord, FileRecords, Recipe, synthesize_manifest};
pub(super) use history::HistorySection;
#[cfg(any(test, feature = "test-support"))]
pub use identity::set_history_key_bytes;
pub(crate) use identity::{
    FILE_KIND, OBSERVATION_KIND, OPERATION_KIND, digest_text, hex, history_key, identity_of,
    is_history_code, kind_code, kind_of_code, object_id_of, raw_digest,
};
pub(super) use manifests::ManifestFiles;

pub(super) const PACK_SUFFIX: &str = ".pack";
const HEADER_MAGIC: &[u8; 8] = b"LYRSPACK";
const VERSION: u32 = 4;
const HEADER_LEN: u64 = 8 + 4;
/// The length of the metadata, which ends the pack.
const TRAILER_LEN: u64 = 8;
/// Largest body of a content record; larger objects stay loose files.
pub(super) const MAX_RECORD_BYTES: usize = 1024 * 1024;
/// Largest body of a Tree (a folder of about 400,000 entries) or history
/// record.
pub(super) const MAX_TREE_RECORD_BYTES: usize = 64 * 1024 * 1024;
/// Explicit records plus file records of one pack (a batch holds at most
/// 262,144 objects; this leaves room without trusting a count blindly).
pub(super) const MAX_PACK_ENTRIES: u64 = 4_000_000;

/// The largest body of a record of kind `code`.
pub(super) fn max_record_body(code: u8) -> usize {
    if code == kind_code(StoreObjectKind::Tree) || is_history_code(code) {
        MAX_TREE_RECORD_BYTES
    } else {
        MAX_RECORD_BYTES
    }
}

/// Whether a record of kind `code` stored in full is in binary form
/// (`tree_codec::encode_tree_binary` for Trees, `value_codec` for Steps, Views and
/// history records); every other is canonical JCS, or a chunk's raw bytes.
pub(super) fn is_binary(code: u8) -> bool {
    code == kind_code(StoreObjectKind::Tree)
        || code == kind_code(StoreObjectKind::Step)
        || code == kind_code(StoreObjectKind::RepositoryView)
        || is_history_code(code)
}

pub(super) fn pack_corruption(path: &Path, reason: impl Into<String>) -> CasError {
    CasError::PackCorruption {
        path: path.to_path_buf(),
        reason: reason.into(),
    }
}

/// Where a record is: its block, and its place in the decompressed block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Location {
    pub(super) block: u32,
    pub(super) offset: u32,
    pub(super) length: u32,
}

/// The validated metadata of a pack.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PackIndex {
    pub(super) file_len: u64,
    pub(super) digest: [u8; 32],
    pub(super) blocks: Vec<BlockInfo>,
    pub(super) explicit: ExplicitRecords,
    pub(super) files: FileRecords,
    pub(super) manifests: ManifestFiles,
    pub(super) history: HistorySection,
    tree_deltas: TreeDeltas,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordRef {
    Explicit(usize),
    File(usize),
}

impl PackIndex {
    /// The ordinal of the base of the Tree at explicit `ordinal`, when it is
    /// stored as a delta; `None` for every record stored in full.
    pub(super) fn delta_base(&self, ordinal: usize) -> Option<usize> {
        let first = self.explicit.range(kind_code(StoreObjectKind::Tree)).start;
        let base = self.tree_deltas.base_of(ordinal.checked_sub(first)?)?;
        Some(first + base)
    }

    /// The decompressed bytes of every block.
    pub(super) fn raw_len(&self) -> u64 {
        self.blocks
            .iter()
            .map(|block| u64::from(block.raw_len))
            .sum()
    }

    /// The bytes of the bases of every delta, counted once per delta: about
    /// what rebuilding each of them writes.
    pub(super) fn rebuilt_len(&self) -> u64 {
        let first = self.explicit.range(kind_code(StoreObjectKind::Tree)).start;
        self.tree_deltas
            .bases()
            .map(|base| u64::from(self.explicit.locations()[first + base].length))
            .sum()
    }

    /// The bytes of the Trees stored in full that may become deltas: the large
    /// ones, but for the largest, which stands for their base.
    pub(super) fn wide_trees_len(&self) -> u64 {
        let length = |tree: usize| self.explicit.locations()[tree].length;
        let wide = self
            .explicit
            .range(kind_code(StoreObjectKind::Tree))
            .filter(|tree| tree_delta::is_wide(length(*tree) as usize))
            .filter(|tree| self.delta_base(*tree).is_none())
            .map(|tree| u64::from(length(tree)));
        let (total, largest) = wide.fold((0, 0), |(total, largest), length| {
            (total + length, length.max(largest))
        });
        total - largest
    }

    /// Logical objects of this pack: the length of an admission bitmap.
    pub(super) fn logical_count(&self) -> u64 {
        self.chunk_alias_ordinal(self.files.len())
    }

    /// The logical ordinal of the chunk of file record `file`.
    pub(super) fn chunk_alias_ordinal(&self, file: usize) -> u64 {
        self.explicit.len() as u64 + 2 * file as u64
    }

    /// The logical ordinal of the manifest of file record `file`.
    pub(super) fn manifest_alias_ordinal(&self, file: usize) -> u64 {
        self.chunk_alias_ordinal(file) + 1
    }

    /// Every record of each block, for fsck: a damaged block names all of
    /// them.
    pub(super) fn records_by_block(&self) -> Vec<Vec<RecordRef>> {
        let explicit = self.explicit.locations().iter().enumerate();
        let explicit = explicit.map(|(ordinal, at)| (at, RecordRef::Explicit(ordinal)));
        let files = self.files.records.iter().enumerate();
        let files = files.map(|(file, record)| (&record.location, RecordRef::File(file)));
        let mut blocks = vec![Vec::new(); self.blocks.len()];
        for (location, record) in explicit.chain(files) {
            blocks[location.block as usize].push(record);
        }
        blocks
    }
}

fn header_bytes() -> [u8; HEADER_LEN as usize] {
    let mut header = [0_u8; HEADER_LEN as usize];
    header[..8].copy_from_slice(HEADER_MAGIC);
    header[8..].copy_from_slice(&VERSION.to_le_bytes());
    header
}

/// Reads and validates the metadata of a pack. The caller compares its digest
/// with the one SQLite registered.
pub(super) fn load(source: PackSource<'_>, path: &Path) -> CasResult<PackIndex> {
    let mut header = [0_u8; HEADER_LEN as usize];
    source.read_at(path, 0, &mut header)?;
    if header != header_bytes() {
        return Err(pack_corruption(path, "unknown pack header or version"));
    }
    let file_len = source.len(path)?;
    let end = file_len.saturating_sub(TRAILER_LEN);
    let mut trailer = [0_u8; TRAILER_LEN as usize];
    source.read_at(path, end, &mut trailer)?;
    let length = u64::from_le_bytes(trailer);
    let start = end
        .checked_sub(length)
        .filter(|start| *start >= HEADER_LEN && length <= MAX_METADATA_BYTES)
        .ok_or_else(|| pack_corruption(path, "pack metadata is out of bounds"))?;
    let mut metadata = vec![0_u8; length as usize];
    source.read_at(path, start, &mut metadata)?;
    decode(path, file_len, &metadata)
}

/// From this many bytes the metadata is hashed on a thread of its own while it
/// is decoded.
const HASHED_BESIDE: usize = 256 * 1024;

/// Decodes and validates the metadata of a pack of `file_len` bytes.
fn decode(path: &Path, file_len: u64, metadata: &[u8]) -> CasResult<PackIndex> {
    std::thread::scope(|scope| {
        let hashing =
            (metadata.len() >= HASHED_BESIDE).then(|| scope.spawn(|| blake3::hash(metadata)));
        let mut reader = MetadataReader::new(path, metadata);
        let mut blocks = blocks::read_table(&mut reader)?;
        let end = blocks.last().map_or(HEADER_LEN, BlockInfo::end);
        if end + metadata.len() as u64 + TRAILER_LEN != file_len {
            return Err(reader.refusal("pack blocks do not end where the metadata starts"));
        }
        let explicit = ExplicitRecords::read(&mut reader, &blocks)?;
        for tree in explicit.range(kind_code(StoreObjectKind::Tree)) {
            blocks[explicit.locations()[tree].block as usize].holds_trees = true;
        }
        let files = FileRecords::read(&mut reader, &blocks, &explicit)?;
        let manifests = ManifestFiles::read(&mut reader, &explicit)?;
        let history = HistorySection::read(&mut reader, &explicit)?;
        let tree_deltas = TreeDeltas::read(&mut reader, &explicit)?;
        reader.finish()?;
        let digest = match hashing {
            Some(hashing) => hashing
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            None => blake3::hash(metadata),
        };
        Ok(PackIndex {
            file_len,
            digest: digest.into(),
            blocks,
            explicit,
            files,
            manifests,
            history,
            tree_deltas,
        })
    })
}

pub(super) fn valid_pack_name(name: &OsStr) -> bool {
    let Some(hex) = name
        .to_str()
        .and_then(|text| text.strip_prefix("pack-"))
        .and_then(|text| text.strip_suffix(PACK_SUFFIX))
    else {
        return false;
    };
    hex.len() == 32
        && hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

pub(super) fn new_pack_name() -> String {
    let hash = blake3::hash(staging_name().as_bytes());
    format!("pack-{}{PACK_SUFFIX}", &hash.to_hex()[..32])
}
