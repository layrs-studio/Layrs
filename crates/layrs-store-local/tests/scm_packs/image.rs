//! A pack image read by hand, never with the crate's own decoder: a defect of the
//! decoder must not hide in the tests that check it.
use super::*;

/// One block of a pack image: where its stored bytes start and how long they
/// are, stored and raw.
pub struct PackBlock {
    pub flags: u8,
    pub raw_len: usize,
    pub start: usize,
    pub stored_len: usize,
}

impl PackBlock {
    pub fn raw(&self, image: &[u8]) -> Vec<u8> {
        let stored = &image[self.start..self.start + self.stored_len];
        if self.flags & 1 != 0 {
            stored.to_vec()
        } else {
            zstd::bulk::decompress(stored, self.raw_len).unwrap()
        }
    }
}

/// One record of a pack image, from its metadata.
pub struct PackRecord {
    pub kind: u8,
    pub key: [u8; 32],
    pub block: usize,
    pub offset: usize,
}

pub fn varint(bytes: &[u8], cursor: &mut usize) -> usize {
    let mut value = 0_u64;
    let mut shift = 0;
    loop {
        let byte = bytes[*cursor];
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            return value as usize;
        }
    }
}

/// The metadata of a pack image, which its footer locates.
pub fn metadata(image: &[u8]) -> &[u8] {
    let footer = image.len() - 72;
    let at = |range: std::ops::Range<usize>| {
        u64::from_le_bytes(image[range].try_into().unwrap()) as usize
    };
    let (start, length) = (at(footer..footer + 8), at(footer + 8..footer + 16));
    &image[start..start + length]
}

/// The blocks and the records (file records as kind 10) of a pack image.
pub fn read_pack(image: &[u8]) -> (Vec<PackBlock>, Vec<PackRecord>) {
    let metadata = metadata(image);
    let mut cursor = 0;
    let mut blocks = Vec::new();
    let mut start = 12 + 5;
    for _ in 0..varint(metadata, &mut cursor) {
        let flags = metadata[cursor];
        cursor += 1;
        let raw_len = varint(metadata, &mut cursor);
        let stored_len = varint(metadata, &mut cursor);
        cursor += 32; // the raw hash
        blocks.push(PackBlock {
            flags,
            raw_len,
            start,
            stored_len,
        });
        // The stored checksum, then the next block's header.
        start += stored_len + 8 + 5;
    }
    let mut records = Vec::new();
    for _ in 0..varint(metadata, &mut cursor) {
        let kind = metadata[cursor];
        cursor += 1;
        let count = varint(metadata, &mut cursor);
        // History keys (Operations, StepObservations) are stored in 16 bytes,
        // the rest zero.
        let stored = if matches!(kind, 11 | 12) { 16 } else { 32 };
        let keys = &metadata[cursor..cursor + stored * count];
        cursor += stored * count;
        for stored_key in keys.chunks_exact(stored) {
            let mut key = [0_u8; 32];
            key[..stored].copy_from_slice(stored_key);
            let block = varint(metadata, &mut cursor);
            let offset = varint(metadata, &mut cursor);
            varint(metadata, &mut cursor);
            records.push(PackRecord {
                kind,
                key,
                block,
                offset,
            });
        }
    }
    // File records (kind 10): id, location, recipe (and its id unless
    // whole), length.
    for _ in 0..varint(metadata, &mut cursor) {
        let key: [u8; 32] = metadata[cursor..cursor + 32].try_into().unwrap();
        cursor += 32;
        let block = varint(metadata, &mut cursor);
        let offset = varint(metadata, &mut cursor);
        varint(metadata, &mut cursor);
        let recipe = metadata[cursor];
        cursor += 1;
        if recipe != 2 {
            cursor += 32;
        }
        cursor += 4;
        records.push(PackRecord {
            kind: 10,
            key,
            block,
            offset,
        });
    }
    (blocks, records)
}

/// The blocks of a pack image holding records of `kind` (only the one of `key`
/// when given), from its metadata.
pub fn record_blocks(image: &[u8], kind: u8, key: Option<&[u8; 32]>) -> BTreeSet<usize> {
    read_pack(image)
        .1
        .into_iter()
        .filter(|record| record.kind == kind && key.is_none_or(|key| record.key == *key))
        .map(|record| record.block)
        .collect()
}
