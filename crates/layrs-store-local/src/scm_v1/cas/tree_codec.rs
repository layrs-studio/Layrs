//! The binary codec of Tree records in a pack.
use super::super::varint::{Reader, put_varint};
use super::*;
use layrs_core::scm::{
    ConflictId, FileId, RepoPathComponent, SymlinkId, TombstoneId, TreeEntry, TreeEntryTarget,
    TreeId,
};

/// Target kinds of a binary Tree entry (the low three bits of its tag; bit
/// 3 is the executable flag, the others are zero).
const TREE_FILE: u8 = 0;
const TREE_TREE: u8 = 1;
const TREE_CONFLICT: u8 = 2;
const TREE_SYMLINK: u8 = 3;
const TREE_TOMBSTONE: u8 = 4;
const TREE_EXECUTABLE: u8 = 8;
/// The end of an encoded entry: the tag and the target's digest.
const TREE_TARGET_BYTES: usize = 1 + 32;
/// The smallest encoded entry: shared length, suffix length, one name byte
/// and the target.
const TREE_ENTRY_MIN: usize = 1 + 1 + 1 + TREE_TARGET_BYTES;
/// The longest valid entry name: 255 Unicode scalars of up to 4 bytes.
const TREE_NAME_MAX: usize = 255 * 4;
/// A Tree envelope's bytes beside its entries; an entry's beside its name and
/// target (40 with `"executable":false`, 39 with `true`); each target
/// spelling's bytes. Exact: the randomized test checks them against the
/// encoder.
const TREE_ENVELOPE_BYTES: u64 = 278;
const TREE_ENTRY_BYTES: u64 = 40;
fn tree_target_bytes(kind: u8) -> Option<u64> {
    Some(match kind {
        TREE_FILE | TREE_TREE => 98,
        TREE_CONFLICT => 106,
        TREE_SYMLINK => 104,
        TREE_TOMBSTONE => 108,
        _ => return None,
    })
}

