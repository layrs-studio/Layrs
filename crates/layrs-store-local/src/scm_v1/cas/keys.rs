//! The keys of a registered pack: what lets a Store with an unreadable pack
//! still answer "absent" for the keys that pack never held.
//!
//! Written once, in the transaction that registers the pack (a pack that is
//! lost can no longer give them): a Golomb-Rice coded set of fingerprints of
//! every key the pack answers for, tagged by form: explicit records (kind and
//! id), file records' FileIds, their ChunkId and FileManifestId aliases, the
//! FileIds of the explicit manifests' section, and the Spaces with history. A
//! key it excludes is surely not in the pack; a key it may include stays an
//! error while the pack is unreadable (never absent, never present).
//!
//! The filter is decoded only for a pack the catalog found unreadable. Its
//! fingerprints are keyed by the pack's index digest, which its row is thereby
//! bound to.
use super::pack::{ExplicitRecords, FileRecord, ManifestFiles, Recipe};
use rusqlite::{Connection, OptionalExtension};
use std::io;

/// Tags of the keys a pack answers for (one byte before the 32-byte id).
pub(crate) const EXPLICIT_TAG: u8 = 0x10;
pub(crate) const CHUNK_ALIAS_TAG: u8 = 0x01;
pub(crate) const MANIFEST_ALIAS_TAG: u8 = 0x02;
pub(crate) const FILEID_SECTION_TAG: u8 = 0x03;
pub(crate) const FILE_RECORD_TAG: u8 = 0x04;
/// A Space with history records in the pack: a Space query beside an unreadable
/// pack that may hold one fails closed.
pub(crate) const SPACE_HISTORY_TAG: u8 = 0x05;

/// The Rice parameter: about 21.5 bits per key, one false "may include" in
/// about a million keys asked.
const RICE_BITS: u32 = 20;

pub(crate) type Key = [u8; 33];

pub(crate) fn key(tag: u8, id: &[u8; 32]) -> Key {
    let mut key = [0_u8; 33];
    key[0] = tag;
    key[1..].copy_from_slice(id);
    key
}

/// The key of a Space with history in a pack.
pub(crate) fn space_history_key(space: &str) -> Key {
    key(
        SPACE_HISTORY_TAG,
        &blake3::derive_key("layrs history space v1", space.as_bytes()),
    )
}

/// An explicit record's key: its kind code in the tag.
pub(crate) fn explicit_key(kind_code: u8, id: &[u8; 32]) -> Key {
    key(EXPLICIT_TAG.wrapping_add(kind_code), id)
}

/// Every key a pack answers for: its explicit records (kind code and id), the
/// Spaces its history names, its file records with their manifests' ids, and
/// the FileIds of its explicit manifests.
pub(super) fn keys_of<'a>(
    explicit: &ExplicitRecords,
    spaces: &[String],
    files: impl Iterator<Item = (&'a FileRecord, &'a [u8; 32])>,
    manifests: &ManifestFiles,
) -> Vec<Key> {
    let explicit = explicit.identities();
    let mut keys: Vec<Key> = explicit.map(|(code, id)| explicit_key(code, id)).collect();
    keys.extend(spaces.iter().map(|space| space_history_key(space)));
    for (file, manifest_id) in files {
        keys.push(key(FILE_RECORD_TAG, &file.file_id));
        // A whole record's chunk is named by its FileId: the record key
        // answers for it.
        if file.recipe != Recipe::Whole {
            keys.push(key(CHUNK_ALIAS_TAG, &file.chunk_id));
        }
        keys.push(key(MANIFEST_ALIAS_TAG, manifest_id));
    }
    let manifests = manifests.iter();
    keys.extend(manifests.map(|entry| key(FILEID_SECTION_TAG, &entry.file_id)));
    keys
}

/// The keys row of one pack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackKeys {
    key_count: u64,
    filter: Vec<u8>,
}

impl PackKeys {
    /// From every key the pack of index digest `pack` answers for (duplicates
    /// allowed).
    pub(super) fn build(mut keys: Vec<Key>, pack: &[u8; 32]) -> io::Result<Self> {
        keys.sort_unstable();
        keys.dedup();
        let range = range(keys.len() as u64)?;
        let mut values: Vec<u64> = keys
            .iter()
            .map(|key| fingerprint(pack, key, range))
            .collect();
        values.sort_unstable();
        let built = Self {
            key_count: keys.len() as u64,
            filter: encode(&values),
        };
        // Never a false "absent": the row decodes to every key's
        // fingerprint before it is written.
        if built.decode(pack)?.values != values {
            return Err(io::Error::other("pack keys filter misses a key"));
        }
        Ok(built)
    }

