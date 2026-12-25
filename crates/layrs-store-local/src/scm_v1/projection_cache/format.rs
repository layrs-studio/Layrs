//! A projection as bytes: the value of one root Tree.
//!
//! In order:
//!
//! 1. `LYRSPRJ1`, which names this encoding.
//! 2. The binding: the root Tree id, then the projection's own Tree id (as
//!    `projection_tree_id` computes it; it differs from the root only when
//!    the root holds what a checkout cannot represent, such as Tombstones).
//! 3. The packs its entries name: their count, then each one's 32-byte
//!    registered digest.
//! 4. The form: complete (0) or delta (1).
//! 5. A complete projection: its entries, sorted by path.
//!    Each holds its path as the byte count it shares with the previous path
//!    plus its own suffix (varints), a kind byte, and then:
//!  - a File (plain or executable) its Store holds as a file record of a large
//!      pack: that pack's position in the table and the record's ordinal
//!      (varints; `FileRefs`). The record gives the FileId and length exactly,
//!      and a pack no longer registered leaves the value unreadable (removed,
//!      then read from the Store again);
//!  - any other File: the 32-byte FileId digest and the length (varint);
//!  - a symlink: its target.
//!
//!  A delta: the root Tree of the complete projection it applies to and that
//! file's own checksum (so it applies to those exact bytes only), then the
//! paths it removes or sets, sorted, encoded as entries where a removed path
//! has kind 0. Successive projections differ by a few paths: each is a few
//! bytes, not another copy of every FileId.
//! 6. The blake3 checksum of everything before it.
use super::*;
use crate::scm_v1::varint::{Reader, put_varint};
use layrs_core::scm::FileId;
use std::cell::Cell;
use std::ops::Range;

const MAGIC: &[u8; 8] = b"LYRSPRJ1";
const CHECKSUM_LEN: usize = 32;
const KIND_FILE: u8 = 1;
const KIND_SYMLINK: u8 = 2;
const KIND_EXECUTABLE: u8 = 3;
/// A File named by a file record (`FileRefs`).
const KIND_FILE_REF: u8 = 4;
const KIND_EXECUTABLE_REF: u8 = 5;
/// Packs one value may name.
const MAX_PACKS: usize = 1024;
/// In a delta: the path is absent from the result.
const KIND_REMOVED: u8 = 0;
const FORM_COMPLETE: u8 = 0;
const FORM_DELTA: u8 = 1;

/// Exact positions naming Files in the Store (its large packs' file
/// records), so a projection holds a few bytes per File instead of its
/// 32-byte FileId. Without them, values that use positions are not read
/// (`load` answers `None` and keeps them).
pub trait FileRefs: Sync {
    /// A position naming `file_id` (whose length is `length`), if any.
    fn reference(&self, file_id: &FileId, length: u64) -> Option<([u8; 32], u32)>;
    /// The FileId and length a position names, while its pack is registered.
    fn resolve(&self, pack: &[u8; 32], ordinal: u32) -> Option<(FileId, u64)>;
}

/// How a value is decoded: with the Store's positions, if any, and whether
/// it needed them without having them.
pub(super) struct Decoding<'a> {
    refs: Option<&'a dyn FileRefs>,
    needs_refs: Cell<bool>,
}

impl<'a> Decoding<'a> {
    pub(super) fn new(refs: Option<&'a dyn FileRefs>) -> Self {
        Self {
            refs,
            needs_refs: Cell::new(false),
        }
    }

    pub(super) fn lacked_refs(&self) -> bool {
        self.needs_refs.get()
    }
}

/// A path and what it holds; `None` when a delta removes it.
pub(super) type Change = (String, Option<CheckoutProjectionContent>);
pub(super) type ChangeRef<'a> = (&'a str, Option<&'a CheckoutProjectionContent>);

pub(super) enum Form {
    Complete(Vec<CheckoutProjectionEntry>),
    Delta {
        base_root: TreeId,
        base_checksum: [u8; 32],
        /// Sorted by path.
        changes: Vec<Change>,
    },
}

pub(super) struct Parsed {
    pub(super) projection_tree: TreeId,
    pub(super) form: Form,
    pub(super) checksum: [u8; 32],
}

