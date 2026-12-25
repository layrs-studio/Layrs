//! What names a record: the code of its kind, never renumbered, and 32 bytes.
//! These are the digest of an object, or the key of a history record, derived
//! from its id.
use super::*;

/// Kind code of a file record (1 to 9 are the `StoreObjectKind`s).
pub(crate) const FILE_KIND: u8 = 10;
/// Kind code of an Operation record.
pub(crate) const OPERATION_KIND: u8 = 11;
/// Kind code of a StepObservation record.
pub(crate) const OBSERVATION_KIND: u8 = 12;

/// Bytes of a history record's key: 128 bits, as an id names one record (every
/// read checks the decoded id), not content. A pack stores only these; the
/// rest of the key is zero.
pub(crate) const HISTORY_KEY_BYTES: usize = 16;

/// A history record's key: the first `HISTORY_KEY_BYTES` derived from its kind
/// and id, then zeros.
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

/// The bytes a pack stores of what names a record of kind `code`.
pub(super) fn stored_key_bytes(code: u8) -> usize {
    if is_history_code(code) {
        HISTORY_KEY_BYTES
    } else {
        32
    }
}

/// Whether `code` is a history record's kind.
pub(crate) fn is_history_code(code: u8) -> bool {
    code == OPERATION_KIND || code == OBSERVATION_KIND
}

#[inline]
pub(crate) fn kind_code(kind: StoreObjectKind) -> u8 {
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
pub(crate) fn kind_of_code(code: u8) -> Option<StoreObjectKind> {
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
pub(crate) fn raw_digest(object_id: &StoreObjectId) -> CasResult<[u8; 32]> {
    hex_digest(digest(object_id)?).ok_or_else(|| CasError::InvalidObjectId {
        kind: object_id.kind(),
        id: object_id.to_string(),
    })
}

/// An object's kind code and raw digest.
pub(crate) fn identity_of(object_id: &StoreObjectId) -> CasResult<Identity> {
    Ok((kind_code(object_id.kind()), raw_digest(object_id)?))
}

pub(crate) fn object_id_of(kind: StoreObjectKind, digest: &[u8; 32]) -> CasResult<StoreObjectId> {
    parse_object_id(kind, &digest_text(digest))
}

pub(crate) fn hex_digest(hex: &str) -> Option<[u8; 32]> {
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
    format!("blake3:{}", hex(digest))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(2 * bytes.len());
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// `fanout[b]`: how many of some sorted ids start with a byte below `b`.
pub(super) type Fanout = Box<[u32; 257]>;

pub(super) fn fanout_of<'a>(ids: impl Iterator<Item = &'a [u8; 32]>) -> Fanout {
    let mut fanout = Box::new([0_u32; 257]);
    for id in ids {
        fanout[usize::from(id[0]) + 1] += 1;
    }
    for byte in 1..257 {
        fanout[byte] += fanout[byte - 1];
    }
    fanout
}

/// Where the ids that start like `id` are.
pub(super) fn fanned(fanout: &Fanout, id: &[u8; 32]) -> std::ops::Range<usize> {
    let first = usize::from(id[0]);
    fanout[first] as usize..fanout[first + 1] as usize
}