    /// The row's checksum, bound to the pack's registered index digest.
    fn checksum(&self, pack: &[u8; 32]) -> [u8; 16] {
        let mut hasher = blake3::Hasher::new_derive_key("layrs pack keys row v1");
        hasher.update(pack);
        hasher.update(&self.key_count.to_le_bytes());
        hasher.update(&self.filter);
        let mut checksum = [0_u8; 16];
        checksum.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
        checksum
    }

    /// Inserts this pack's keys row in the transaction registering pack
    /// `seq` under the index digest `pack`.
    pub(crate) fn insert(
        &self,
        connection: &Connection,
        seq: i64,
        pack: &[u8; 32],
    ) -> rusqlite::Result<()> {
        connection.execute(
            "INSERT INTO cas_pack_keys(pack_seq,key_count,filter,checksum) VALUES(?1,?2,?3,?4)",
            rusqlite::params![
                seq,
                i64::try_from(self.key_count).unwrap_or(i64::MAX),
                &self.filter,
                &self.checksum(pack)[..],
            ],
        )?;
        Ok(())
    }

    /// The keys row of pack `seq`, whose registered index digest is `pack`:
    /// `None` when it is missing, an error when it is damaged or another
    /// pack's.
    pub(super) fn read(
        connection: &Connection,
        seq: i64,
        pack: &[u8; 32],
    ) -> rusqlite::Result<Option<io::Result<Self>>> {
        let stored: Option<(i64, Vec<u8>, Vec<u8>)> = connection
            .prepare_cached(
                "SELECT key_count,filter,checksum FROM cas_pack_keys WHERE pack_seq=?1",
            )?
            .query_row([seq], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()?;
        Ok(stored.map(|(key_count, filter, checksum)| {
            let row = Self {
                key_count: u64::try_from(key_count).map_err(io::Error::other)?,
                filter,
            };
            if row.checksum(pack)[..] != checksum {
                return Err(io::Error::other("keys row checksum differs"));
            }
            Ok(row)
        }))
    }

    /// The filter, decoded for lookups in the pack of index digest `pack`.
    pub(super) fn decode(&self, pack: &[u8; 32]) -> io::Result<KeyFilter> {
        let range = range(self.key_count)?;
        let values = decode(&self.filter, self.key_count)?;
        if values.last().is_some_and(|last| *last >= range) {
            return Err(io::Error::other("pack keys filter value out of range"));
        }
        Ok(KeyFilter {
            pack: *pack,
            range,
            values,
        })
    }
}

/// A decoded filter: sorted fingerprints.
#[derive(Debug, Clone)]
pub(crate) struct KeyFilter {
    pack: [u8; 32],
    range: u64,
    values: Vec<u64>,
}

impl KeyFilter {
    /// Whether the pack may hold `key`; `false` is exact.
    pub(crate) fn may_contain(&self, key: &Key) -> bool {
        !self.values.is_empty()
            && self
                .values
                .binary_search(&fingerprint(&self.pack, key, self.range))
                .is_ok()
    }
}

/// Fingerprints of `count` keys are below this.
fn range(count: u64) -> io::Result<u64> {
    count
        .checked_mul(1 << RICE_BITS)
        .ok_or_else(|| io::Error::other("pack keys filter range overflows"))
}

fn fingerprint(pack: &[u8; 32], key: &Key, range: u64) -> u64 {
    let hash = blake3::keyed_hash(pack, key);
    let mut word = [0_u8; 8];
    word.copy_from_slice(&hash.as_bytes()[..8]);
    ((u128::from(u64::from_le_bytes(word)) * u128::from(range)) >> 64) as u64
}

/// The coded set of sorted fingerprints.
fn encode(values: &[u64]) -> Vec<u8> {
    let mut bits = BitWriter::default();
    let mut previous = 0_u64;
    for &value in values {
        let delta = value - previous;
        previous = value;
        for _ in 0..delta >> RICE_BITS {
            bits.push(true);
        }
        bits.push(false);
        for bit in (0..RICE_BITS).rev() {
            bits.push((delta >> bit) & 1 == 1);
        }
    }
    bits.bytes
}

fn decode(bytes: &[u8], count: u64) -> io::Result<Vec<u64>> {
    let invalid = || io::Error::other("pack keys filter is malformed");
    // Each value takes at least `RICE_BITS + 1` bits.
    if count > (bytes.len() as u64 * 8) / u64::from(RICE_BITS + 1) {
        return Err(invalid());
    }
    let mut reader = BitReader { bytes, at: 0 };
    let mut values = Vec::with_capacity(count as usize);
    let mut previous = 0_u64;
    for _ in 0..count {
        let mut quotient = 0_u64;
        while reader.next().ok_or_else(invalid)? {
            quotient += 1;
        }
        let mut remainder = 0_u64;
        for _ in 0..RICE_BITS {
            remainder = (remainder << 1) | u64::from(reader.next().ok_or_else(invalid)?);
        }
        let delta = quotient
            .checked_mul(1 << RICE_BITS)
            .and_then(|high| high.checked_add(remainder))
            .ok_or_else(invalid)?;
        previous = previous.checked_add(delta).ok_or_else(invalid)?;
        values.push(previous);
    }
    // Only zero padding after the last value, within one byte.
    if bytes.len() * 8 - reader.at >= 8 || (reader.at..bytes.len() * 8).any(|at| bit(bytes, at)) {
        return Err(invalid());
    }
    Ok(values)
}

fn bit(bytes: &[u8], at: usize) -> bool {
    bytes[at / 8] & (0x80 >> (at % 8)) != 0
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    len: usize,
}

impl BitWriter {
    fn push(&mut self, value: bool) {
        if self.len % 8 == 0 {
            self.bytes.push(0);
        }
        if value {
            let last = self.bytes.len() - 1;
            self.bytes[last] |= 0x80 >> (self.len % 8);
        }
        self.len += 1;
    }
}

struct BitReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl BitReader<'_> {
    fn next(&mut self) -> Option<bool> {
        if self.at >= self.bytes.len() * 8 {
            return None;
        }
        let value = bit(self.bytes, self.at);
        self.at += 1;
        Some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACK: [u8; 32] = [7; 32];

    fn id(n: u32) -> [u8; 32] {
        *blake3::hash(&n.to_le_bytes()).as_bytes()
    }

    fn sample(n: u32) -> (Vec<[u8; 32]>, PackKeys) {
        let ids: Vec<[u8; 32]> = (0..n).map(id).collect();
        let keys = ids.iter().map(|id| explicit_key(1, id)).collect();
        (ids, PackKeys::build(keys, &PACK).unwrap())
    }

    #[test]
    fn every_key_is_found_and_others_almost_never() {
        let (ids, built) = sample(20_000);
        let filter = built.decode(&PACK).unwrap();
        assert!(
            ids.iter()
                .all(|id| filter.may_contain(&explicit_key(1, id)))
        );
        // Same ids in another form are other keys.
        let others = (20_000..120_000)
            .map(|n| explicit_key(1, &id(n)))
            .chain(ids.iter().map(|id| key(FILE_RECORD_TAG, id)))
            .filter(|key| filter.may_contain(key))
            .count();
        assert!(others <= 2, "{others} false positives");
        // About 21.5 bits per key.
        let bits = built.filter.len() as f64 * 8.0 / 20_000.0;
        assert!((20.0..23.5).contains(&bits), "{bits} bits per key");
    }

    #[test]
    fn the_encoding_is_deterministic_and_bound_to_the_pack() {
        let (_, first) = sample(300);
        let (_, again) = sample(300);
        assert_eq!(first, again);
        assert_ne!(first.checksum(&PACK), first.checksum(&[8; 32]));
    }

    #[test]
    fn an_empty_pack_excludes_everything() {
        let built = PackKeys::build(Vec::new(), &PACK).unwrap();
        assert!(built.filter.is_empty());
        assert!(!built.decode(&PACK).unwrap().may_contain(&key(1, &id(1))));
    }

    #[test]
    fn a_malformed_filter_is_refused_not_read_as_absence() {
        let (_, built) = sample(1_000);
        let mut truncated = built.clone();
        truncated.filter.truncate(built.filter.len() / 2);
        assert!(truncated.decode(&PACK).is_err());
        let mut padded = built;
        padded.filter.push(0);
        assert!(padded.decode(&PACK).is_err());
    }
}
