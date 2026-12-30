use super::*;
use layrs_core::scm::{FileId, Symlink, TreeEntryTarget, TreeId};
use serde::{Deserialize, Serialize};

/// Physical checkout identity without retaining file content in memory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum CheckoutProjectionContent {
    File {
        file_id: FileId,
        byte_length: u64,
        executable: bool,
    },
    Symlink {
        target: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutProjectionEntry {
    pub path: String,
    pub content: CheckoutProjectionContent,
}

impl From<&CheckoutEntry> for CheckoutProjectionEntry {
    fn from(entry: &CheckoutEntry) -> Self {
        Self {
            path: entry.path.clone(),
            content: match &entry.content {
                CheckoutContent::File { bytes, executable } => CheckoutProjectionContent::File {
                    file_id: FileId::from_bytes(bytes),
                    byte_length: bytes.len() as u64,
                    executable: *executable,
                },
                CheckoutContent::Symlink { target } => CheckoutProjectionContent::Symlink {
                    target: target.clone(),
                },
            },
        }
    }
}

/// The paths a scan treats as tracked (those of the base projection): kept
/// even where ignore rules would skip them.
pub trait Tracked: Sync {
    fn contains(&self, path: &str) -> bool;
    /// Whether some tracked path is below `folder/` (`below` ends with `/`).
    fn holds_below(&self, below: &str) -> bool;
}

impl Tracked for std::collections::BTreeSet<String> {
    fn contains(&self, path: &str) -> bool {
        std::collections::BTreeSet::contains(self, path)
    }

    fn holds_below(&self, below: &str) -> bool {
        self.range::<str, _>((std::ops::Bound::Included(below), std::ops::Bound::Unbounded))
            .next()
            .is_some_and(|path| path.starts_with(below))
    }
}

/// A projection's paths, strictly sorted by bytes (checked when made),
/// answered by binary search: no copy of every path.
#[derive(Clone, Copy)]
pub struct SortedPaths<'a>(&'a [CheckoutProjectionEntry]);

impl<'a> SortedPaths<'a> {
    /// `entries`' paths, if strictly sorted.
    pub fn new(entries: &'a [CheckoutProjectionEntry]) -> Option<Self> {
        entries
            .windows(2)
            .all(|pair| pair[0].path < pair[1].path)
            .then_some(Self(entries))
    }
}

impl<'a> SortedPaths<'a> {
    /// The FileId of the file at `path`.
    pub(super) fn file_id(&self, path: &str) -> Option<&'a FileId> {
        let at = self
            .0
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok()?;
        match &self.0[at].content {
            CheckoutProjectionContent::File { file_id, .. } => Some(file_id),
            CheckoutProjectionContent::Symlink { .. } => None,
        }
    }
}

impl Tracked for SortedPaths<'_> {
    fn contains(&self, path: &str) -> bool {
        self.0
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .is_ok()
    }

    fn holds_below(&self, below: &str) -> bool {
        let first = self.0.partition_point(|entry| entry.path.as_str() < below);
        self.0
            .get(first)
            .is_some_and(|entry| entry.path.starts_with(below))
    }
}

pub fn validate_streaming_projection(entries: &[CheckoutProjectionEntry]) -> io::Result<()> {
    // Path validation is content-independent; do not allocate placeholder file
    // buffers or duplicate the platform's case/device-name rules.
    super::super::checkout_paths::validate_paths(
        entries.iter().map(|e| e.path.as_str()),
        cfg!(windows),
    )
}

/// What a read-only observation (`status`) checks of a projection it never
/// records: every rule `projection_tree_id` applies before building Trees
/// (paths, entry count, depth, symlink targets, total size), without building
/// them.
pub fn validate_observed_projection(entries: &[CheckoutProjectionEntry]) -> io::Result<()> {
    if entries.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
        return Err(invalid("checkout entry limit exceeded"));
    }
    validate_streaming_projection(entries)?;
    let mut total = 0u64;
    for entry in entries {
        if entry.path.split('/').count() > 128 {
            return Err(invalid("invalid checkout projection path"));
        }
        let length = match &entry.content {
            CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
            CheckoutProjectionContent::Symlink { target } => {
                Symlink::new(target).map_err(|e| invalid(&format!("{}: {e}", entry.path)))?;
                target.len() as u64
            }
        };
        total = total
            .checked_add(length)
            .ok_or_else(|| invalid("checkout size overflow"))?;
    }
    Ok(())
}

