//! The metadata of a pack as its reader meets it: untrusted bytes.
use super::*;

/// The most bytes the metadata of a pack takes.
pub(super) const MAX_METADATA_BYTES: u64 = 512 * 1024 * 1024;

/// A section, or why it is none: its reader refuses the pack, and its writer
/// does not seal it.
pub(super) type Checked<T> = Result<T, &'static str>;

pub(super) struct MetadataReader<'a> {
    reader: Reader<'a>,
    path: &'a Path,
}

impl<'a> MetadataReader<'a> {
    pub(super) fn new(path: &'a Path, metadata: &'a [u8]) -> Self {
        Self {
            reader: Reader::new(metadata),
            path,
        }
    }

    pub(super) fn refusal(&self, reason: &str) -> CasError {
        pack_corruption(self.path, reason)
    }

    pub(super) fn checked<T>(&self, section: Checked<T>) -> CasResult<T> {
        section.map_err(|reason| self.refusal(reason))
    }

    pub(super) fn take(&mut self, length: usize) -> CasResult<&'a [u8]> {
        self.reader
            .take(length)
            .ok_or_else(|| pack_corruption(self.path, "pack metadata is truncated"))
    }

    pub(super) fn u8(&mut self) -> CasResult<u8> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn array<const N: usize>(&mut self) -> CasResult<[u8; N]> {
        let mut bytes = [0_u8; N];
        bytes.copy_from_slice(self.take(N)?);
        Ok(bytes)
    }

    /// A value of at most `max`.
    #[inline]
    pub(super) fn varint(&mut self, max: u64) -> CasResult<u64> {
        self.reader
            .varint()
            .filter(|value| *value <= max)
            .ok_or_else(|| pack_corruption(self.path, "pack metadata value is out of bounds"))
    }

    pub(super) fn count(&mut self, max: u64) -> CasResult<usize> {
        Ok(self.varint(max)? as usize)
    }

    /// The place of a record of at most `max_length` bytes, inside its block.
    pub(super) fn location(
        &mut self,
        blocks: &[BlockInfo],
        max_length: usize,
    ) -> CasResult<Location> {
        let block = self.varint(u64::from(u32::MAX))? as u32;
        let offset = self.varint(u64::from(u32::MAX))? as u32;
        let length = self.varint(max_length as u64)? as u32;
        let info = blocks
            .get(block as usize)
            .ok_or_else(|| self.refusal("pack index entry names no block"))?;
        if u64::from(offset) + u64::from(length) > u64::from(info.raw_len) {
            return Err(self.refusal("pack index entry is outside its block"));
        }
        Ok(Location {
            block,
            offset,
            length,
        })
    }

    /// Every section was read, and nothing follows them.
    pub(super) fn finish(self) -> CasResult<()> {
        if self.reader.remaining() == 0 {
            Ok(())
        } else {
            Err(self.refusal("pack metadata has trailing bytes"))
        }
    }
}

pub(super) fn write_location(metadata: &mut Vec<u8>, location: Location) {
    put_varint(metadata, u64::from(location.block));
    put_varint(metadata, u64::from(location.offset));
    put_varint(metadata, u64::from(location.length));
}