/// The value `bytes` are, bound to `root_tree`, once its checksum holds.
pub(super) fn verify(bytes: &[u8], root_tree: &TreeId, decoding: &Decoding<'_>) -> Option<Parsed> {
    let (body, trailer) = bytes.split_at(bytes.len().checked_sub(CHECKSUM_LEN)?);
    let checksum = {
        let _span = crate::perf::span("projection_cache.checksum");
        *blake3::hash(body).as_bytes()
    };
    if checksum != trailer {
        return None;
    }
    parse(bytes, root_tree, checksum, decoding)
}

/// `verify` of bytes whose `checksum` is known to hold.
pub(super) fn parse(
    bytes: &[u8],
    root_tree: &TreeId,
    checksum: [u8; 32],
    decoding: &Decoding<'_>,
) -> Option<Parsed> {
    let _span = crate::perf::span("projection_cache.parse");
    let mut reader = Reader::new(&bytes[..bytes.len() - CHECKSUM_LEN]);
    if reader.take(MAGIC.len())? != MAGIC || read_string(&mut reader)? != root_tree.as_str() {
        return None;
    }
    let projection_tree = TreeId::parse(read_string(&mut reader)?).ok()?;
    let pack_count = usize::try_from(read_u32(&mut reader)?).ok()?;
    if pack_count > MAX_PACKS {
        return None;
    }
    let packs = (0..pack_count)
        .map(|_| reader.array())
        .collect::<Option<Vec<[u8; 32]>>>()?;
    let form = match reader.u8()? {
        FORM_COMPLETE => {
            let entries = read_entries(&mut reader, false, &packs, decoding)?.into_iter();
            let entry = |(path, content): Change| {
                content.map(|content| CheckoutProjectionEntry { path, content })
            };
            Form::Complete(entries.map(entry).collect::<Option<Vec<_>>>()?)
        }
        FORM_DELTA => Form::Delta {
            base_root: TreeId::parse(read_string(&mut reader)?).ok()?,
            base_checksum: reader.array()?,
            changes: read_entries(&mut reader, true, &packs, decoding)?,
        },
        _ => return None,
    };
    (reader.remaining() == 0).then_some(Parsed {
        projection_tree,
        form,
        checksum,
    })
}

/// Sorted, prefix-shared entries; `removals` admits kind 0 (`None`). Read
/// in two passes: the bytes in order, then the paths and contents built, on a
/// few threads for a large value.
fn read_entries(
    reader: &mut Reader<'_>,
    removals: bool,
    packs: &[[u8; 32]],
    decoding: &Decoding<'_>,
) -> Option<Vec<Change>> {
    let raw = RawEntries::read(reader, removals, packs, decoding)?;
    let _span = crate::perf::span("projection_cache.build");
    raw.build(decoding.refs)
}

/// Entries as they were read, before their paths and contents are built.
struct RawEntries<'a> {
    /// Every path's bytes, one after another.
    paths: Vec<u8>,
    entries: Vec<(Range<usize>, RawContent<'a>)>,
}

enum RawContent<'a> {
    File {
        digest: [u8; 32],
        byte_length: u64,
        executable: bool,
    },
    Record {
        pack: [u8; 32],
        ordinal: u32,
        executable: bool,
    },
    Symlink(&'a str),
    Removed,
}

impl<'a> RawEntries<'a> {
    /// Each path is rebuilt from the previous one, and must follow it.
    fn read(
        reader: &mut Reader<'a>,
        removals: bool,
        packs: &[[u8; 32]],
        decoding: &Decoding<'_>,
    ) -> Option<Self> {
        let _span = crate::perf::span("projection_cache.read_raw");
        let count = usize::try_from(read_u32(reader)?).ok()?;
        if count > MAX_ENTRIES {
            return None;
        }
        let mut paths: Vec<u8> = Vec::new();
        let mut entries = Vec::with_capacity(count);
        let mut previous: Vec<u8> = Vec::new();
        for index in 0..count {
            let shared = usize::try_from(reader.varint()?).ok()?;
            let suffix = usize::try_from(reader.varint()?).ok()?;
            let replaced = previous.get(shared..)?;
            let tail = reader.take(suffix)?;
            if index > 0 && tail <= replaced {
                return None;
            }
            previous.truncate(shared);
            previous.extend_from_slice(tail);
            let at = paths.len();
            paths.extend_from_slice(&previous);
            let content = RawContent::read(reader, removals, packs, decoding)?;
            entries.push((at..paths.len(), content));
        }
        Some(Self { paths, entries })
    }

