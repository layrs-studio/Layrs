//! The status view: what `layrs status` needs to decide whether a Worktree's
//! folder still equals its base, read without decoding a checkout projection,
//! the change index or any pack index.
//!
//! It is derived data, written beside the change index when the index is
//! bound to a projection (`ChangeIndex::bind`), in the same table under the
//! key `status:<worktree>`. It holds, per folder of the base projection, its
//! entries sorted by name: kind, length and executable bit, and for a file
//! the digest of its FileId and the change index's proof (its listing key and
//! when it was proven), with whether the proven content is the base's or
//! another.
//!
//! A view only decides clear cases (`Verdict`): every listed entry equal to the
//! base, by a trusted proof or by its content, is clean; a deleted tracked path,
//! a tracked file of another length or content, or a new regular file outside
//! the ignore rules is a change. Anything else (a changed kind, a large unproven
//! file, a new folder of many entries, ignore exceptions, a name the scan would
//! refuse) is `Unknown`: the caller takes the full path, so the answer never
//! differs from it. Every fact a view records stays true for its base: a stale
//! view only answers `Unknown`, or reads files, more often.
use super::change_index::StatKey;
use super::checkout::{CheckoutReader, Listings};
use super::derived_cache::change_index as table;
use super::varint::Reader;
use std::collections::HashMap;
use std::io;
use std::path::Path;

mod compare;
mod encoding;

use encoding::{CHECKSUM_LEN, EntryCursor, MAGIC};
pub(super) use encoding::{encode, encode_sections};

/// The key prefix of a view in the change index table.
const KEY_PREFIX: &str = "status:";
/// The most bytes a stored view may hold (decompressed).
const MAX_VIEW_BYTES: u64 = 512 * 1024 * 1024;

/// What the change index proved about a base file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Proof {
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

/// The key of `worktree`'s view in the change index table.
pub(super) fn key(worktree: &str) -> String {
    format!("{KEY_PREFIX}{worktree}")
}

pub(super) fn remove(store_root: &Path, worktree: &str) {
    table::delete(store_root, &key(worktree));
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
    folders: HashMap<String, Folder>,
}

impl StatusView {
    /// Test support: forgets the view of `worktree`, so that the next `status`
    /// takes the full comparison.
    #[cfg(any(test, feature = "test-support"))]
    pub fn discard(store_root: &Path, worktree: &str) {
        remove(store_root, worktree);
    }

    /// The view of `worktree`, if one is stored and well formed.
    pub fn load(store_root: &Path, worktree: &str) -> Option<Self> {
        let _span = crate::perf::span("status_view.load");
        let table::Stored::Present(bytes) = table::get(store_root, &key(worktree), MAX_VIEW_BYTES)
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
        let mut reader = Reader::starting_at(&bytes, MAGIC.len());
        let tree = reader.text()?.len();
        let tree = (reader.position() - tree, tree);
        let step = reader.text()?.len();
        let step = (reader.position() - step, step);
        let margin_nanos = reader.signed()?;
        let count = usize::try_from(reader.varint()?).ok()?;
        let mut folders = HashMap::with_capacity(count.min(1 << 20));
        for _ in 0..count {
            let path = reader.text()?.to_owned();
            let entries = usize::try_from(reader.varint()?).ok()?;
            let start = reader.position();
            // Walked once here: bounds and sizes are checked before use.
            let mut cursor = EntryCursor::new(&bytes[start..], entries);
            for _ in 0..entries {
                cursor.next()?;
            }
            reader.take(cursor.position())?;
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
        if reader.remaining() != 0 {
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
        compare::compare(self, checkout, None)
    }

    /// Whether every listed entry is proven to equal the base: `Clean`, with
    /// no file read, so that a capture would read none either and find the
    /// base. Otherwise the capture must scan the folder: once that is known,
    /// the walk only goes on to spare it listing again the folders kept in
    /// `listings`.
    pub fn proves_clean(&self, checkout: &CheckoutReader, listings: &Listings) -> io::Result<bool> {
        let _span = crate::perf::span("status_view.proves_clean");
        let clean = compare::compare(self, checkout, Some(listings))? == Verdict::Clean;
        // As a scan ends: the path still names the folder walked.
        checkout.pinned().verify_path_identity()?;
        Ok(clean)
    }
}

#[cfg(test)]
mod tests;
