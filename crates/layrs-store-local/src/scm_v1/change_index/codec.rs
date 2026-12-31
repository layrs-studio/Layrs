//! The stored bytes of an index: its binding (root Tree and projection digest) in
//! the header, then the entries, with 32-byte FileIds, each path stored as the
//! length it shares with the previous path plus its own suffix, unsigned and
//! zigzag varints, and times as differences (modification from the previous
//! entry's, the others from the entry's own). `FLAG_BOUND` marks an entry
//! written without its FileId, length and executable bit, which come from the
//! bound projection. A blake3 trailer covers it all; a damaged index, or one in
//! another encoding, decodes to nothing (read as empty).
use super::super::varint::{Reader, put_signed, put_varint};
use super::stat::FINE_MARGIN_NANOS;
use super::*;

pub(super) const MAGIC: &[u8; 8] = b"LYRSIDX1";
const SCHEMA: &str = "layrs.change-index.v1";

const FLAG_EXECUTABLE: u8 = 0x01;
const FLAG_CREATED: u8 = 0x02;
const FLAG_INODE: u8 = 0x04;
const FLAG_CHANGED: u8 = 0x08;
const FLAG_MODE: u8 = 0x10;
const FLAG_NATIVE: u8 = 0x20;
/// The listed length is written: it differs from the content's.
const FLAG_STAT_LENGTH: u8 = 0x40;
const FLAG_BOUND: u8 = 0x80;

pub(super) fn encode(index: &ChangeIndex) -> Vec<u8> {
    let mut out = Vec::with_capacity(96 + index.entries.len() * 24);
    out.extend_from_slice(MAGIC);
    put_text(&mut out, SCHEMA);
    put_text(&mut out, index.worktree_id.as_str());
    out.extend_from_slice(&index.margin_nanos.to_le_bytes());
    match &index.binding {
        None => out.push(0),
        Some(binding) => {
            out.push(1);
            put_text(&mut out, binding.tree.as_str());
            out.extend_from_slice(&binding.digest);
        }
    }
    put_varint(&mut out, index.entries.len() as u64);
    let mut previous_path: &[u8] = &[];
    let mut previous_modified = 0;
    for (path, slot) in &index.entries {
        put_path(&mut out, path.as_bytes(), previous_path);
        previous_path = path.as_bytes();
        let (content, listing) = match slot {
            Slot::Known { entry, bound } => ((!bound).then_some(entry), Listing::of(entry)),
            Slot::Unresolved(listing) => (None, *listing),
        };
        let content_flags = content.map_or(FLAG_BOUND, |entry| {
            if entry.executable { FLAG_EXECUTABLE } else { 0 }
        });
        out.push(content_flags | listing_flags(&listing));
        if let Some(entry) = content {
            out.extend_from_slice(&entry.file_id.digest_bytes());
            put_varint(&mut out, entry.length);
        }
        put_listing(&mut out, &listing, previous_modified);
        previous_modified = listing.stat.modified;
    }
    let checksum = blake3::hash(&out);
    out.extend_from_slice(checksum.as_bytes());
    out
}