    fn build(&self, refs: Option<&dyn FileRefs>) -> Option<Vec<Change>> {
        const PER_THREAD: usize = 16_384;
        let count = self.entries.len();
        let threads = crate::parallelism()
            .clamp(1, 8)
            .min(count.div_ceil(PER_THREAD));
        let build = |(path, content): &(Range<usize>, RawContent<'_>)| {
            let path = std::str::from_utf8(&self.paths[path.clone()]).ok()?;
            Some((path.to_owned(), content.build(refs)?))
        };
        if threads <= 1 {
            return self.entries.iter().map(build).collect();
        }
        let parts: Vec<Option<Vec<_>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .entries
                .chunks(count.div_ceil(threads))
                .map(|part| scope.spawn(move || part.iter().map(build).collect()))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().ok().flatten())
                .collect()
        });
        let mut entries = Vec::with_capacity(count);
        for part in parts {
            entries.extend(part?);
        }
        Some(entries)
    }
}

impl<'a> RawContent<'a> {
    fn read(
        reader: &mut Reader<'a>,
        removals: bool,
        packs: &[[u8; 32]],
        decoding: &Decoding<'_>,
    ) -> Option<Self> {
        Some(match reader.u8()? {
            kind @ (KIND_FILE | KIND_EXECUTABLE) => Self::File {
                digest: reader.array()?,
                byte_length: reader.varint()?,
                executable: kind == KIND_EXECUTABLE,
            },
            kind @ (KIND_FILE_REF | KIND_EXECUTABLE_REF) => {
                let pack = *packs.get(usize::try_from(reader.varint()?).ok()?)?;
                let ordinal = u32::try_from(reader.varint()?).ok()?;
                if decoding.refs.is_none() {
                    decoding.needs_refs.set(true);
                    return None;
                }
                Self::Record {
                    pack,
                    ordinal,
                    executable: kind == KIND_EXECUTABLE_REF,
                }
            }
            KIND_SYMLINK => Self::Symlink(read_string(reader)?),
            KIND_REMOVED if removals => Self::Removed,
            _ => return None,
        })
    }

    /// The content, `Some(None)` for a removal; `None` when a position names no
    /// registered record.
    fn build(&self, refs: Option<&dyn FileRefs>) -> Option<Option<CheckoutProjectionContent>> {
        let (file_id, byte_length, executable) = match *self {
            Self::File {
                ref digest,
                byte_length,
                executable,
            } => (FileId::from_digest_bytes(digest), byte_length, executable),
            Self::Record {
                ref pack,
                ordinal,
                executable,
            } => {
                let (file_id, byte_length) = refs?.resolve(pack, ordinal)?;
                (file_id, byte_length, executable)
            }
            Self::Symlink(target) => {
                let target = target.to_owned();
                return Some(Some(CheckoutProjectionContent::Symlink { target }));
            }
            Self::Removed => return Some(None),
        };
        Some(Some(CheckoutProjectionContent::File {
            file_id,
            byte_length,
            executable,
        }))
    }
}

