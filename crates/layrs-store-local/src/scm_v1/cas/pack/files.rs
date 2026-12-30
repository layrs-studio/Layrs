//! The file records: the bytes of a File of one chunk, stored once under its
//! FileId, standing for the chunk and for its manifest as well.
use super::identity::{Fanout, fanned, fanout_of};
use super::metadata::{Checked, MetadataReader, write_location};
use super::*;

/// The manifest recipes a file record can carry. Any other recipe is stored
/// as an explicit manifest record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Recipe {
    Fixed,
    Single,
    /// The chunk is named by the FileId.
    Whole,
}

impl Recipe {
    pub(crate) fn code(self) -> u8 {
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

    pub(crate) fn chunking(self) -> layrs_core::scm::ChunkingDescriptor {
        match self {
            Self::Fixed => layrs_core::scm::fixed_chunking(0),
            Self::Single => layrs_core::scm::ChunkingDescriptor::single(),
            Self::Whole => layrs_core::scm::ChunkingDescriptor::whole(),
        }
    }

    /// The recipe of `manifest` when it can be a file record: exactly one
    /// chunk covering at most `MAX_RECORD_BYTES`, and a recipe of this enum.
    pub(crate) fn of(manifest: &FileManifest) -> Option<Self> {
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
pub(crate) fn synthesize_manifest(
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

/// The identities a file record stands for (raw digests).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) file_id: [u8; 32],
    pub(crate) chunk_id: [u8; 32],
    pub(crate) recipe: Recipe,
    pub(crate) manifest_id: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileRecord {
    pub(crate) file_id: [u8; 32],
    pub(crate) location: Location,
    pub(crate) chunk_id: [u8; 32],
    pub(crate) recipe: Recipe,
    /// First bytes of its manifest's id: a lookup by manifest id narrows to
    /// these candidates, then recomputes the full id from the record's
    /// metadata (exact, and never hashes content).
    pub(crate) manifest_prefix: [u8; 4],
}

impl FileRecord {
    pub(super) fn new(identity: &FileIdentity, location: Location) -> Self {
        Self {
            file_id: identity.file_id,
            location,
            chunk_id: identity.chunk_id,
            recipe: identity.recipe,
            manifest_prefix: prefix(&identity.manifest_id),
        }
    }

    fn read(reader: &mut MetadataReader<'_>, blocks: &[BlockInfo]) -> CasResult<Self> {
        let file_id = reader.array()?;
        let location = reader.location(blocks, MAX_RECORD_BYTES)?;
        if location.length == 0 {
            return Err(reader.refusal("pack file record is empty"));
        }
        let recipe = Recipe::from_code(reader.u8()?)
            .ok_or_else(|| reader.refusal("pack file record has an unknown recipe"))?;
        let chunk_id = match recipe {
            Recipe::Whole => file_id,
            Recipe::Fixed | Recipe::Single => reader.array()?,
        };
        Ok(Self {
            file_id,
            location,
            chunk_id,
            recipe,
            manifest_prefix: reader.array()?,
        })
    }

    fn write(&self, metadata: &mut Vec<u8>) {
        metadata.extend_from_slice(&self.file_id);
        write_location(metadata, self.location);
        metadata.push(self.recipe.code());
        if self.recipe != Recipe::Whole {
            metadata.extend_from_slice(&self.chunk_id);
        }
        metadata.extend_from_slice(&self.manifest_prefix);
    }
}

fn prefix(manifest_id: &[u8; 32]) -> [u8; 4] {
    let [a, b, c, d, ..] = *manifest_id;
    [a, b, c, d]
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileRecords {
    /// By FileId.
    pub(crate) records: Vec<FileRecord>,
    fanout: Fanout,
    /// The records that store a ChunkId, by it.
    by_chunk: Vec<u32>,
    /// Every record, by its manifest's prefix.
    by_manifest: Vec<u32>,
}

impl FileRecords {
    /// The section of `records`, in any order.
    pub(super) fn build(mut records: Vec<FileRecord>, explicit: &ExplicitRecords) -> Checked<Self> {
        records.sort_unstable_by(|left, right| left.file_id.cmp(&right.file_id));
        let record = |file: &u32| &records[*file as usize];
        let mut by_manifest: Vec<u32> = (0..records.len() as u32).collect();
        let mut by_chunk = by_manifest.clone();
        by_chunk.retain(|file| record(file).recipe != Recipe::Whole);
        by_chunk.sort_unstable_by(|left, right| record(left).chunk_id.cmp(&record(right).chunk_id));
        by_manifest.sort_unstable_by_key(|file| (record(file).manifest_prefix, *file));
        Self::checked(records, by_chunk, by_manifest, explicit)
    }

    /// Each order is strict and goes over all it must: it lists each record
    /// once. A ChunkId names one record: never a whole record's FileId as
    /// well, whether the other is a file record's chunk or an explicit one.
    fn checked(
        records: Vec<FileRecord>,
        by_chunk: Vec<u32>,
        by_manifest: Vec<u32>,
        explicit: &ExplicitRecords,
    ) -> Checked<Self> {
        if records
            .windows(2)
            .any(|pair| pair[0].file_id >= pair[1].file_id)
        {
            return Err("pack file records are not strictly sorted");
        }
        let section = Self {
            fanout: fanout_of(records.iter().map(|file| &file.file_id)),
            records,
            by_chunk,
            by_manifest,
        };
        let chunk = |file: &u32| &section.records[*file as usize].chunk_id;
        if section
            .by_chunk
            .windows(2)
            .any(|pair| chunk(&pair[0]) >= chunk(&pair[1]))
        {
            return Err("pack chunk aliases are not strictly sorted");
        }
        let explicit_chunks = explicit.ids(kind_code(StoreObjectKind::ChunkRaw));
        let mut chunks = section.by_chunk.iter().map(chunk).chain(explicit_chunks);
        if chunks.any(|chunk| section.find_whole(chunk).is_some()) {
            return Err("a pack chunk alias is also a whole file record");
        }
        let place = |file: u32| (section.records[file as usize].manifest_prefix, file);
        if section
            .by_manifest
            .windows(2)
            .any(|pair| place(pair[0]) >= place(pair[1]))
        {
            return Err("pack manifest aliases are not sorted");
        }
        Ok(section)
    }

    pub(super) fn read(
        reader: &mut MetadataReader<'_>,
        blocks: &[BlockInfo],
        explicit: &ExplicitRecords,
    ) -> CasResult<Self> {
        let count = reader.count(MAX_PACK_ENTRIES.saturating_sub(explicit.len() as u64))?;
        let mut records = Vec::with_capacity(count.min(1 << 16));
        for _ in 0..count {
            records.push(FileRecord::read(reader, blocks)?);
        }
        let mut order = |length: usize| {
            (0..length)
                .map(|_| Ok(reader.varint(count.saturating_sub(1) as u64)? as u32))
                .collect::<CasResult<Vec<u32>>>()
        };
        let chunks = records.iter().filter(|file| file.recipe != Recipe::Whole);
        let (by_chunk, by_manifest) = (order(chunks.count())?, order(count)?);
        reader.checked(Self::checked(records, by_chunk, by_manifest, explicit))
    }

    pub(super) fn write(&self, metadata: &mut Vec<u8>) {
        put_varint(metadata, self.records.len() as u64);
        for record in &self.records {
            record.write(metadata);
        }
        for file in self.by_chunk.iter().chain(&self.by_manifest) {
            put_varint(metadata, u64::from(*file));
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.records.len()
    }

    pub(crate) fn find(&self, file_id: &[u8; 32]) -> Option<usize> {
        let near = fanned(&self.fanout, file_id);
        self.records[near.clone()]
            .binary_search_by(|record| record.file_id.cmp(file_id))
            .ok()
            .map(|found| near.start + found)
    }

    fn find_whole(&self, chunk_id: &[u8; 32]) -> Option<usize> {
        self.find(chunk_id)
            .filter(|file| self.records[*file].recipe == Recipe::Whole)
    }

    /// The record standing for the chunk `chunk_id`.
    pub(crate) fn find_chunk(&self, chunk_id: &[u8; 32]) -> Option<usize> {
        self.by_chunk
            .binary_search_by(|file| self.records[*file as usize].chunk_id.cmp(chunk_id))
            .ok()
            .map(|position| self.by_chunk[position] as usize)
            .or_else(|| self.find_whole(chunk_id))
    }

    /// The records whose manifest id starts like `manifest_id`; the caller
    /// recomputes each candidate's full id.
    pub(crate) fn manifest_candidates(
        &self,
        manifest_id: &[u8; 32],
    ) -> impl Iterator<Item = usize> + '_ {
        let prefix = prefix(manifest_id);
        let start = self
            .by_manifest
            .partition_point(|file| self.records[*file as usize].manifest_prefix < prefix);
        self.by_manifest[start..]
            .iter()
            .map(|file| *file as usize)
            .take_while(move |file| self.records[*file].manifest_prefix == prefix)
    }
}
