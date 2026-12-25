//! The blocks of a pack: their bytes, and their table in the metadata.
use super::metadata::MetadataReader;
use super::*;

/// Records up to this many bytes share blocks.
pub(crate) const BLOCK_TARGET: usize = 16 * 1024;
pub(crate) const MAX_PACK_BLOCKS: u64 = 4_000_000;
const ZSTD_LEVEL: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlockInfo {
    /// Where its stored bytes start in the pack.
    pub(crate) offset: u64,
    /// Below `raw_len`: a zstd frame; equal to it: the raw bytes.
    pub(super) stored_len: u32,
    pub(super) raw_len: u32,
    pub(super) raw_hash: [u8; 32],
    /// Whether one of its records is a Tree.
    pub(crate) holds_trees: bool,
}

impl BlockInfo {
    /// Where the next block starts.
    pub(super) fn end(&self) -> u64 {
        self.offset + u64::from(self.stored_len)
    }
}

pub(super) fn read_table(reader: &mut MetadataReader<'_>) -> CasResult<Vec<BlockInfo>> {
    let count = reader.count(MAX_PACK_BLOCKS)?;
    let mut blocks = Vec::with_capacity(count.min(1 << 16));
    let mut offset = HEADER_LEN;
    for _ in 0..count {
        let raw_len = reader.varint(MAX_TREE_RECORD_BYTES as u64)? as u32;
        let stored_len = reader.varint(u64::from(raw_len))? as u32;
        if stored_len == 0 {
            return Err(reader.refusal("pack block is empty"));
        }
        let block = BlockInfo {
            offset,
            stored_len,
            raw_len,
            raw_hash: reader.array()?,
            holds_trees: false,
        };
        offset = block.end();
        blocks.push(block);
    }
    Ok(blocks)
}

pub(super) fn write_table(blocks: &[BlockInfo], metadata: &mut Vec<u8>) {
    put_varint(metadata, blocks.len() as u64);
    for block in blocks {
        put_varint(metadata, u64::from(block.raw_len));
        put_varint(metadata, u64::from(block.stored_len));
        metadata.extend_from_slice(&block.raw_hash);
    }
}

/// Where a pack's bytes are: its file, or its whole image in memory (a small
/// pack registered inline in SQLite). The same validation applies to both.
#[derive(Clone, Copy)]
pub(crate) enum PackSource<'a> {
    File(&'a fs::File),
    Image(&'a [u8]),
}

impl PackSource<'_> {
    pub(super) fn len(&self, path: &Path) -> CasResult<u64> {
        match self {
            Self::File(file) => Ok(file
                .metadata()
                .map_err(|error| io_error("stat CAS pack", path, error))?
                .len()),
            Self::Image(image) => Ok(image.len() as u64),
        }
    }

    /// Fills `buffer`; a short read is corruption of a registered pack.
    pub(super) fn read_at(&self, path: &Path, offset: u64, buffer: &mut [u8]) -> CasResult<()> {
        match self {
            Self::File(file) => read_file_at(file, path, offset, buffer),
            Self::Image(image) => {
                let bytes = usize::try_from(offset)
                    .ok()
                    .and_then(|start| image.get(start..start.checked_add(buffer.len())?))
                    .ok_or_else(|| pack_corruption(path, "pack is truncated"))?;
                buffer.copy_from_slice(bytes);
                Ok(())
            }
        }
    }
}

fn read_file_at(file: &fs::File, path: &Path, offset: u64, buffer: &mut [u8]) -> CasResult<()> {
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
            Ok(0) => return Err(pack_corruption(path, "pack is truncated")),
            Ok(count) => done += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(io_error("read CAS pack", path, error)),
        }
    }
    Ok(())
}

/// Reads one block, decompressed and checked against its registered hash.
pub(crate) fn read_block(
    source: PackSource<'_>,
    path: &Path,
    index: &PackIndex,
    block: u32,
) -> CasResult<Vec<u8>> {
    let damaged = |reason: &str| pack_corruption(path, format!("pack block {block} {reason}"));
    let info = index
        .blocks
        .get(block as usize)
        .ok_or_else(|| damaged("does not exist"))?;
    let mut stored = vec![0_u8; info.stored_len as usize];
    source.read_at(path, info.offset, &mut stored)?;
    let raw = if info.stored_len < info.raw_len {
        zstd::bulk::decompress(&stored, info.raw_len as usize)
            .map_err(|error| damaged(&format!("does not decompress: {error}")))?
    } else {
        stored
    };
    if *blake3::hash(&raw).as_bytes() != info.raw_hash {
        return Err(damaged("differs from its registered hash"));
    }
    Ok(raw)
}

/// The body of the record at `location` in decompressed `block`.
pub(crate) fn record_body<'a>(
    block: &'a [u8],
    location: Location,
    path: &Path,
) -> CasResult<&'a [u8]> {
    let start = location.offset as usize;
    block
        .get(start..start + location.length as usize)
        .ok_or_else(|| pack_corruption(path, "pack record is outside its block"))
}

/// One block compressed (or kept raw), ready to append.
pub(crate) struct EncodedBlock {
    stored: Vec<u8>,
    raw_len: u32,
    raw_hash: blake3::Hash,
}

impl EncodedBlock {
    pub(crate) fn encode(raw: &[u8]) -> io::Result<Self> {
        let compressed = zstd::bulk::compress(raw, ZSTD_LEVEL)?;
        let stored = if compressed.len() < raw.len() {
            compressed
        } else {
            raw.to_vec()
        };
        Ok(Self {
            stored,
            raw_len: u32::try_from(raw.len()).map_err(io::Error::other)?,
            raw_hash: blake3::hash(raw),
        })
    }

    /// Writes the block at `offset`, where the pack ends so far.
    pub(super) fn append(self, out: &mut impl Write, offset: u64) -> io::Result<BlockInfo> {
        let stored_len = u32::try_from(self.stored.len()).map_err(io::Error::other)?;
        out.write_all(&self.stored)?;
        Ok(BlockInfo {
            offset,
            stored_len,
            raw_len: self.raw_len,
            raw_hash: self.raw_hash.into(),
            holds_trees: false,
        })
    }
}

/// Whether a record body gets a block of its own.
pub(crate) fn is_large(body_len: usize) -> bool {
    body_len > BLOCK_TARGET
}