/// The value of `root_tree`: complete, or the `delta` that turns the complete
/// projection of a root and checksum into `entries`. And whether it names
/// Files by position.
pub(super) fn encode(
    root_tree: &TreeId,
    projection_tree: &TreeId,
    entries: &[CheckoutProjectionEntry],
    delta: Option<(&TreeId, &[u8; 32], &[ChangeRef<'_>])>,
    refs: Option<&dyn FileRefs>,
) -> (Vec<u8>, bool) {
    let mut form = EntryWriter {
        bytes: Vec::with_capacity(16 + delta.map_or(entries.len(), |(.., c)| c.len()) * 16),
        packs: Vec::new(),
        refs,
    };
    match delta {
        Some((base_root, base_checksum, changes)) => {
            form.bytes.push(FORM_DELTA);
            put_string(&mut form.bytes, base_root.as_str());
            form.bytes.extend_from_slice(base_checksum);
            form.put_all(changes.iter().copied());
        }
        None => {
            form.bytes.push(FORM_COMPLETE);
            let entries = entries.iter();
            form.put_all(entries.map(|entry| (entry.path.as_str(), Some(&entry.content))));
        }
    }
    let EntryWriter { bytes, packs, .. } = form;
    let mut value = Vec::with_capacity(200 + packs.len() * 32 + bytes.len());
    value.extend_from_slice(MAGIC);
    put_string(&mut value, root_tree.as_str());
    put_string(&mut value, projection_tree.as_str());
    value.extend_from_slice(&(packs.len() as u32).to_le_bytes());
    value.extend(packs.iter().flatten());
    value.extend_from_slice(&bytes);
    let checksum = blake3::hash(&value);
    value.extend_from_slice(checksum.as_bytes());
    (value, !packs.is_empty())
}

/// Writes entries, and gathers the packs they name.
struct EntryWriter<'a> {
    bytes: Vec<u8>,
    packs: Vec<[u8; 32]>,
    refs: Option<&'a dyn FileRefs>,
}

impl EntryWriter<'_> {
    fn put_all<'e>(&mut self, entries: impl ExactSizeIterator<Item = ChangeRef<'e>>) {
        let count = entries.len() as u32;
        self.bytes.extend_from_slice(&count.to_le_bytes());
        let mut previous: &[u8] = &[];
        for (path, content) in entries {
            let path = path.as_bytes();
            let shared = path.iter().zip(previous).take_while(|(a, b)| a == b);
            let shared = shared.count();
            put_varint(&mut self.bytes, shared as u64);
            put_varint(&mut self.bytes, (path.len() - shared) as u64);
            self.bytes.extend_from_slice(&path[shared..]);
            previous = path;
            self.put_content(content);
        }
    }

    fn put_content(&mut self, content: Option<&CheckoutProjectionContent>) {
        match content {
            Some(CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            }) => match self.position(file_id, *byte_length) {
                Some((pack, ordinal)) => {
                    let kinds = [KIND_FILE_REF, KIND_EXECUTABLE_REF];
                    self.bytes.push(kinds[usize::from(*executable)]);
                    put_varint(&mut self.bytes, pack as u64);
                    put_varint(&mut self.bytes, u64::from(ordinal));
                }
                None => {
                    let kinds = [KIND_FILE, KIND_EXECUTABLE];
                    self.bytes.push(kinds[usize::from(*executable)]);
                    self.bytes.extend_from_slice(&file_id.digest_bytes());
                    put_varint(&mut self.bytes, *byte_length);
                }
            },
            Some(CheckoutProjectionContent::Symlink { target }) => {
                self.bytes.push(KIND_SYMLINK);
                put_string(&mut self.bytes, target);
            }
            None => self.bytes.push(KIND_REMOVED),
        }
    }

    /// The position of a File in the Store: its pack among `packs`, and its
    /// record there.
    fn position(&mut self, file_id: &FileId, byte_length: u64) -> Option<(usize, u32)> {
        let (pack, ordinal) = self.refs?.reference(file_id, byte_length)?;
        let known = self.packs.iter().position(|known| *known == pack);
        if known.is_none() && self.packs.len() == MAX_PACKS {
            return None;
        }
        let at = known.unwrap_or_else(|| {
            self.packs.push(pack);
            self.packs.len() - 1
        });
        Some((at, ordinal))
    }
}

/// `base` with every change applied (both sorted by path); a removal of an
/// absent path is malformed.
pub(super) fn apply(
    base: Vec<CheckoutProjectionEntry>,
    changes: Vec<Change>,
) -> Option<Vec<CheckoutProjectionEntry>> {
    let mut result = Vec::with_capacity(base.len() + changes.len());
    let mut base = base.into_iter().peekable();
    for (path, content) in changes {
        while base.peek().is_some_and(|entry| entry.path < path) {
            result.extend(base.next());
        }
        let replaced = base.next_if(|entry| entry.path == path).is_some();
        match content {
            Some(content) => result.push(CheckoutProjectionEntry { path, content }),
            None if replaced => {}
            None => return None,
        }
    }
    result.extend(base);
    Some(result)
}

