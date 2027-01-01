//! Read-only acquisition of checkout bytes through pinned directory handles.
//! No content is read through symlinks; a link is captured as its target text.
use super::MAX_OBJECT_DEPENDENCIES;
use crate::layout::has_reparse_point;
use crate::secure_fs::{PinnedDirectory, moved};
use layrs_core::scm::{FileId, MAX_CHECKOUT_ENTRIES};
mod projection;
mod streaming;
pub use projection::{
    CheckoutProjectionContent, CheckoutProjectionEntry, SortedPaths, Tracked,
    known_projection_tree_id, projection_tree_id, remember_projection_tree_id,
    validate_streaming_projection,
};
use std::{
    ffi::OsStr,
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
pub use streaming::{Observe, Passes, ReadContent, TrustedCapture, TrustedFile};

/// The names in the path of an entry of a checkout. Its entries are at most
/// `MAX_CHECKOUT_ENTRIES`; only the disk bounds the size of its files (ADR 0027).
pub const MAX_CHECKOUT_DEPTH: usize = 128;

/// Refuses a `path` deeper than a checkout goes.
pub fn check_depth(path: &str) -> io::Result<()> {
    if path.split('/').count() > MAX_CHECKOUT_DEPTH {
        let why = format!("{path}: more than {MAX_CHECKOUT_DEPTH} names in this path");
        return Err(invalid(&why));
    }
    Ok(())
}

/// Refuses a checkout of more than `MAX_CHECKOUT_ENTRIES` files and links.
pub fn check_entries(entries: usize) -> io::Result<()> {
    if entries > MAX_CHECKOUT_ENTRIES {
        return Err(invalid("checkout entry limit exceeded"));
    }
    Ok(())
}

/// `path`, or a dot for the root (`""`).
fn shown(path: &str) -> &str {
    if path.is_empty() { "." } else { path }
}

/// Refuses the folder `path` if its Tree cannot hold `names`.
pub fn check_folder(path: &str, names: usize) -> io::Result<()> {
    if names > MAX_OBJECT_DEPENDENCIES {
        let path = shown(path);
        let why = format!("{path}: more than {MAX_OBJECT_DEPENDENCIES} names in one folder");
        return Err(invalid(&why));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckoutContent {
    File { bytes: Vec<u8>, executable: bool },
    Symlink { target: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutEntry {
    pub path: String,
    pub content: CheckoutContent,
}

/// Identity survives renames, but reopening requires the originally recorded path.
/// This is a capability for reading only, never an authority to overwrite files.
pub struct CheckoutReader {
    root: PathBuf,
    directory: PinnedDirectory,
    /// The Store holds the content of the projection a capture expects.
    expected_stored: bool,
    /// Listings the first pass takes instead of listing those folders.
    listings: Option<Listings>,
    max_entries: usize,
}

/// The listings a status view compared just before a capture reads the same
/// checkout: the scan takes one for a folder it pinned at that path, when
/// the folder listed had that very identity.
#[derive(Debug)]
pub struct Listings {
    /// Taken before the first listing.
    since: i64,
    folders: std::sync::Mutex<std::collections::HashMap<String, Listing>>,
    /// Entries that may still be kept.
    room: std::sync::atomic::AtomicUsize,
}

type Listing = (crate::secure_fs::FileIdentity, Vec<(String, fs::Metadata)>);

impl Default for Listings {
    fn default() -> Self {
        // About 50 MiB of names and metadata.
        const MAX_KEPT_ENTRIES: usize = 262_144;
        Self {
            since: super::change_index::now(),
            folders: Default::default(),
            room: MAX_KEPT_ENTRIES.into(),
        }
    }
}

impl Listings {
    /// When what these listings show was last known not to be observed yet.
    pub fn since(&self) -> i64 {
        self.since
    }

    /// The identity to keep a listing of the folder at `disk` under, taken
    /// before listing it. `None` when it would not be kept: no room is left,
    /// or (Windows) naming the folder costs more than listing it again.
    pub(crate) fn identify(&self, disk: &Path) -> Option<crate::secure_fs::FileIdentity> {
        (!self.is_full()).then(|| crate::secure_fs::path_identity(disk))?
    }

    pub(crate) fn is_full(&self) -> bool {
        self.room.load(std::sync::atomic::Ordering::Relaxed) == 0
    }

    pub(crate) fn keep(&self, folder: &str, listing: Listing) {
        use std::sync::atomic::Ordering::Relaxed;
        let entries = listing.1.len();
        let take = |room: usize| Some(room.saturating_sub(entries));
        let room = self.room.fetch_update(Relaxed, Relaxed, take);
        // The first listing that finds too little room is the end of it.
        if room.unwrap_or(0) < entries {
            return;
        }
        if let Ok(mut folders) = self.folders.lock() {
            folders.insert(folder.to_owned(), listing);
        }
    }

    /// The listing of `folder`, if it was one of `pinned`.
    fn take(&self, folder: &str, pinned: &PinnedDirectory) -> Option<Vec<(String, fs::Metadata)>> {
        let (identity, listed) = self.folders.lock().ok()?.remove(folder)?;
        (identity == pinned.identity()).then_some(listed)
    }
}

impl CheckoutReader {
    /// When the Store holds every file of the projection a capture expects, one
    /// found to hold its expected content is not observed, unless its chunks
    /// already were (`ReadContent::Chunk`): its entry names content already
    /// admitted, like a trusted file's.
    pub fn with_expected_stored(mut self, stored: bool) -> Self {
        self.expected_stored = stored;
        self
    }

    /// `listings`, taken since the capture read its base, for its first pass.
    pub fn with_listings(mut self, listings: Option<Listings>) -> Self {
        self.listings = listings;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = max_entries;
        self
    }

    pub fn open(root: impl AsRef<Path>, expected_identity: Option<&str>) -> io::Result<Self> {
        let root = std::path::absolute(root)?;
        if root.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(invalid("checkout path contains parent traversal"));
        }
        // Pinning walks every component without following links and refuses
        // a symlink or reparse point at any of them, the checkout included.
        // Only when it fails are the components inspected again, to report a
        // link or reparse ancestor as such.
        let directory = match PinnedDirectory::open(&root) {
            Ok(directory) => directory,
            Err(error) => {
                let mut ancestor = PathBuf::new();
                for part in root.components() {
                    ancestor.push(part);
                    if matches!(part, Component::Normal(_)) {
                        let Ok(metadata) = fs::symlink_metadata(&ancestor) else {
                            break;
                        };
                        if metadata.file_type().is_symlink() || has_reparse_point(&metadata) {
                            return Err(invalid("checkout ancestor is a symlink or reparse point"));
                        }
                    }
                }
                return Err(error);
            }
        };
        if expected_identity.is_some_and(|expected| expected != directory.identity_token()) {
            return Err(invalid("checkout filesystem identity changed"));
        }
        Ok(Self {
            root,
            directory,
            expected_stored: false,
            listings: None,
            max_entries: MAX_CHECKOUT_ENTRIES,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    /// The checkout that holds this folder, and the `file` named in it: the nearest
    /// one up with a `.layrs`. Refused if something between them moved meanwhile;
    /// `confirm` tells whether the checkout itself is still at its path.
    pub fn holder(mut self, file: Option<&OsStr>) -> io::Result<Option<Self>> {
        if let Some(file) = file {
            let named = self.directory.held(file)?;
            named.ok_or_else(|| moved(&self.root.join(file)))?;
        }
        let Some(found) = self.directory.nearest_with(".layrs")? else {
            return Ok(None);
        };
        self.root = found.display_path().to_path_buf();
        self.directory = found;
        Ok(Some(self))
    }
    pub fn identity(&self) -> String {
        self.directory.identity_token()
    }
    pub(crate) fn pinned(&self) -> &PinnedDirectory {
        &self.directory
    }
    pub(crate) fn into_pinned(self) -> PinnedDirectory {
        self.directory
    }

    /// Checks that `path` still names this pinned checkout with `expected`
    /// identity, as `open(path, expected)` would, without opening it again
    /// when `path` is this checkout's own root (the handle is checked at
    /// its path instead). Another path is opened.
    pub fn confirm(&self, path: impl AsRef<Path>, expected: Option<&str>) -> io::Result<()> {
        let path = std::path::absolute(path)?;
        if path != self.root {
            return Self::open(path, expected).map(drop);
        }
        if expected.is_some_and(|expected| expected != self.directory.identity_token()) {
            return Err(invalid("checkout filesystem identity changed"));
        }
        self.directory.verify_path_identity()
    }

    /// Metadata-only probe for directory-to-leaf writes. Ignored descendants
    /// must not disappear from previews merely because normal capture skips
    /// their bytes. The materializer will refuse nonempty obstructing folders.
    pub fn untracked_obstructions(
        &self,
        known: &dyn Tracked,
        after: &[CheckoutProjectionEntry],
    ) -> io::Result<Vec<String>> {
        let mut pending = Vec::new();
        for path in after.iter().map(|entry| &entry.path) {
            match fs::symlink_metadata(self.root.join(path)) {
                Ok(metadata) if metadata.is_dir() && !has_reparse_point(&metadata) => {
                    let (parent, name) = self.directory.existing_parent(Path::new(path))?;
                    pending.push((
                        path.clone(),
                        parent.open_child_for_traversal(&name)?,
                        0usize,
                    ));
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        let mut visited = 0usize;
        let mut collisions = Vec::new();
        while let Some((relative, directory, depth)) = pending.pop() {
            if depth > MAX_CHECKOUT_DEPTH {
                return Err(invalid("checkout obstruction depth limit exceeded"));
            }
            directory.verify_path_identity()?;
            let names = list(&self.root.join(&relative), self.max_entries);
            for name in names.map_err(|error| named(error, &relative))? {
                visited += 1;
                if visited > self.max_entries {
                    return Err(invalid("checkout obstruction entry limit exceeded"));
                }
                let path = format!("{relative}/{name}");
                if !known.contains(&path) && !known.holds_below(&format!("{path}/")) {
                    collisions.push(path);
                    continue;
                }
                let metadata = fs::symlink_metadata(self.root.join(&path))?;
                if metadata.is_dir() && !has_reparse_point(&metadata) {
                    pending.push((
                        path,
                        directory.open_child_for_traversal(name.as_ref())?,
                        depth + 1,
                    ));
                }
            }
            directory.verify_path_identity()?;
        }
        self.directory.verify_path_identity()?;
        collisions.sort();
        collisions.dedup();
        Ok(collisions)
    }

    /// `entries` with their content, all in memory, if each is still as it was
    /// observed.
    pub fn read_observed(
        &self,
        entries: &[CheckoutProjectionEntry],
    ) -> io::Result<Vec<CheckoutEntry>> {
        let read = |entry: &CheckoutProjectionEntry| {
            let path = entry.path.clone();
            let content = self.read_entry(entry, &self.root.join(&path));
            let content = content.map_err(|error| named(error, &path))?;
            Ok(CheckoutEntry { path, content })
        };
        entries.iter().map(read).collect()
    }

    fn read_entry(
        &self,
        entry: &CheckoutProjectionEntry,
        disk: &Path,
    ) -> io::Result<CheckoutContent> {
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => {
                // Its bytes prove it: the folders above it need no check.
                let file = match self.directory.open_relative_for_read(entry.path.as_ref()) {
                    // Something else took its place.
                    Err(_) if !fs::symlink_metadata(disk)?.is_file() => return Err(unstable()),
                    opened => opened?,
                };
                let mut bytes = Vec::new();
                file.take(byte_length + 1).read_to_end(&mut bytes)?;
                if bytes.len() as u64 != *byte_length || FileId::from_bytes(&bytes) != *file_id {
                    return Err(unstable());
                }
                let executable = *executable;
                Ok(CheckoutContent::File { bytes, executable })
            }
            CheckoutProjectionContent::Symlink { target }
                if fs::symlink_metadata(disk)?.is_symlink()
                    && fs::read_link(disk)?.to_str() == Some(target) =>
            {
                let target = target.clone();
                Ok(CheckoutContent::Symlink { target })
            }
            _ => Err(unstable()),
        }
    }
}

fn not_utf8(name: std::ffi::OsString) -> io::Error {
    invalid(&format!("a name is not UTF-8: {}", name.to_string_lossy()))
}

fn list(path: &Path, limit: usize) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let name = entry?.file_name().into_string().map_err(not_utf8)?;
        if names.len() >= limit {
            return Err(invalid("checkout directory entry limit exceeded"));
        }
        names.push(name);
    }
    names.sort();
    Ok(names)
}
/// Sorted names with the entry's own (non-following) metadata from the
/// directory enumeration: on Windows no extra open per entry.
pub(super) fn list_with_metadata(
    path: &Path,
    limit: usize,
) -> io::Result<Vec<(String, fs::Metadata)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().into_string().map_err(not_utf8)?;
        if entries.len() >= limit {
            return Err(invalid("checkout directory entry limit exceeded"));
        }
        match entry.metadata() {
            Ok(metadata) => entries.push((name, metadata)),
            // Deleted since it was listed: as if it had been just before.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}
fn same_metadata(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.len() == b.len()
        && a.modified().ok() == b.modified().ok()
        && a.created().ok() == b.created().ok()
        && a.file_type() == b.file_type()
        && a.permissions() == b.permissions()
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
/// `error`, which says where in the checkout it was met. What was listed and is
/// gone changed.
fn named(error: io::Error, path: &str) -> io::Error {
    let error = match error.kind() {
        io::ErrorKind::NotFound => unstable(),
        _ => error,
    };
    io::Error::new(error.kind(), format!("{}: {error}", shown(path)))
}
/// `named`, for the listed entry `path`, at `disk`. The listing's metadata
/// classifies each name without another path stat: if the entry changed kind
/// since, or is gone (a folder deleted while the walk ran), the pass is unstable
/// (retried), as a fresh stat would have classified it differently.
fn entry_error(error: io::Error, disk: &Path, path: &str, listed: &fs::Metadata) -> io::Error {
    let changed = match fs::symlink_metadata(disk) {
        Ok(fresh) => fresh.file_type() != listed.file_type(),
        Err(gone) => gone.kind() == io::ErrorKind::NotFound,
    };
    named(if changed { unstable() } else { error }, path)
}
fn unstable() -> io::Error {
    let why = "changed while it was read: run the command again, or stop what writes it";
    io::Error::new(io::ErrorKind::WouldBlock, why)
}
pub(super) fn executable(metadata: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_checkout_holds_so_many_entries() {
        assert!(check_entries(MAX_CHECKOUT_ENTRIES).is_ok());
        let error = check_entries(MAX_CHECKOUT_ENTRIES + 1).unwrap_err();
        assert_eq!(error.to_string(), "checkout entry limit exceeded");
    }

    #[test]
    fn a_listing_that_no_longer_fits_is_not_kept() {
        let disk = Path::new(env!("CARGO_MANIFEST_DIR"));
        let entries = list_with_metadata(disk, 100).unwrap().len();
        let listings = Listings {
            room: (2 * entries - 1).into(),
            ..Listings::default()
        };
        let identity = listings.identify(disk).unwrap();
        for folder in ["first", "second"] {
            assert!(!listings.is_full());
            let listed = list_with_metadata(disk, 100).unwrap();
            listings.keep(folder, (identity, listed));
        }
        assert!(listings.is_full() && listings.identify(disk).is_none());
        let pinned = PinnedDirectory::open(disk).unwrap();
        assert_eq!(listings.take("first", &pinned).unwrap().len(), entries);
        assert!(listings.take("second", &pinned).is_none());
    }
}
