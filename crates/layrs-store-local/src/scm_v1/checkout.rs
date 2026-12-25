//! Read-only acquisition of checkout bytes through pinned directory handles.
//! No content is read through symlinks; a link is captured as its target text.
use crate::secure_fs::PinnedDirectory;
mod projection;
mod streaming;
pub use projection::{
    CheckoutProjectionContent, CheckoutProjectionEntry, SortedPaths, Tracked,
    known_projection_tree_id, projection_tree_id, remember_projection_tree_id,
    validate_observed_projection, validate_streaming_projection,
};
use std::{
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
pub use streaming::{TrustedCapture, TrustedFile};

#[derive(Clone, Copy, Debug)]
pub struct CheckoutLimits {
    pub max_entries: usize,
    pub max_depth: usize,
    pub max_file_bytes: usize,
    pub max_total_bytes: usize,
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
    /// When the Store holds every file of the projection a capture expects,
    /// a file read again and found to hold its expected content needs no
    /// manifest and its chunk is not observed: its entry names content
    /// already admitted, like a trusted file's.
    pub fn with_expected_stored(mut self, stored: bool) -> Self {
        self.expected_stored = stored;
        self
    }

    /// `listings`, taken since the capture read its base, for its first pass.
    pub fn with_listings(mut self, listings: Option<Listings>) -> Self {
        self.listings = listings;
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
                        if metadata.file_type().is_symlink() || reparse(&metadata) {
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
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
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
    pub fn untracked_obstructions_projection(
        &self,
        before: &[CheckoutProjectionEntry],
        after: &[CheckoutProjectionEntry],
        limits: CheckoutLimits,
    ) -> io::Result<Vec<String>> {
        validate_streaming_projection(before)?;
        validate_streaming_projection(after)?;
        self.untracked_obstruction_paths(
            before.iter().map(|e| e.path.as_str()).collect(),
            after.iter().map(|e| e.path.as_str()).collect(),
            limits,
        )
    }

    fn untracked_obstruction_paths(
        &self,
        known: std::collections::BTreeSet<&str>,
        after: Vec<&str>,
        limits: CheckoutLimits,
    ) -> io::Result<Vec<String>> {
        let mut pending = Vec::new();
        for entry in after {
            let path = self.root.join(entry);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() && !reparse(&metadata) => {
                    let (parent, name) = self.directory.existing_parent(Path::new(entry))?;
                    pending.push((
                        entry.to_owned(),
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
            if depth > limits.max_depth.min(128) {
                return Err(invalid("checkout obstruction depth limit exceeded"));
            }
            directory.verify_path_identity()?;
            for name in list(&self.root.join(&relative), limits.max_entries)? {
                visited += 1;
                if visited > limits.max_entries {
                    return Err(invalid("checkout obstruction entry limit exceeded"));
                }
                let path = format!("{relative}/{name}");
                let prefix = format!("{path}/");
                let tracked = known.contains(path.as_str())
                    || known
                        .range(prefix.as_str()..)
                        .next()
                        .is_some_and(|p| p.starts_with(&prefix));
                if !tracked {
                    collisions.push(path);
                    continue;
                }
                let metadata = fs::symlink_metadata(self.root.join(&path))?;
                if metadata.is_dir() && !reparse(&metadata) {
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

    /// Entries of this checkout that `kept` (a projection holding its
    /// content) does not hold: what deleting the whole folder would lose,
    /// such as what `.layrsignore` or `.git` keeps out of a capture. Folders
    /// holding kept paths are walked; any other non-empty folder is named
    /// once, without walking it. The checkout's own `.layrs` marker (that
    /// exact name) is not an entry. Stops at `report` entries.
    pub fn entries_outside(
        &self,
        kept: &[CheckoutProjectionEntry],
        limits: CheckoutLimits,
        report: usize,
    ) -> io::Result<Vec<String>> {
        validate_streaming_projection(kept)?;
        let known: std::collections::BTreeSet<&str> =
            kept.iter().map(|entry| entry.path.as_str()).collect();
        let mut outside = Outside {
            root: &self.root,
            known,
            limits,
            report,
            visited: 0,
            found: Vec::new(),
        };
        outside.walk(&self.directory, "", 0)?;
        self.directory.verify_path_identity()?;
        Ok(outside.found)
    }

    /// Two matching bounded scans provide an optimistic stable capture. A live
    /// application must still coordinate its own multi-file transactions.
    pub fn capture(&self, limits: CheckoutLimits) -> io::Result<Vec<CheckoutEntry>> {
        self.capture_tracked(limits, &std::collections::BTreeSet::new())
    }
    pub fn capture_tracked(
        &self,
        limits: CheckoutLimits,
        tracked: &std::collections::BTreeSet<String>,
    ) -> io::Result<Vec<CheckoutEntry>> {
        self.capture_tracked_with_progress(limits, tracked, &mut || Ok(()))
    }
    pub(crate) fn capture_tracked_with_progress(
        &self,
        limits: CheckoutLimits,
        tracked: &std::collections::BTreeSet<String>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Vec<CheckoutEntry>> {
        let mut previous = None;
        for _ in 0..3 {
            progress()?;
            match self.scan(limits, tracked, progress) {
                Ok(current) => {
                    if previous.as_ref() == Some(&current) {
                        return Ok(current);
                    }
                    previous = Some(current);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    previous = None;
                }
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "checkout changed during capture; retry after writes settle",
        ))
    }

    fn scan(
        &self,
        limits: CheckoutLimits,
        tracked: &std::collections::BTreeSet<String>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<Vec<CheckoutEntry>> {
        self.directory.verify_path_identity()?;
        let mut state = Scan {
            progress,
            ignored: super::checkout_ignore::IgnoreRules::load(&self.directory)?,
            tracked,
            limits,
            entries: Vec::new(),
            visited: 0,
            bytes: 0,
        };
        state.walk(&self.directory, &self.root, "", 0)?;
        state.entries.sort_by(|a, b| a.path.cmp(&b.path));
        super::checkout_paths::validate(&state.entries)?;
        self.directory.verify_path_identity()?;
        Ok(state.entries)
    }
}

/// `CheckoutReader::entries_outside`'s walk.
struct Outside<'a> {
    root: &'a Path,
    known: std::collections::BTreeSet<&'a str>,
    limits: CheckoutLimits,
    report: usize,
    visited: usize,
    found: Vec<String>,
}
impl Outside<'_> {
    fn walk(
        &mut self,
        directory: &PinnedDirectory,
        relative: &str,
        depth: usize,
    ) -> io::Result<()> {
        if depth > self.limits.max_depth.min(128) {
            return Err(invalid("checkout depth limit exceeded"));
        }
        directory.verify_path_identity()?;
        let disk = self.root.join(relative);
        for name in list(&disk, self.limits.max_entries)? {
            if self.found.len() >= self.report {
                return Ok(());
            }
            // Only the exact marker: on a case-sensitive volume, a `.LAYRS`
            // beside it is an ordinary entry the capture keeps out.
            if relative.is_empty() && name == ".layrs" {
                continue;
            }
            self.visited += 1;
            if self.visited > self.limits.max_entries {
                return Err(invalid("checkout entry limit exceeded"));
            }
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if self.known.contains(path.as_str()) {
                continue;
            }
            let prefix = format!("{path}/");
            let holds_kept = self
                .known
                .range(prefix.as_str()..)
                .next()
                .is_some_and(|kept| kept.starts_with(&prefix));
            if holds_kept {
                let child = directory.open_child_for_traversal(name.as_ref())?;
                self.walk(&child, &path, depth + 1)?;
                continue;
            }
            let metadata = fs::symlink_metadata(disk.join(&name))?;
            let empty_folder = metadata.is_dir()
                && !reparse(&metadata)
                && fs::read_dir(disk.join(&name))?.next().is_none();
            if !empty_folder {
                self.found.push(path);
            }
        }
        directory.verify_path_identity()
    }
}

struct Scan<'a> {
    progress: &'a mut dyn FnMut() -> io::Result<()>,
    ignored: super::checkout_ignore::IgnoreRules,
    tracked: &'a std::collections::BTreeSet<String>,
    limits: CheckoutLimits,
    entries: Vec<CheckoutEntry>,
    visited: usize,
    bytes: usize,
}
impl Scan<'_> {
    fn walk(
        &mut self,
        directory: &PinnedDirectory,
        disk: &Path,
        relative: &str,
        depth: usize,
    ) -> io::Result<()> {
        if depth > self.limits.max_depth.min(128) {
            return Err(invalid("checkout depth limit exceeded"));
        }
        directory.verify_path_identity()?;
        let before = list(disk, self.limits.max_entries)?;
        for name in &before {
            (self.progress)()?;
            if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
                continue;
            }
            self.visited += 1;
            if self.visited > self.limits.max_entries {
                return Err(invalid("checkout entry limit exceeded"));
            }
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            // Validate even empty directories and prevent normalization collisions.
            let canonical =
                layrs_core::scm::RepoPath::parse(&path).map_err(|e| invalid(&e.to_string()))?;
            if canonical.as_str() != path {
                return Err(invalid("checkout path is not canonical NFC"));
            }
            let full = disk.join(name);
            let metadata = fs::symlink_metadata(&full)?;
            let prefix = format!("{path}/");
            let tracked = self.tracked.contains(&path)
                || self
                    .tracked
                    .range(prefix.clone()..)
                    .next()
                    .is_some_and(|p| p.starts_with(&prefix));
            if !tracked
                && self.ignored.ignores(&path, metadata.is_dir())
                && !(metadata.is_dir() && self.ignored.has_exceptions)
            {
                continue;
            }
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&full)?;
                let target = target
                    .to_str()
                    .ok_or_else(|| invalid("symlink target is not UTF-8"))?
                    .to_owned();
                if target.len() > self.limits.max_file_bytes {
                    return Err(invalid("symlink target exceeds limit"));
                }
                if !same_metadata(&metadata, &fs::symlink_metadata(&full)?)
                    || fs::read_link(&full)?.to_str() != Some(&target)
                {
                    return Err(unstable());
                }
                self.add(path, CheckoutContent::Symlink { target })?;
            } else if metadata.is_dir() {
                let child = directory.open_child_for_traversal(name.as_ref())?;
                self.walk(&child, &full, &path, depth + 1)?;
            } else if metadata.is_file() {
                let mut file = directory.open_file(name.as_ref())?;
                let first = file.file().metadata()?;
                if first.len() > self.limits.max_file_bytes as u64
                    || first.len() > self.limits.max_total_bytes.saturating_sub(self.bytes) as u64
                {
                    return Err(invalid("checkout byte limit exceeded"));
                }
                let mut bytes = Vec::new();
                file.file_mut()
                    .take(self.limits.max_file_bytes.saturating_add(1) as u64)
                    .read_to_end(&mut bytes)?;
                let reopened = directory.open_file(name.as_ref())?;
                if !file.same_file(&reopened)
                    || !same_metadata(&first, &file.file().metadata()?)
                    || !same_metadata(&first, &reopened.file().metadata()?)
                    || bytes.len() as u64 != first.len()
                {
                    return Err(unstable());
                }
                self.add(
                    path,
                    CheckoutContent::File {
                        bytes,
                        executable: executable(&first),
                    },
                )?;
            } else {
                return Err(invalid("unsupported checkout filesystem entry"));
            }
        }
        directory.verify_path_identity()?;
        if list(disk, self.limits.max_entries)? != before {
            return Err(unstable());
        }
        Ok(())
    }

    fn add(&mut self, path: String, content: CheckoutContent) -> io::Result<()> {
        let count = match &content {
            CheckoutContent::File { bytes, .. } => bytes.len(),
            CheckoutContent::Symlink { target } => target.len(),
        };
        self.bytes = self
            .bytes
            .checked_add(count)
            .ok_or_else(|| invalid("checkout size overflow"))?;
        if self.bytes > self.limits.max_total_bytes {
            return Err(invalid("checkout byte limit exceeded"));
        }
        self.entries.push(CheckoutEntry { path, content });
        Ok(())
    }
}

fn list(path: &Path, limit: usize) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| invalid("checkout filename is not UTF-8"))?;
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
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| invalid("checkout filename is not UTF-8"))?;
        if entries.len() >= limit {
            return Err(invalid("checkout directory entry limit exceeded"));
        }
        entries.push((name, entry.metadata()?));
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
fn unstable() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "checkout changed during capture")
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

/// Hash the complete physical projection without choosing a chunk layout.
pub fn entries_tree_id(entries: &[CheckoutEntry]) -> io::Result<layrs_core::scm::TreeId> {
    use layrs_core::scm::{FileId, RepoPath, Symlink, TreeEntryTarget};
    let mut root = std::collections::BTreeMap::new();
    let mut total = 0usize;
    if entries.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
        return Err(invalid("checkout entry limit exceeded"));
    }
    for entry in entries {
        // A valid path is its own canonical form (`parse` keeps it as is).
        RepoPath::check(&entry.path).map_err(|e| invalid(&e.to_string()))?;
        let parts: Vec<&str> = entry.path.split('/').collect();
        if parts.len() > 128
            || parts
                .iter()
                .any(|p| p.eq_ignore_ascii_case(".layrs") || p.eq_ignore_ascii_case(".git"))
        {
            return Err(invalid("invalid checkout projection path"));
        }
        let (target, executable, bytes) = match &entry.content {
            CheckoutContent::File { bytes, executable } => (
                TreeEntryTarget::file(FileId::from_bytes(bytes)),
                *executable,
                bytes.len(),
            ),
            CheckoutContent::Symlink { target } => (
                TreeEntryTarget::symlink(
                    Symlink::new(target)
                        .map_err(|e| invalid(&e.to_string()))?
                        .id()
                        .clone(),
                ),
                false,
                target.len(),
            ),
        };
        total = total
            .checked_add(bytes)
            .ok_or_else(|| invalid("checkout size overflow"))?;
        if bytes > 64 * 1024 * 1024 || total > 256 * 1024 * 1024 {
            return Err(invalid("checkout byte limit exceeded"));
        }
        insert_projection(&mut root, &parts, Projection::Leaf(target, executable))?;
    }
    hash_projection(root)
}

/// Names borrow the projection's paths.
enum Projection<'a> {
    Directory(std::collections::BTreeMap<&'a str, Projection<'a>>),
    Leaf(layrs_core::scm::TreeEntryTarget, bool),
}
fn insert_projection<'a>(
    directory: &mut std::collections::BTreeMap<&'a str, Projection<'a>>,
    parts: &[&'a str],
    value: Projection<'a>,
) -> io::Result<()> {
    if parts.len() == 1 {
        if directory.insert(parts[0], value).is_some() {
            return Err(invalid("duplicate checkout projection path"));
        }
        return Ok(());
    }
    match directory
        .entry(parts[0])
        .or_insert_with(|| Projection::Directory(Default::default()))
    {
        Projection::Directory(children) => insert_projection(children, &parts[1..], value),
        Projection::Leaf(..) => Err(invalid("file/directory projection collision")),
    }
}
fn hash_projection(
    directory: std::collections::BTreeMap<&str, Projection<'_>>,
) -> io::Result<layrs_core::scm::TreeId> {
    use layrs_core::scm::{RepoPathComponent, Tree, TreeEntry, TreeEntryTarget};
    let mut entries = Vec::new();
    for (name, value) in directory {
        let (target, executable) = match value {
            Projection::Directory(children) => {
                (TreeEntryTarget::tree(hash_projection(children)?), false)
            }
            Projection::Leaf(target, executable) => (target, executable),
        };
        entries.push(TreeEntry::new(
            RepoPathComponent::parse(name).map_err(|e| invalid(&e.to_string()))?,
            target,
            executable,
        ));
    }
    Ok(Tree::new(entries)
        .map_err(|e| invalid(&e.to_string()))?
        .id()
        .clone())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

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