/// The changes turning `base` into `next` (both sorted by path).
pub(super) fn changes_between<'a>(
    base: &'a [CheckoutProjectionEntry],
    next: &'a [CheckoutProjectionEntry],
) -> Vec<ChangeRef<'a>> {
    let mut changes = Vec::new();
    let (mut b, mut n) = (0, 0);
    while b < base.len() || n < next.len() {
        match (base.get(b), next.get(n)) {
            (Some(old), Some(new)) if old.path == new.path => {
                if old.content != new.content {
                    changes.push((new.path.as_str(), Some(&new.content)));
                }
                b += 1;
                n += 1;
            }
            (Some(old), Some(new)) if old.path < new.path => {
                changes.push((old.path.as_str(), None));
                b += 1;
            }
            (_, Some(new)) => {
                changes.push((new.path.as_str(), Some(&new.content)));
                n += 1;
            }
            (Some(old), None) => {
                changes.push((old.path.as_str(), None));
                b += 1;
            }
            (None, None) => break,
        }
    }
    changes
}

/// Structure a projection always has: non-empty relative paths without empty
/// components, strictly sorted (hence unique), and no path both a leaf and a
/// directory prefix of another leaf.
pub(super) fn well_formed(entries: &[CheckoutProjectionEntry]) -> bool {
    // Slices checked on a few threads, each against its predecessor's last
    // path (the order across slices) and the whole projection (leaves).
    const SLICE: usize = 16_384;
    if entries.len() <= SLICE {
        return well_formed_slice(entries, entries, None);
    }
    let threads = crate::parallelism().clamp(1, 8);
    let size = entries.len().div_ceil(threads).max(SLICE);
    std::thread::scope(|scope| {
        let handles: Vec<_> = entries
            .chunks(size)
            .enumerate()
            .map(|(index, slice)| {
                let before = (index > 0).then(|| entries[index * size - 1].path.as_str());
                scope.spawn(move || well_formed_slice(entries, slice, before))
            })
            .collect();
        handles
            .into_iter()
            .all(|handle| handle.join().unwrap_or(false))
    })
}

/// `well_formed` of `slice`, a part of `entries` that follows the path
/// `before` (if any).
fn well_formed_slice(
    entries: &[CheckoutProjectionEntry],
    slice: &[CheckoutProjectionEntry],
    before: Option<&str>,
) -> bool {
    let mut previous: Option<&str> = before;
    // Strictly sorted (checked below), so a leaf is found by bisection.
    let is_leaf = |candidate: &str| {
        entries
            .binary_search_by(|entry| entry.path.as_str().cmp(candidate))
            .is_ok()
    };
    // The directory of the previous entry, already proven to hold no leaf
    // among its ancestors: most entries share it.
    let mut checked_directory: Option<&str> = None;
    for entry in slice {
        let path = entry.path.as_str();
        if path.is_empty()
            || path.starts_with('/')
            || path.ends_with('/')
            || path.contains("//")
            || path.contains('\\')
            || previous.is_some_and(|previous| previous >= path)
        {
            return false;
        }
        let directory = path.rsplit_once('/').map(|(directory, _)| directory);
        if directory.is_some() && directory != checked_directory {
            if path.match_indices('/').any(|(at, _)| is_leaf(&path[..at])) {
                return false;
            }
            checked_directory = directory;
        }
        previous = Some(path);
    }
    true
}

fn put_string(body: &mut Vec<u8>, value: &str) {
    body.extend_from_slice(&(value.len() as u32).to_le_bytes());
    body.extend_from_slice(value.as_bytes());
}

fn read_u32(reader: &mut Reader<'_>) -> Option<u32> {
    reader.array().map(u32::from_le_bytes)
}

fn read_string<'a>(reader: &mut Reader<'a>) -> Option<&'a str> {
    let length = usize::try_from(read_u32(reader)?).ok()?;
    std::str::from_utf8(reader.take(length)?).ok()
}