/// The index of `worktree_id` that `bytes` hold.
pub(super) fn decode(bytes: &[u8], worktree_id: &WorktreeId) -> Option<ChangeIndex> {
    let (body, checksum) = bytes.split_last_chunk::<32>()?;
    if blake3::hash(body).as_bytes() != checksum {
        return None;
    }
    let mut reader = Reader::new(body.strip_prefix(MAGIC)?);
    if reader.text()? != SCHEMA || reader.text()? != worktree_id.as_str() {
        return None;
    }
    let margin_nanos = i64::from_le_bytes(reader.array()?);
    if margin_nanos < FINE_MARGIN_NANOS {
        return None;
    }
    let binding = match reader.u8()? {
        0 => None,
        1 => Some(Binding {
            tree: TreeId::parse(reader.text()?).ok()?,
            digest: reader.array()?,
        }),
        _ => return None,
    };
    let count = usize::try_from(reader.varint()?).ok()?;
    let mut entries: Vec<(String, Slot)> = Vec::with_capacity(count.min(1 << 20));
    let mut path = Vec::new();
    let mut previous_modified = 0;
    for _ in 0..count {
        take_path(&mut reader, &mut path)?;
        let flags = reader.u8()?;
        let executable = flags & FLAG_EXECUTABLE != 0;
        let content = if flags & FLAG_BOUND == 0 {
            let digest = reader.array()?;
            Some((FileId::from_digest_bytes(&digest), reader.varint()?))
        } else if binding.is_some() && !executable {
            None
        } else {
            // The projection it is bound to gives its executable bit.
            return None;
        };
        let listing = take_listing(&mut reader, flags, previous_modified)?;
        previous_modified = listing.stat.modified;
        let slot = match content {
            None => Slot::Unresolved(listing),
            // One encoding per index: the listed length is there to differ.
            Some((_, length)) if listing.length == Some(length) => return None,
            Some((file_id, length)) => Slot::Known {
                entry: listing.entry_of(file_id, length, executable),
                bound: false,
            },
        };
        entries.push((std::str::from_utf8(&path).ok()?.to_owned(), slot));
    }
    (reader.remaining() == 0).then(|| ChangeIndex {
        entries: entries.into_iter().collect(),
        binding,
        margin_nanos,
        ..ChangeIndex::empty(worktree_id)
    })
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_varint(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn put_path(out: &mut Vec<u8>, path: &[u8], previous: &[u8]) {
    let shared = path
        .iter()
        .zip(previous)
        .take_while(|(left, right)| left == right)
        .count();
    put_varint(out, shared as u64);
    put_varint(out, (path.len() - shared) as u64);
    out.extend_from_slice(&path[shared..]);
}

/// Turns `path`, the previous one, into the next, which must be greater.
fn take_path(reader: &mut Reader<'_>, path: &mut Vec<u8>) -> Option<()> {
    let shared = usize::try_from(reader.varint()?).ok()?;
    let suffix = usize::try_from(reader.varint()?).ok()?;
    let suffix = reader.take(suffix)?;
    if suffix <= path.get(shared..)? {
        return None;
    }
    path.truncate(shared);
    path.extend_from_slice(suffix);
    Some(())
}

/// The flags of the fields `put_listing` writes.
fn listing_flags(listing: &Listing) -> u8 {
    let stat = &listing.stat;
    [
        (stat.created.is_some(), FLAG_CREATED),
        (stat.inode.is_some(), FLAG_INODE),
        (stat.changed.is_some(), FLAG_CHANGED),
        (stat.mode.is_some(), FLAG_MODE),
        (listing.native.is_some(), FLAG_NATIVE),
        (listing.length.is_some(), FLAG_STAT_LENGTH),
    ]
    .into_iter()
    .filter(|(present, _)| *present)
    .fold(0, |flags, (_, flag)| flags | flag)
}

fn put_listing(out: &mut Vec<u8>, listing: &Listing, previous_modified: i64) {
    let stat = &listing.stat;
    if let Some(length) = listing.length {
        put_varint(out, length);
    }
    put_signed(out, stat.modified.wrapping_sub(previous_modified));
    if let Some(created) = stat.created {
        put_signed(out, created.wrapping_sub(stat.modified));
    }
    if let Some(inode) = stat.inode {
        put_varint(out, inode);
    }
    if let Some(changed) = stat.changed {
        put_signed(out, changed.wrapping_sub(stat.modified));
    }
    if let Some(mode) = stat.mode {
        put_varint(out, u64::from(mode));
    }
    put_signed(out, listing.verified_at.wrapping_sub(stat.modified));
    if let Some(native) = listing.native {
        put_varint(out, native);
    }
}

fn take_listing(reader: &mut Reader<'_>, flags: u8, previous_modified: i64) -> Option<Listing> {
    let length = optional(flags & FLAG_STAT_LENGTH, || reader.varint())?;
    let modified = previous_modified.wrapping_add(reader.signed()?);
    let created = optional(flags & FLAG_CREATED, || reader.signed())?;
    let inode = optional(flags & FLAG_INODE, || reader.varint())?;
    let changed = optional(flags & FLAG_CHANGED, || reader.signed())?;
    let mode = optional(flags & FLAG_MODE, || u32::try_from(reader.varint()?).ok())?;
    let verified_at = modified.wrapping_add(reader.signed()?);
    let native = optional(flags & FLAG_NATIVE, || reader.varint())?;
    Some(Listing {
        length,
        stat: StatKey {
            length: 0,
            modified,
            created: created.map(|created| modified.wrapping_add(created)),
            inode,
            changed: changed.map(|changed| modified.wrapping_add(changed)),
            mode,
        },
        verified_at,
        native,
    })
}

/// The field a flag says is there: `None` when it does not read.
fn optional<T>(flag: u8, take: impl FnOnce() -> Option<T>) -> Option<Option<T>> {
    if flag == 0 {
        Some(None)
    } else {
        take().map(Some)
    }
}
