//! The status view (council s20): what `layrs status` needs to decide
//! whether a Worktree's folder still equals its base, read without decoding
//! a checkout projection, the change index or any pack index.
//!
//! It is derived data, written beside the change index when the index is
//! bound to a projection (`ChangeIndex::bind`), in the same table under the
//! key `status:<worktree>`. It holds, per folder of the base projection, its
//! entries sorted by name: kind, length and executable bit, and for a file
//! the change index's proof (its listing key and when it was proven), with
//! whether the proven content is the base's or another. It holds no FileId.
//!
//! A view only decides clear cases (`Verdict`): every listed entry equal to
//! a trusted proof of the base content is clean; a deleted tracked path, a
//! tracked file of another length or proven different, or a new regular
//! file outside the ignore rules is a change. Anything else (a new folder, a
//! changed kind, an unproven file of the same length, ignore exceptions, a
//! name the scan would refuse) is `Unknown`: the caller takes the full path,
//! so the answer never differs from it. Every fact a view records stays
//! true for its base: a stale view only answers `Unknown` more often.
use super::change_index::StatKey;
use super::checkout::{
    CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader, Listings, executable,
    list_with_metadata,
};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

const MAGIC: &[u8; 8] = b"LYRSSV02";
/// A view ends with the blake3 of every byte before it (council s21 r1):
/// the derived database is not synced, and a damaged view must be a miss,
/// never a wrong proof.
const CHECKSUM_LEN: usize = 32;
/// The key prefix of a view in the change index table.
const KEY_PREFIX: &str = "status:";
/// The most bytes a stored view may hold (decompressed).
const MAX_VIEW_BYTES: u64 = 512 * 1024 * 1024;

/// The most entries a view checks under the new folders of one folder;
/// past it, the full path decides.
const UNTRACKED_FOLDER_ENTRIES: usize = 256;

/// The largest unproven file a view hashes; a larger one takes the full
/// path.
const MAX_HASHED_BYTES: u64 = 64 * 1024 * 1024;

const TAG_FILE: u8 = 0;
const TAG_FILE_EQUAL: u8 = 1;
const TAG_FILE_OTHER: u8 = 2;
const TAG_SYMLINK: u8 = 3;
const TAG_FOLDER: u8 = 4;

/// What the change index proved about a base file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    /// Nothing usable: a listed file of the base length must be read.
    None,
    /// The file whose listing key is this held the base content, proven at
    /// `verified_at`.
    Base(StatKey, i64),
    /// The file whose listing key is this held other content.
    Other(StatKey, i64),
}