/// A name's bytes once escaped as serde_json (and so JCS) writes it: `"`
/// and `\`, and `\b \t \n \f \r`, as two bytes; other control bytes as
/// `\u00XX`; everything else as is.
fn escaped_len(name: &[u8]) -> u64 {
    name.iter()
        .map(|byte| match byte {
            b'"' | b'\\' | 0x08 | 0x09 | 0x0a | 0x0c | 0x0d => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// The entries of a binary Tree body, read one at a time with one bounded
/// name buffer.
pub(super) struct TreeEntries<'a> {
    body: &'a [u8],
    reader: Reader<'a>,
    count: u64,
    name: Vec<u8>,
}

impl<'a> TreeEntries<'a> {
    /// `None` when the entry count does not read or is more than the body can
    /// hold.
    pub(super) fn new(body: &'a [u8]) -> Option<Self> {
        let mut reader = Reader::new(body);
        let count = reader.varint()?;
        (count <= (body.len() / TREE_ENTRY_MIN) as u64).then(|| Self {
            body,
            reader,
            count,
            name: Vec::with_capacity(64),
        })
    }

    /// The next entry as encoded, its name then in `name`. `None` when the
    /// bytes are not an entry: a shared prefix longer than the previous name,
    /// an empty suffix, a name past `TREE_NAME_MAX` bytes.
    pub(super) fn next(&mut self) -> Option<&'a [u8]> {
        let start = self.reader.position();
        let shared = usize::try_from(self.reader.varint()?).ok()?;
        let suffix = self.reader.bytes()?;
        // `shared` is within the previous name, so `TREE_NAME_MAX - shared`
        // cannot underflow, and nothing is added before it is bounded.
        if shared > self.name.len() || suffix.is_empty() || suffix.len() > TREE_NAME_MAX - shared {
            return None;
        }
        self.name.truncate(shared);
        self.name.extend_from_slice(suffix);
        self.reader.take(TREE_TARGET_BYTES)?;
        self.body.get(start..self.reader.position())
    }

    /// The name of the last entry read.
    pub(super) fn name(&self) -> &[u8] {
        &self.name
    }

    /// Where the next entry starts in the body.
    pub(super) fn position(&self) -> usize {
        self.reader.position()
    }
}

/// Walks a binary Tree record's entries: each one's name, tag and digest.
/// `None` when the body is not entries of that shape.
fn walk_tree_binary(
    body: &[u8],
    mut entry: impl FnMut(&[u8], u8, &[u8; 32]) -> Option<()>,
) -> Option<u64> {
    let mut entries = TreeEntries::new(body)?;
    for _ in 0..entries.count {
        let (_, [tag, digest @ ..]) = entries.next()?.split_last_chunk::<TREE_TARGET_BYTES>()?;
        entry(entries.name(), *tag, digest)?;
    }
    (entries.position() == body.len()).then_some(entries.count)
}

/// The canonical (JCS) envelope a binary Tree record decodes to, its exact
/// length: what budgets charge for it, and what decides whether it fits a
/// pack. `None` for a malformed body (an unknown tag among them).
pub(super) fn tree_binary_expanded_len(body: &[u8]) -> Option<u64> {
    let mut expanded = TREE_ENVELOPE_BYTES;
    let count = walk_tree_binary(body, |name, tag, _| {
        let entry = TREE_ENTRY_BYTES - u64::from(tag & TREE_EXECUTABLE != 0)
            + tree_target_bytes(tag & !TREE_EXECUTABLE)?
            + escaped_len(name);
        expanded = expanded.saturating_add(entry);
        Some(())
    })?;
    // The commas between entries.
    Some(expanded.saturating_add(count.saturating_sub(1)))
}

/// A Tree record's body. The record's id is its key; the body is the
/// entry count, then per entry the length its name shares with the previous
/// one, the rest of the name, a tag (target kind, executable bit) and the
/// target's 32-byte digest. Names are in the Tree's order (strictly increasing
/// bytes), so the encoding is one per Tree.
pub(super) fn encode_tree_binary(tree: &Tree) -> Vec<u8> {
    let entries = tree.entries();
    let mut out = Vec::with_capacity(4 + entries.len() * 40);
    put_varint(&mut out, entries.len() as u64);
    let mut previous: &[u8] = &[];
    for entry in entries {
        let name = entry.name().as_str().as_bytes();
        let shared = previous
            .iter()
            .zip(name)
            .take_while(|(left, right)| left == right)
            .count();
        put_varint(&mut out, shared as u64);
        put_varint(&mut out, (name.len() - shared) as u64);
        out.extend_from_slice(&name[shared..]);
        let (kind, digest) = match entry.target() {
            TreeEntryTarget::File { file_id } => (TREE_FILE, file_id.digest_bytes()),
            TreeEntryTarget::Tree { tree_id } => (TREE_TREE, tree_id.digest_bytes()),
            TreeEntryTarget::Conflict { conflict_id } => {
                (TREE_CONFLICT, conflict_id.digest_bytes())
            }
            TreeEntryTarget::Symlink { symlink_id } => (TREE_SYMLINK, symlink_id.digest_bytes()),
            TreeEntryTarget::Tombstone { tombstone_id } => {
                (TREE_TOMBSTONE, tombstone_id.digest_bytes())
            }
        };
        out.push(
            kind | if entry.executable() {
                TREE_EXECUTABLE
            } else {
                0
            },
        );
        out.extend_from_slice(&digest);
        previous = name;
    }
    out
}

/// Decodes a binary Tree record as `expected`: every entry valid, names
/// strictly increasing, the id the key names, and the body the one
/// encoding of that Tree (no padded varint, no shorter shared prefix, no
/// trailing byte).
pub(super) fn decode_tree_binary(
    expected: &StoreObjectId,
    body: &[u8],
) -> CasResult<CanonicalObject> {
    let bad = |reason: &str| corruption(expected, format!("binary Tree record: {reason}"));
    // Shape and size first, with one bounded buffer: no entry is built for a
    // body whose canonical form would not fit a pack (it belongs loose).
    let expanded = tree_binary_expanded_len(body).ok_or_else(|| bad("malformed entries"))?;
    if expanded > pack::MAX_TREE_RECORD_BYTES as u64 {
        return Err(bad("its canonical form exceeds the pack Tree limit"));
    }
    let mut entries: Vec<TreeEntry> = Vec::new();
    let mut previous: Vec<u8> = Vec::new();
    let mut failure: Option<CasError> = None;
    walk_tree_binary(body, |name, tag, digest| {
        let built = (|| {
            if !entries.is_empty() && name <= previous.as_slice() {
                return Err(bad("names are not strictly increasing"));
            }
            let target = match tag & !TREE_EXECUTABLE {
                TREE_FILE => TreeEntryTarget::file(FileId::from_digest_bytes(digest)),
                TREE_TREE => TreeEntryTarget::tree(TreeId::from_digest_bytes(digest)),
                TREE_CONFLICT => TreeEntryTarget::conflict(ConflictId::from_digest_bytes(digest)),
                TREE_SYMLINK => TreeEntryTarget::symlink(SymlinkId::from_digest_bytes(digest)),
                TREE_TOMBSTONE => {
                    TreeEntryTarget::tombstone(TombstoneId::from_digest_bytes(digest))
                }
                _ => return Err(bad("unknown entry tag")),
            };
            let text = String::from_utf8(name.to_vec()).map_err(|_| bad("name is not UTF-8"))?;
            let component = RepoPathComponent::parse(text)
                .map_err(|error| bad(&format!("invalid name: {error}")))?;
            entries.push(TreeEntry::new(
                component,
                target,
                tag & TREE_EXECUTABLE != 0,
            ));
            previous.clear();
            previous.extend_from_slice(name);
            Ok(())
        })();
        match built {
            Ok(()) => Some(()),
            Err(error) => {
                failure = Some(error);
                None
            }
        }
    })
    .ok_or_else(|| failure.take().unwrap_or_else(|| bad("malformed entries")))?;
    let tree = Tree::new(entries).map_err(|error| bad(&error.to_string()))?;
    let object = CanonicalObject::Tree(tree);
    require_id(expected, &object)?;
    let CanonicalObject::Tree(tree) = &object else {
        unreachable!("built as a Tree");
    };
    if encode_tree_binary(tree) != body {
        return Err(bad("not its canonical encoding"));
    }
    Ok(object)
}

/// The first and last entry names of a binary Tree record, as stored (an
/// ordering key only: `None` for a malformed body). Bounded like the
/// decoder: one name buffer, names of at most `TREE_NAME_MAX` bytes.
pub(super) fn tree_binary_bounds(body: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut first: Option<Vec<u8>> = None;
    let mut last: Vec<u8> = Vec::new();
    walk_tree_binary(body, |name, _, _| {
        if first.is_none() {
            first = Some(name.to_vec());
        }
        last.clear();
        last.extend_from_slice(name);
        Some(())
    })?;
    Some((first.unwrap_or_default(), last))
}

#[cfg(test)]
mod tests;