/// `validate_observed_projection(entries)` when `valid` passed it (a
/// projection read from an admitted Step, as the scan trusts when it finds
/// one unchanged): only what `entries` adds or changes is checked, against
/// all of `entries` (`checkout_paths::validate_added_paths`). Both are
/// sorted by path; a `valid` that is not is checked in full.
pub fn validate_observed_projection_beside(
    entries: &[CheckoutProjectionEntry],
    valid: &[CheckoutProjectionEntry],
) -> io::Result<()> {
    if valid.windows(2).any(|pair| pair[0].path >= pair[1].path) {
        return validate_observed_projection(entries);
    }
    if entries.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
        return Err(invalid("checkout entry limit exceeded"));
    }
    let mut added = Vec::new();
    let mut total = 0u64;
    let mut position = 0;
    for entry in entries {
        while valid
            .get(position)
            .is_some_and(|old| old.path.as_str() < entry.path.as_str())
        {
            position += 1;
        }
        let old = valid.get(position).filter(|old| old.path == entry.path);
        if old.is_none() {
            if entry.path.split('/').count() > 128 {
                return Err(invalid("invalid checkout projection path"));
            }
            added.push(entry.path.as_str());
        }
        let length = match &entry.content {
            CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
            CheckoutProjectionContent::Symlink { target } => {
                if old.is_none_or(|old| old.content != entry.content) {
                    Symlink::new(target).map_err(|e| invalid(&format!("{}: {e}", entry.path)))?;
                }
                target.len() as u64
            }
        };
        total = total
            .checked_add(length)
            .ok_or_else(|| invalid("checkout size overflow"))?;
    }
    let current: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    let valid: Vec<&str> = valid.iter().map(|entry| entry.path.as_str()).collect();
    super::super::checkout_paths::validate_added_paths(&current, &valid, &added, cfg!(windows))
}

/// Content fingerprint of a projection (every path, kind, id, flag and
/// length, unambiguously framed): the key of `projection_tree_id`'s memo.
/// Fixed slices of entries are hashed on a few threads, then their digests
/// in order (the value depends on the entries only, not on the threads).
fn projection_fingerprint(entries: &[CheckoutProjectionEntry]) -> [u8; 32] {
    const SLICE: usize = 8_192;
    let slices: Vec<&[CheckoutProjectionEntry]> = entries.chunks(SLICE).collect();
    let threads = crate::parallelism().clamp(1, 8).min(slices.len());
    let digests: Vec<[u8; 32]> = if threads <= 1 {
        slices
            .iter()
            .map(|slice| slice_fingerprint(slice))
            .collect()
    } else {
        let per_thread = slices.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let handles: Vec<_> = slices
                .chunks(per_thread)
                .map(|group| {
                    scope.spawn(move || {
                        group
                            .iter()
                            .map(|slice| slice_fingerprint(slice))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| match handle.join() {
                    Ok(digests) => digests,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        })
    };
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(entries.len() as u64).to_le_bytes());
    for digest in &digests {
        hasher.update(digest);
    }
    *hasher.finalize().as_bytes()
}

/// One slice's framed stream, hashed in large blocks: one `update` per tiny
/// field costs more than hashing the whole stream.
fn slice_fingerprint(entries: &[CheckoutProjectionEntry]) -> [u8; 32] {
    const BLOCK: usize = 64 * 1024;
    let mut hasher = blake3::Hasher::new();
    let mut stream = Vec::with_capacity(BLOCK + 512);
    for entry in entries {
        stream.extend_from_slice(&(entry.path.len() as u64).to_le_bytes());
        stream.extend_from_slice(entry.path.as_bytes());
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => {
                stream.extend_from_slice(&[1, u8::from(*executable)]);
                stream.extend_from_slice(&(file_id.as_str().len() as u64).to_le_bytes());
                stream.extend_from_slice(file_id.as_str().as_bytes());
                stream.extend_from_slice(&byte_length.to_le_bytes());
            }
            CheckoutProjectionContent::Symlink { target } => {
                stream.push(2);
                stream.extend_from_slice(&(target.len() as u64).to_le_bytes());
                stream.extend_from_slice(target.as_bytes());
            }
        }
        if stream.len() >= BLOCK {
            hasher.update(&stream);
            stream.clear();
        }
    }
    hasher.update(&stream);
    *hasher.finalize().as_bytes()
}

fn projection_memo() -> &'static std::sync::Mutex<std::collections::HashMap<[u8; 32], TreeId>> {
    static MEMO: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<[u8; 32], TreeId>>,
    > = std::sync::OnceLock::new();
    MEMO.get_or_init(Default::default)
}