/// What a view decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Changed,
    Unknown,
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_signed(out: &mut Vec<u8>, value: i64) {
    put_varint(out, ((value << 1) ^ (value >> 63)) as u64);
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// The sections of a view (without its header): for each folder of
/// `projection`, its entries. `proof` answers for each file path. Each
/// folder's section stands alone (its deltas start again), so large views
/// encode their folders on a few threads, then join them in folder order.
pub(crate) fn encode_sections(
    projection: &[CheckoutProjectionEntry],
    margin_nanos: i64,
    proof: &(dyn Fn(usize, u64) -> Proof + Sync),
) -> Vec<u8> {
    let _span = crate::perf::span("status_view.encode");
    // Folder path -> entries (name, kind and data), names in byte order.
    let mut folders: BTreeMap<&str, Vec<Child<'_>>> = BTreeMap::new();
    folders.insert("", Vec::new());
    let mut known = std::collections::HashSet::new();
    // The entries of one folder mostly follow each other: they are gathered
    // until the folder changes, then filed under it.
    let mut run: Option<(&str, Vec<Child<'_>>)> = None;
    for (position, entry) in projection.iter().enumerate() {
        let (folder, name) = entry.path.rsplit_once('/').unwrap_or(("", &entry.path));
        match &mut run {
            Some((current, children)) if *current == folder => {
                children.push((name, Some((position, entry))));
                continue;
            }
            _ => {}
        }
        if let Some((current, children)) = run.take() {
            folders.entry(current).or_default().extend(children);
        }
        run = Some((folder, vec![(name, Some((position, entry)))]));
        // Every ancestor folder is an entry of its parent (once).
        let mut child = folder;
        while !child.is_empty() && known.insert(child) {
            let (parent, name) = child.rsplit_once('/').unwrap_or(("", child));
            folders.entry(parent).or_default().push((name, None));
            folders.entry(child).or_default();
            child = parent;
        }
    }
    if let Some((current, children)) = run.take() {
        folders.entry(current).or_default().extend(children);
    }
    let mut out = Vec::with_capacity(projection.len() * 24 + 64);
    put_varint(&mut out, folders.len() as u64);
    let folders: Vec<(&str, Vec<Child<'_>>)> = folders.into_iter().collect();
    const PER_THREAD: usize = 8_192;
    let threads = crate::parallelism()
        .clamp(1, 8)
        .min(projection.len().div_ceil(PER_THREAD));
    if threads <= 1 {
        for (folder, entries) in folders {
            encode_folder(&mut out, folder, entries, margin_nanos, proof);
        }
        return out;
    }
    // Consecutive folders in groups of about the same entry count.
    let target = projection.len().div_ceil(threads).max(1);
    let mut groups: Vec<Vec<(&str, Vec<Child<'_>>)>> = vec![Vec::new()];
    let mut filled = 0;
    for folder in folders {
        if filled >= target {
            groups.push(Vec::new());
            filled = 0;
        }
        filled += folder.1.len();
        if let Some(group) = groups.last_mut() {
            group.push(folder);
        }
    }
    let parts: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let handles: Vec<_> = groups
            .into_iter()
            .map(|group| {
                scope.spawn(move || {
                    let mut part = Vec::new();
                    for (folder, entries) in group {
                        encode_folder(&mut part, folder, entries, margin_nanos, proof);
                    }
                    part
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(part) => part,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    for part in parts {
        out.extend_from_slice(&part);
    }
    out
}

/// A folder's child: its name, and its entry (with its position in the
/// projection), or `None` for a subfolder.
type Child<'a> = (&'a str, Option<(usize, &'a CheckoutProjectionEntry)>);

/// One folder's section of a view.
fn encode_folder(
    out: &mut Vec<u8>,
    folder: &str,
    mut entries: Vec<Child<'_>>,
    margin_nanos: i64,
    proof: &(dyn Fn(usize, u64) -> Proof + Sync),
) {
    // Already in name order unless a subfolder sorts after a file whose
    // name extends it (`a/b-c` before `a/b/...`).
    if !entries.is_sorted_by(|a, b| a.0.as_bytes() <= b.0.as_bytes()) {
        entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    }
    put_bytes(out, folder.as_bytes());
    put_varint(out, entries.len() as u64);
    let mut previous: &str = "";
    let (mut last_modified, mut last_verified) = (0_i64, 0_i64);
    for (name, entry) in entries {
        let shared = previous
            .bytes()
            .zip(name.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        put_varint(out, shared as u64);
        put_bytes(out, &name.as_bytes()[shared..]);
        previous = name;
        match entry.map(|(position, entry)| (position, &entry.content)) {
            None => out.push(TAG_FOLDER),
            Some((_, CheckoutProjectionContent::Symlink { target })) => {
                out.push(TAG_SYMLINK);
                put_bytes(out, target.as_bytes());
            }
            Some((
                position,
                CheckoutProjectionContent::File {
                    file_id,
                    byte_length,
                    executable,
                },
            )) => {
                // A proof taken too soon after the file's last write
                // never becomes trusted: the file is unproven.
                let proof = match proof(position, *byte_length) {
                    Proof::Base(stat, verified_at) | Proof::Other(stat, verified_at)
                        if stat
                            .modified
                            .checked_add(margin_nanos)
                            .is_none_or(|limit| limit >= verified_at) =>
                    {
                        Proof::None
                    }
                    proof => proof,
                };
                out.push(match proof {
                    Proof::None => TAG_FILE,
                    Proof::Base(..) => TAG_FILE_EQUAL,
                    Proof::Other(..) => TAG_FILE_OTHER,
                });
                put_varint(out, *byte_length);
                out.push(u8::from(*executable));
                // An unproven file (a few: those changed just before
                // they were proven) keeps its FileId, to be hashed.
                if proof == Proof::None {
                    out.extend_from_slice(&file_id.digest_bytes());
                }
                if let Proof::Base(stat, verified_at) | Proof::Other(stat, verified_at) = proof {
                    put_stat(out, &stat, &mut last_modified);
                    put_signed(out, verified_at.wrapping_sub(last_verified));
                    last_verified = verified_at;
                }
            }
        }
    }
}

fn put_stat(out: &mut Vec<u8>, stat: &StatKey, last_modified: &mut i64) {
    let flags = u8::from(stat.created.is_some())
        | (u8::from(stat.inode.is_some()) << 1)
        | (u8::from(stat.changed.is_some()) << 2)
        | (u8::from(stat.mode.is_some()) << 3);
    out.push(flags);
    put_varint(out, stat.length);
    put_signed(out, stat.modified.wrapping_sub(*last_modified));
    *last_modified = stat.modified;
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
}

/// A view's full bytes: its binding (the base root Tree, the base Step when
/// known), the trust margin, then `sections`.
pub(crate) fn encode(
    tree: &str,
    step: Option<&str>,
    margin_nanos: i64,
    sections: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(sections.len() + 160);
    out.extend_from_slice(MAGIC);
    put_bytes(&mut out, tree.as_bytes());
    put_bytes(&mut out, step.unwrap_or_default().as_bytes());
    put_signed(&mut out, margin_nanos);
    out.extend_from_slice(sections);
    let checksum = *blake3::hash(&out).as_bytes();
    out.extend_from_slice(&checksum);
    out
}

/// The key of `worktree`'s view in the change index table.
pub(crate) fn key(worktree: &str) -> String {
    format!("{KEY_PREFIX}{worktree}")
}

pub(crate) fn remove(store_root: &Path, worktree: &str) {
    super::derived_cache::change_index_delete(store_root, &key(worktree));
}

/// Strict reader over a view's untrusted bytes.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(length)?;
        let taken = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(taken)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn varint(&mut self) -> Option<u64> {
        let mut value = 0_u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    fn signed(&mut self) -> Option<i64> {
        let raw = self.varint()?;
        Some(((raw >> 1) as i64) ^ -((raw & 1) as i64))
    }
    fn bytes(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.varint()?).ok()?;
        self.take(length)
    }
    fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }
}

/// One folder of a view: where its entries start, and how many.
struct Folder {
    start: usize,
    count: usize,
}

/// A loaded status view.
pub struct StatusView {
    bytes: Vec<u8>,
    tree: (usize, usize),
    step: (usize, usize),
    margin_nanos: i64,
    folders: std::collections::HashMap<String, Folder>,
}

/// One entry of a folder, as decoded.
#[derive(Debug)]
enum Entry<'a> {
    Folder,
    Symlink(&'a str),
    File {
        length: u64,
        executable: bool,
        proof: Proof,
        /// The base FileId of an unproven file.
        file: Option<[u8; 32]>,
    },
}

impl StatusView {
    /// Forgets the view of `worktree` (the next `status` takes the full
    /// comparison).
    pub fn discard(store_root: &Path, worktree: &str) {
        remove(store_root, worktree);
    }

    /// The view of `worktree`, if one is stored and well formed.
    pub fn load(store_root: &Path, worktree: &str) -> Option<Self> {
        let _span = crate::perf::span("status_view.load");
        let super::derived_cache::Stored::Present(bytes) =
            super::derived_cache::change_index_get(store_root, &key(worktree), MAX_VIEW_BYTES)
        else {
            return None;
        };
        Self::parse(bytes)
    }

    fn parse(mut bytes: Vec<u8>) -> Option<Self> {
        let _span = crate::perf::span("status_view.parse");
        let body = bytes.len().checked_sub(CHECKSUM_LEN)?;
        if blake3::hash(&bytes[..body]).as_bytes()[..] != bytes[body..] {
            return None;
        }
        bytes.truncate(body);
        if bytes.get(..MAGIC.len())? != MAGIC {
            return None;
        }
        let mut reader = Reader {
            bytes: &bytes,
            at: MAGIC.len(),
        };
        let tree = reader.str()?.len();
        let tree = (reader.at - tree, tree);
        let step = reader.str()?.len();
        let step = (reader.at - step, step);
        let margin_nanos = reader.signed()?;
        let count = usize::try_from(reader.varint()?).ok()?;
        let mut folders = std::collections::HashMap::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let path = reader.str()?.to_owned();
            let entries = usize::try_from(reader.varint()?).ok()?;
            let start = reader.at;
            // Walked once here: bounds and sizes are checked before use.
            let mut cursor = EntryCursor::new(&bytes[start..], entries);
            for _ in 0..entries {
                cursor.next()?;
            }
            reader.at = start + cursor.reader.at;
            if folders
                .insert(
                    path,
                    Folder {
                        start,
                        count: entries,
                    },
                )
                .is_some()
            {
                return None;
            }
        }
        if reader.at != bytes.len() {
            return None;
        }
        Some(Self {
            bytes,
            tree,
            step,
            margin_nanos,
            folders,
        })
    }

    fn slice(&self, range: (usize, usize)) -> &str {
        std::str::from_utf8(&self.bytes[range.0..range.0 + range.1]).unwrap_or_default()
    }

    /// The base root Tree this view is bound to.
    pub fn tree(&self) -> &str {
        self.slice(self.tree)
    }

    /// The base Step this view is bound to, when it was known.
    pub fn step(&self) -> Option<&str> {
        Some(self.slice(self.step)).filter(|step| !step.is_empty())
    }

    fn folder(&self, path: &str) -> Option<EntryCursor<'_>> {
        let folder = self.folders.get(path)?;
        Some(EntryCursor::new(&self.bytes[folder.start..], folder.count))
    }

    /// Whether the folder of `checkout` still equals the base this view is
    /// bound to (the caller checked the binding): read-only, one listing of
    /// each folder, in parallel; never reads a file's content.
    pub fn verdict(&self, checkout: &CheckoutReader) -> io::Result<Verdict> {
        let _span = crate::perf::span("status_view.verdict");
        self.walk(checkout, None)
    }

    /// Whether every listed entry is proven to equal the base: `Clean`, with
    /// no file read, so that a capture would read none either and find the
    /// base. Otherwise the capture must scan the folder: `difference` is
    /// called as soon as that is known, and the walk goes on to spare it
    /// listing again the folders kept in `listings`.
    pub fn proves_clean(
        &self,
        checkout: &CheckoutReader,
        listings: &Listings,
        difference: &(dyn Fn() + Sync),
    ) -> io::Result<bool> {
        let _span = crate::perf::span("status_view.proves_clean");
        let clean = self.walk(checkout, Some((listings, difference)))? == Verdict::Clean;
        // As a scan ends: the path still names the folder walked.
        checkout.pinned().verify_path_identity()?;
        Ok(clean)
    }

    fn walk(
        &self,
        checkout: &CheckoutReader,
        capture: Option<(&Listings, &(dyn Fn() + Sync))>,
    ) -> io::Result<Verdict> {
        let ignored = super::checkout_ignore::IgnoreRules::load(checkout.pinned())?;
        let walk = Walk {
            view: self,
            root: checkout.root(),
            ignored: &ignored,
            listings: capture.map(|(listings, _)| listings),
            difference: capture.map(|(_, difference)| difference),
            work: Mutex::new(Queue {
                folders: vec![String::new()],
                pending: 1,
            }),
            ready: Condvar::new(),
            verdict: AtomicU8::new(CLEAN),
        };
        // A thread compares whole folders: never more threads than folders,
        // this one included.
        let threads = crate::parallelism().min(16).min(self.folders.len());
        std::thread::scope(|scope| {
            for _ in 1..threads {
                scope.spawn(|| walk.work());
            }
            walk.work();
        });
        Ok(match walk.verdict.load(Ordering::Acquire) {
            CLEAN => Verdict::Clean,
            CHANGED => Verdict::Changed,
            // UNKNOWN, and FALLBACK: the full path decides.
            _ => Verdict::Unknown,
        })
    }
}

/// The entries of one folder, decoded in order.
struct EntryCursor<'a> {
    reader: Reader<'a>,
    left: usize,
    name: Vec<u8>,
    last_modified: i64,
    last_verified: i64,
}

impl<'a> EntryCursor<'a> {
    fn new(bytes: &'a [u8], count: usize) -> Self {
        Self {
            reader: Reader { bytes, at: 0 },
            left: count,
            name: Vec::with_capacity(64),
            last_modified: 0,
            last_verified: 0,
        }
    }

    /// The next entry: its name and data.
    fn next(&mut self) -> Option<(String, Entry<'a>)> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let shared = usize::try_from(self.reader.varint()?).ok()?;
        let suffix = self.reader.bytes()?;
        if shared > self.name.len() {
            return None;
        }
        self.name.truncate(shared);
        self.name.extend_from_slice(suffix);
        let entry = match self.reader.u8()? {
            TAG_FOLDER => Entry::Folder,
            TAG_SYMLINK => Entry::Symlink(self.reader.str()?),
            tag @ (TAG_FILE | TAG_FILE_EQUAL | TAG_FILE_OTHER) => {
                let length = self.reader.varint()?;
                let executable = match self.reader.u8()? {
                    0 => false,
                    1 => true,
                    _ => return None,
                };
                let mut file = None;
                let proof = if tag == TAG_FILE {
                    let mut digest = [0_u8; 32];
                    digest.copy_from_slice(self.reader.take(32)?);
                    file = Some(digest);
                    Proof::None
                } else {
                    let stat = self.stat()?;
                    let verified_at = self.last_verified.wrapping_add(self.reader.signed()?);
                    self.last_verified = verified_at;
                    if tag == TAG_FILE_EQUAL {
                        Proof::Base(stat, verified_at)
                    } else {
                        Proof::Other(stat, verified_at)
                    }
                };
                Entry::File {
                    length,
                    executable,
                    proof,
                    file,
                }
            }
            _ => return None,
        };
        let name = std::str::from_utf8(&self.name).ok()?.to_owned();
        Some((name, entry))
    }

    fn stat(&mut self) -> Option<StatKey> {
        let flags = self.reader.u8()?;
        if flags & !0b1111 != 0 {
            return None;
        }
        let length = self.reader.varint()?;
        let modified = self.last_modified.wrapping_add(self.reader.signed()?);
        self.last_modified = modified;
        let created = (flags & 1 != 0)
            .then(|| Some(modified.wrapping_add(self.reader.signed()?)))
            .flatten();
        if flags & 1 != 0 && created.is_none() {
            return None;
        }
        let inode = if flags & 2 != 0 {
            Some(self.reader.varint()?)
        } else {
            None
        };
        let changed = if flags & 4 != 0 {
            Some(modified.wrapping_add(self.reader.signed()?))
        } else {
            None
        };
        let mode = if flags & 8 != 0 {
            Some(u32::try_from(self.reader.varint()?).ok()?)
        } else {
            None
        };
        Some(StatKey {
            length,
            modified,
            created,
            inode,
            changed,
            mode,
        })
    }
}

const CLEAN: u8 = 0;
const CHANGED: u8 = 1;
/// The content of an entry is uncertain: a change found elsewhere still
/// decides.
const UNKNOWN: u8 = 2;
/// The full path must decide, whatever else is found (council s21 r3): an
/// entry the scan may refuse (a name it does not accept, an unexpected kind,
/// a folder the view does not walk) or a view it cannot trust. It dominates
/// a change, so `status` never answers where the full comparison fails.
const FALLBACK: u8 = 3;

/// One parallel comparison of a checkout with a view.
struct Walk<'a> {
    view: &'a StatusView,
    root: &'a Path,
    ignored: &'a super::checkout_ignore::IgnoreRules,
    /// For a capture (`proves_clean`): only `Clean` matters, no content is
    /// read, and once it is excluded the walk only goes on to keep listings.
    listings: Option<&'a Listings>,
    /// Called when `Clean` is excluded.
    difference: Option<&'a (dyn Fn() + Sync)>,
    work: Mutex<Queue>,
    /// Signalled when folders are queued, or when the walk ends.
    ready: Condvar,
    verdict: AtomicU8,
}

struct Queue {
    folders: Vec<String>,
    /// Folders queued or being compared.
    pending: usize,
}

impl Walk<'_> {
    fn decide(&self, verdict: u8) {
        // Fallback wins over all; Changed over Unknown (a change is certain,
        // an unknown is not); either over Clean.
        let rank = |verdict: u8| match verdict {
            CLEAN => 0,
            UNKNOWN => 1,
            CHANGED => 2,
            _ => 3,
        };
        let before = self
            .verdict
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (rank(verdict) > rank(current)).then_some(verdict)
            });
        if let (Ok(CLEAN), Some(difference)) = (before, self.difference) {
            difference();
        }
    }

    /// Whether nothing found later can change the verdict: the walk stops.
    fn settled(&self) -> bool {
        match self.verdict.load(Ordering::Acquire) {
            CLEAN => false,
            FALLBACK => true,
            _ => self
                .listings
                .is_some_and(|listings| cfg!(windows) || listings.is_full()),
        }
    }

    /// Whether a change was found: content need not be read any more, but
    /// every entry is still listed, for what would make the scan refuse.
    fn changed(&self) -> bool {
        match self.verdict.load(Ordering::Relaxed) {
            CLEAN => false,
            UNKNOWN => self.listings.is_some(),
            _ => true,
        }
    }

    fn work(&self) {
        loop {
            // Waits (no spinning, council s21 r1) for a folder, the end of
            // the walk, or a change found.
            let folder = {
                let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if self.settled() {
                        return;
                    }
                    if let Some(folder) = work.folders.pop() {
                        break folder;
                    }
                    if work.pending == 0 {
                        return;
                    }
                    work = self
                        .ready
                        .wait(work)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            };
            let children = self.compare(&folder).unwrap_or_else(|_| {
                // The full path reports the error itself.
                self.decide(FALLBACK);
                Vec::new()
            });
            let mut work = self.work.lock().unwrap_or_else(PoisonError::into_inner);
            work.pending = work.pending + children.len() - 1;
            let wake = !children.is_empty() || work.pending == 0 || self.settled();
            work.folders.extend(children);
            drop(work);
            if wake {
                self.ready.notify_all();
            }
        }
    }

    /// Compares one folder: its verdict is recorded; returns the tracked
    /// subfolders to compare next.
    fn compare(&self, folder: &str) -> io::Result<Vec<String>> {
        let disk = if folder.is_empty() {
            self.root.to_path_buf()
        } else {
            self.root.join(folder)
        };
        let identity = self.listings.and_then(|listings| listings.identify(&disk));
        let entries = list_with_metadata(&disk, layrs_core::scm::MAX_CHECKOUT_ENTRIES)?;
        let Some(mut base) = self.view.folder(folder) else {
            self.decide(FALLBACK);
            return Ok(Vec::new());
        };
        let mut children = Vec::new();
        let mut listed = entries.iter().peekable();
        let mut next_base = base.next();
        loop {
            if self.settled() {
                return Ok(Vec::new());
            }
            let order = match (listed.peek(), &next_base) {
                (None, None) => break,
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some((name, _)), Some((base_name, _))) => {
                    name.as_bytes().cmp(base_name.as_bytes())
                }
            };
            match order {
                // On disk only.
                std::cmp::Ordering::Less => {
                    let (name, metadata) = listed.next().expect("peeked");
                    self.untracked(folder, name, metadata);
                }
                // In the base only: a tracked path is gone. The rest of the
                // folder is still listed.
                std::cmp::Ordering::Greater => {
                    self.decide(CHANGED);
                    next_base = base.next();
                }
                std::cmp::Ordering::Equal => {
                    let (name, metadata) = listed.next().expect("peeked");
                    let (_, entry) = next_base.take().expect("compared");
                    if let Some(child) = self.tracked(folder, name, metadata, entry)? {
                        children.push(child);
                    }
                    next_base = base.next();
                }
            }
        }
        if base.left != 0 {
            // A malformed folder: decided by the full path.
            self.decide(FALLBACK);
        }
        if let Some((listings, identity)) = self.listings.zip(identity) {
            listings.keep(folder, (identity, entries));
        }
        Ok(children)
    }

    fn path(folder: &str, name: &str) -> String {
        if folder.is_empty() {
            name.to_owned()
        } else {
            format!("{folder}/{name}")
        }
    }

    /// An entry the base does not have.
    fn untracked(&self, folder: &str, name: &str, metadata: &fs::Metadata) {
        // Never part of a checkout, at any depth (as the scan skips them).
        if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
            return;
        }
        let path = Self::path(folder, name);
        // The scan refuses a name it does not accept before any ignore rule
        // (council s21 r2): left to the full path, which reports it.
        let canonical =
            layrs_core::scm::RepoPath::parse(&path).is_ok_and(|parsed| parsed.as_str() == path);
        if !canonical {
            self.decide(FALLBACK);
            return;
        }
        if self.ignored.ignores(&path, metadata.is_dir()) {
            if metadata.is_dir() && self.ignored.has_exceptions {
                self.decide(FALLBACK);
            }
            return;
        }
        // A new regular file is a change; a new folder is walked (bounded);
        // anything else is left to the full path.
        if metadata.is_file() && !reparse(metadata) {
            self.decide(CHANGED);
        } else if self.listings.is_some() && self.changed() {
            // Not clean already: the scan reads it.
        } else if metadata.is_dir() && !reparse(metadata) {
            let mut budget = UNTRACKED_FOLDER_ENTRIES;
            self.untracked_folder(&path, &mut budget);
        } else {
            self.decide(FALLBACK);
        }
    }

    /// A folder the base does not have (council s21 r3): it changes nothing
    /// when it is empty or holds only ignored entries (captures keep no
    /// empty folder), as a folder emptied of tracked files that keeps an
    /// ignored cache. Its entries are checked as the scan checks them, up to
    /// `budget` of them; past it, the full path decides.
    fn untracked_folder(&self, path: &str, budget: &mut usize) {
        let Ok(entries) = fs::read_dir(self.root.join(path)) else {
            self.decide(FALLBACK);
            return;
        };
        for entry in entries {
            if self.settled() {
                return;
            }
            let Some(left) = budget.checked_sub(1) else {
                self.decide(FALLBACK);
                return;
            };
            *budget = left;
            let Ok(entry) = entry else {
                self.decide(FALLBACK);
                return;
            };
            let (Ok(name), Ok(metadata)) = (entry.file_name().into_string(), entry.metadata())
            else {
                self.decide(FALLBACK);
                return;
            };
            if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
                continue;
            }
            let child = Self::path(path, &name);
            let canonical = layrs_core::scm::RepoPath::parse(&child)
                .is_ok_and(|parsed| parsed.as_str() == child);
            if !canonical {
                self.decide(FALLBACK);
                return;
            }
            if self.ignored.ignores(&child, metadata.is_dir()) {
                if metadata.is_dir() && self.ignored.has_exceptions {
                    self.decide(FALLBACK);
                    return;
                }
                continue;
            }
            if metadata.is_file() && !reparse(&metadata) {
                self.decide(CHANGED);
            } else if metadata.is_dir() && !reparse(&metadata) {
                self.untracked_folder(&child, budget);
            } else {
                self.decide(FALLBACK);
                return;
            }
        }
    }

    /// An entry of the base, listed: the subfolder to compare next, if any.
    fn tracked(
        &self,
        folder: &str,
        name: &str,
        metadata: &fs::Metadata,
        entry: Entry<'_>,
    ) -> io::Result<Option<String>> {
        match entry {
            Entry::Folder => {
                if metadata.is_dir() && !reparse(metadata) {
                    return Ok(Some(Self::path(folder, name)));
                }
                self.decide(FALLBACK);
            }
            Entry::Symlink(target) => {
                if !metadata.file_type().is_symlink() {
                    self.decide(FALLBACK);
                    return Ok(None);
                }
                if self.changed() {
                    return Ok(None);
                }
                let disk = self.root.join(Self::path(folder, name));
                match fs::read_link(&disk)?.to_str() {
                    Some(listed) if listed == target => {}
                    Some(_) => self.decide(CHANGED),
                    None => self.decide(FALLBACK),
                }
            }
            Entry::File {
                length,
                executable: base_executable,
                proof,
                file,
            } => {
                if !metadata.is_file() || reparse(metadata) {
                    self.decide(FALLBACK);
                    return Ok(None);
                }
                if executable(metadata) != base_executable {
                    self.decide(CHANGED);
                    return Ok(None);
                }
                let Some(stat) = StatKey::of(metadata) else {
                    self.decide(UNKNOWN);
                    return Ok(None);
                };
                let trusted = |proven: &StatKey, verified_at: i64| {
                    *proven == stat
                        && proven.length == stat.length
                        && stat
                            .modified
                            .checked_add(self.view.margin_nanos)
                            .is_some_and(|limit| limit < verified_at)
                };
                match proof {
                    Proof::Base(proven, verified_at) if trusted(&proven, verified_at) => {}
                    Proof::Other(proven, verified_at) if trusted(&proven, verified_at) => {
                        self.decide(CHANGED);
                    }
                    // Unproven (or no longer): another length is a change;
                    // an unproven file of the same length is hashed, as git
                    // hashes its racily clean entries; else the full path.
                    _ => {
                        if stat.length != length {
                            self.decide(CHANGED);
                        } else if self.changed() {
                            // Already changed: its content does not matter.
                        } else if self.listings.is_some() {
                            self.decide(UNKNOWN);
                        } else if let Some(base) = file.filter(|_| length <= MAX_HASHED_BYTES) {
                            let disk = self.root.join(Self::path(folder, name));
                            match read_regular(&disk, length)? {
                                Some(bytes) => {
                                    crate::perf::count("status_view.hashed", 1);
                                    if layrs_core::scm::FileId::from_bytes(&bytes).digest_bytes()
                                        != base
                                    {
                                        self.decide(CHANGED);
                                    }
                                }
                                // No longer that regular file: the full path.
                                None => self.decide(UNKNOWN),
                            }
                        } else {
                            self.decide(UNKNOWN);
                        }
                    }
                }
            }
        }
        Ok(None)
    }
}

/// The bytes of the regular file at `path` when it is one of exactly
/// `length` bytes (council s21 r3): opened without following a link, never
/// blocking on a special file, its kind and length checked on the opened
/// handle, and never more than `length` bytes read. `None` otherwise.
fn read_regular(path: &Path, length: u64) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: the link itself, never its target.
        options.custom_flags(0x0020_0000);
    }
    let Ok(file) = options.open(path) else {
        return Ok(None);
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || reparse(&metadata) || metadata.len() != length {
        return Ok(None);
    }
    let capacity = usize::try_from(length).map_err(io::Error::other)?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take(length.saturating_add(1))
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 == length).then_some(bytes))
}

fn reparse(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::FileId;

    fn file(path: &str, length: u64) -> CheckoutProjectionEntry {
        CheckoutProjectionEntry {
            path: path.into(),
            content: CheckoutProjectionContent::File {
                file_id: FileId::from_bytes(path.as_bytes()),
                byte_length: length,
                executable: false,
            },
        }
    }

    fn stat(length: u64, modified: i64) -> StatKey {
        StatKey {
            length,
            modified,
            created: Some(modified - 5),
            inode: None,
            changed: None,
            mode: Some(0),
        }
    }

    #[test]
    fn sections_round_trip_with_folders_and_proofs() {
        let projection = vec![
            file("a-b.txt", 3),
            file("a/b/c.txt", 4),
            file("a/b/d.txt", 5),
            file("a/x.txt", 6),
            CheckoutProjectionEntry {
                path: "link".into(),
                content: CheckoutProjectionContent::Symlink {
                    target: "a/x.txt".into(),
                },
            },
            file("z.txt", 7),
        ];
        let sections = encode_sections(&projection, 100, &|position, _| match projection[position]
            .path
            .as_str()
        {
            "a/b/c.txt" => Proof::Base(stat(4, 1_000), 9_000),
            "a/x.txt" => Proof::Other(stat(6, 2_000), 9_500),
            _ => Proof::None,
        });
        let bytes = encode("blake3:tree", Some("step:one"), 100, &sections);
        let view = StatusView::parse(bytes).unwrap();
        assert_eq!(view.tree(), "blake3:tree");
        assert_eq!(view.step(), Some("step:one"));
        let names = |folder: &str| {
            let mut cursor = view.folder(folder).unwrap();
            let mut out = Vec::new();
            while let Some((name, entry)) = cursor.next() {
                out.push(format!("{name}:{entry:?}"));
            }
            out
        };
        assert_eq!(
            names(""),
            vec![
                "a:Folder".to_owned(),
                format!(
                    "a-b.txt:File {{ length: 3, executable: false, proof: None, file: Some({:?}) }}",
                    FileId::from_bytes(b"a-b.txt").digest_bytes()
                ),
                "link:Symlink(\"a/x.txt\")".to_owned(),
                format!(
                    "z.txt:File {{ length: 7, executable: false, proof: None, file: Some({:?}) }}",
                    FileId::from_bytes(b"z.txt").digest_bytes()
                ),
            ]
        );
        assert_eq!(names("a")[0], "b:Folder");
        assert!(names("a/b")[0].contains("Base(StatKey { length: 4, modified: 1000"));
        assert!(names("a")[1].contains("Other("));
        // Truncated or extended bytes are refused.
        let full = encode("t", None, 0, &sections);
        assert!(StatusView::parse(full[..full.len() - 1].to_vec()).is_none());
        let mut longer = full.clone();
        longer.push(0);
        assert!(StatusView::parse(longer).is_none());
        // Any damaged byte is a miss (council s21 r1), not another proof.
        let middle = full.len() / 2;
        let mut damaged = full.clone();
        damaged[middle] ^= 1;
        assert!(StatusView::parse(damaged).is_none());
        assert!(StatusView::parse(full).unwrap().step().is_none());
    }
}