/// The Tree of `entries` when this process already computed or recorded it
/// (`remember_projection_tree_id`), without computing it.
pub fn known_projection_tree_id(entries: &[CheckoutProjectionEntry]) -> Option<TreeId> {
    let key = projection_fingerprint(entries);
    projection_memo()
        .lock()
        .ok()
        .and_then(|memo| memo.get(&key).cloned())
}

/// Records that `entries` is a valid projection whose Tree is `tree` (as
/// `projection_tree_id` would compute), e.g. from a projection cache entry
/// written with its computed Tree. Bounded; forgotten when the process ends.
pub fn remember_projection_tree_id(entries: &[CheckoutProjectionEntry], tree: &TreeId) {
    let key = projection_fingerprint(entries);
    if let Ok(mut memo) = projection_memo().lock() {
        if memo.len() >= 64 {
            memo.clear();
        }
        memo.insert(key, tree.clone());
    }
}

/// The Tree of `entries`, checked as `validate_observed_projection` does. Empty
/// directories are absent from it.
/// Memoized by content within a process: a transition validates the same
/// before/after projections several times.
pub fn projection_tree_id(entries: &[CheckoutProjectionEntry]) -> io::Result<TreeId> {
    let key = projection_fingerprint(entries);
    if let Some(tree) = projection_memo()
        .lock()
        .ok()
        .and_then(|memo| memo.get(&key).cloned())
    {
        crate::perf::count("projection.tree_id_memo", 1);
        return Ok(tree);
    }
    let tree = projection_tree_id_uncached(entries)?;
    remember_projection_tree_id(entries, &tree);
    Ok(tree)
}

fn projection_tree_id_uncached(entries: &[CheckoutProjectionEntry]) -> io::Result<TreeId> {
    let _span = crate::perf::span("projection.tree_id");
    if entries.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
        return Err(invalid("checkout entry limit exceeded"));
    }
    validate_streaming_projection(entries)?;
    let mut root = std::collections::BTreeMap::new();
    let mut total = 0u64;
    for entry in entries {
        // Validated above; a valid path is its own canonical form.
        let parts: Vec<&str> = entry.path.split('/').collect();
        if parts.len() > 128 {
            return Err(invalid("invalid checkout projection path"));
        }
        let (target, executable, length) = match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => (
                TreeEntryTarget::file(file_id.clone()),
                *executable,
                *byte_length,
            ),
            CheckoutProjectionContent::Symlink { target } => (
                TreeEntryTarget::symlink(
                    Symlink::new(target)
                        .map_err(|e| invalid(&e.to_string()))?
                        .id()
                        .clone(),
                ),
                false,
                target.len() as u64,
            ),
        };
        // Sizes are logical here (ADR 0027): content streams elsewhere.
        total = total
            .checked_add(length)
            .ok_or_else(|| invalid("checkout size overflow"))?;
        insert_projection(&mut root, &parts, Projection::Leaf(target, executable))?;
    }
    hash_projection(root)
}

/// Names borrow the projection's paths.
enum Projection<'a> {
    Directory(std::collections::BTreeMap<&'a str, Projection<'a>>),
    Leaf(TreeEntryTarget, bool),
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
) -> io::Result<TreeId> {
    use layrs_core::scm::{RepoPathComponent, Tree, TreeEntry};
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
