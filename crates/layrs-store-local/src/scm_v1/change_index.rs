//! Per-Worktree change index (ADR 0025, "Détection des changements"): a cache
//! that lets a capture recognise an unchanged regular file from its directory
//! listing metadata without reopening it, like git's index.
//!
//! An entry only ever records content that was proven: hashed by a capture
//! (recorded while it is accepted, every entry bound to the projection of the
//! Tree it builds, so trusted only once that Tree is admitted and its
//! projection supplied again), or written by a materialization, which held the
//! file with exclusive write sharing or, on Unix, dated it and then read it
//! back. It is trusted again only when the listed stat key is identical and the
//! file's modification time precedes the moment of proof by at least the
//! volume's timestamp margin (otherwise the entry is "racy", as in git, and the
//! file is read again). A missing or unreadable index is treated as empty
//! (everything is read).
//!
//! An index may be bound to the checkout projection of one root Tree: an entry
//! whose FileId, length and executable bit equal that projection's entry is
//! written without them, and the file records the Tree and a digest of the
//! exact projection compared against. Such an entry is trusted only once that
//! very projection is supplied again (`resolve`); until then its file is read,
//! as for an entry that does not exist.
use super::checkout::CheckoutProjectionEntry;
use super::derived_cache::change_index::{self as table, Presence, Stored};
use super::status_view::{self, Proof};
use layrs_core::scm::{FileId, TreeId, WorktreeId};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;

mod codec;
mod projection;
mod stat;
#[cfg(test)]
mod tests;

use projection::ProjectionCursor;
pub use projection::projection_digest;
pub(crate) use stat::margin_nanos;
pub use stat::{StatKey, nanos, now};

/// Bound on what a corrupt or hostile file can make a capture allocate.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexEntry {
    pub file_id: FileId,
    pub length: u64,
    pub executable: bool,
    pub stat: StatKey,
    /// When this content was proven (nanoseconds since the Unix epoch),
    /// taken no later than the observation that produced `stat`.
    pub verified_at: i64,
    /// Native file number of a virtual placeholder created for this path.
    pub native: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ChangeIndex {
    worktree_id: WorktreeId,
    margin_nanos: i64,
    entries: BTreeMap<String, Slot>,
    binding: Option<Binding>,
    /// Loaded empty because the stored index could not be read (a busy or
    /// unusable cache database): never saved over it.
    unreadable: bool,
    /// The status view sections of the bound projection (`status_view`),
    /// built by `bind` and saved with the index while no entry changed.
    status_sections: Option<Arc<Vec<u8>>>,
    /// The base Step whose root the bound projection is, when known.
    base_step: Option<String>,
}

/// The projection an index is bound to: its `projection_digest`, which
/// alone decides whether a supplied projection is that one, and a Tree
/// whose checkout projection it is (where to find it again).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Binding {
    tree: TreeId,
    digest: [u8; 32],
}

/// One recorded path.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Slot {
    /// A proven entry; `bound` when its FileId, length and executable bit
    /// equal the bound projection's entry for the path (written without
    /// them).
    Known { entry: IndexEntry, bound: bool },
    /// Read without its FileId, length and executable bit, before the bound
    /// projection was supplied: never trusted.
    Unresolved(Listing),
}

/// What an entry keeps besides the FileId, length and executable bit of its
/// file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listing {
    /// The listed length, when it is not the file's.
    length: Option<u64>,
    /// The listing key, but for its `length`.
    stat: StatKey,
    verified_at: i64,
    native: Option<u64>,
}

impl Listing {
    fn of(entry: &IndexEntry) -> Self {
        Self {
            length: (entry.stat.length != entry.length).then_some(entry.stat.length),
            stat: entry.stat,
            verified_at: entry.verified_at,
            native: entry.native,
        }
    }

    /// The listing key, for a file of `length` bytes.
    fn stat_of(&self, length: u64) -> StatKey {
        StatKey {
            length: self.length.unwrap_or(length),
            ..self.stat
        }
    }

    fn entry_of(&self, file_id: FileId, length: u64, executable: bool) -> IndexEntry {
        IndexEntry {
            file_id,
            length,
            executable,
            stat: self.stat_of(length),
            verified_at: self.verified_at,
            native: self.native,
        }
    }
}

impl Slot {
    fn known(&self) -> Option<&IndexEntry> {
        match self {
            Slot::Known { entry, .. } => Some(entry),
            Slot::Unresolved(_) => None,
        }
    }
}

/// An index being loaded early (`ChangeIndex::prefetch`): its Store root,
/// Worktree and loading thread.
type Prefetched = (PathBuf, WorktreeId, JoinHandle<Option<ChangeIndex>>);

fn prefetched() -> &'static Mutex<Option<Prefetched>> {
    static SLOT: OnceLock<Mutex<Option<Prefetched>>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

/// Takes the early load of this index, if there is one.
fn take_prefetched(
    store_root: &Path,
    worktree_id: &WorktreeId,
) -> Option<JoinHandle<Option<ChangeIndex>>> {
    let mut slot = prefetched().lock().ok()?;
    slot.take_if(|(root, worktree, _)| root == store_root && worktree == worktree_id)
        .map(|(_, _, loading)| loading)
}

impl ChangeIndex {
    /// An index that proves nothing, with the conservative margin
    /// (`restore_margin`).
    pub fn empty(worktree_id: &WorktreeId) -> Self {
        Self {
            worktree_id: worktree_id.clone(),
            margin_nanos: stat::COARSE_MARGIN_NANOS,
            entries: BTreeMap::new(),
            binding: None,
            unreadable: false,
            status_sections: None,
            base_step: None,
        }
    }

    /// Gives a Worktree whose checkout is `checkout_root` an empty index, which the
    /// next write of its files then fills. One it has already is kept.
    pub fn enable(
        store_root: &Path,
        worktree_id: &WorktreeId,
        checkout_root: &Path,
    ) -> io::Result<()> {
        if Self::is_enabled(store_root, worktree_id) {
            return Ok(());
        }
        let mut index = Self::empty(worktree_id);
        index.restore_margin(checkout_root);
        index.save(store_root)
    }

    /// Whether an index exists for this Worktree (an unreadable cache
    /// database may hold one: it counts as existing, read as empty).
    pub fn is_enabled(store_root: &Path, worktree_id: &WorktreeId) -> bool {
        !matches!(
            table::presence(store_root, worktree_id.as_str()),
            Presence::Missing
        )
    }

    /// Starts loading the index of `worktree_id` on a thread; the next
    /// `load` of that same index in this process takes it (waiting for it if
    /// needed) instead of reading it again. A `save` or a `remove` of it
    /// before then drops the early copy. For a command that will read the index
    /// after other work.
    pub fn prefetch(store_root: &Path, worktree_id: &WorktreeId) {
        // Held from before the read: `save` and `remove` then find this copy.
        let Ok(mut slot) = prefetched().lock() else {
            return;
        };
        let (root, worktree) = (store_root.to_path_buf(), worktree_id.clone());
        let loading = std::thread::Builder::new()
            .name("layrs-change-index".into())
            .spawn(move || Self::load_now(&root, &worktree));
        if let Ok(loading) = loading {
            *slot = Some((store_root.to_path_buf(), worktree_id.clone(), loading));
        }
    }

    /// `None` when this Worktree has no index yet. A damaged one is returned
    /// empty, with the conservative margin: every file is read.
    pub fn load(store_root: &Path, worktree_id: &WorktreeId) -> Option<Self> {
        match take_prefetched(store_root, worktree_id) {
            Some(loading) => loading.join().ok().flatten(),
            None => Self::load_now(store_root, worktree_id),
        }
    }

    fn load_now(store_root: &Path, worktree_id: &WorktreeId) -> Option<Self> {
        let _span = crate::perf::span("change_index.load");
        let empty = Self::empty(worktree_id);
        let stored = {
            let _span = crate::perf::span("change_index.read");
            table::get(store_root, worktree_id.as_str(), MAX_INDEX_BYTES)
        };
        let _span = crate::perf::span("change_index.decode");
        match stored {
            Stored::Missing => None,
            Stored::Unreadable => Some(Self {
                unreadable: true,
                ..empty
            }),
            // Replaced by the next save.
            Stored::Malformed => Some(empty),
            Stored::Present(bytes) => Some(codec::decode(&bytes, worktree_id).unwrap_or(empty)),
        }
    }

    /// Replaces the stored index in the derived cache database, without
    /// sync: this is a cache, and a lost or torn update only makes the next
    /// capture read more (a torn value fails its checksum).
    pub fn save(&self, store_root: &Path) -> io::Result<()> {
        let _span = crate::perf::span("change_index.save");
        // An early copy would now be stale.
        drop(take_prefetched(store_root, &self.worktree_id));
        if self.unreadable {
            crate::perf::count("change_index.save_skipped_unreadable", 1);
            return Ok(());
        }
        let worktree = self.worktree_id.as_str();
        // With its status view, a cache too, in the same transaction; both
        // encoded at once.
        let (index, view) = std::thread::scope(|scope| {
            let view = scope.spawn(|| self.encode_status_view());
            let index = codec::encode(self);
            let view = view.join();
            (
                index,
                view.unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            )
        });
        let view_key = status_view::key(worktree);
        let view = view
            .as_ref()
            .map(|view| (view_key.as_str(), view.as_slice()));
        let values: Vec<_> = std::iter::once((worktree, index.as_slice()))
            .chain(view)
            .collect();
        let saved = table::put(store_root, &values);
        // One that was started while this was written may be the old index.
        drop(take_prefetched(store_root, &self.worktree_id));
        saved
    }

    /// The status view, when the entries are still those it was built from.
    fn encode_status_view(&self) -> Option<Vec<u8>> {
        let (sections, binding) = (self.status_sections.as_ref()?, self.binding.as_ref()?);
        Some(status_view::encode(
            binding.tree.as_str(),
            self.base_step.as_deref(),
            self.margin_nanos,
            sections,
        ))
    }

    pub fn remove(store_root: &Path, worktree_id: &WorktreeId) {
        table::delete(store_root, worktree_id.as_str());
        drop(take_prefetched(store_root, worktree_id));
        status_view::remove(store_root, worktree_id.as_str());
    }

    /// The proven entry for `path` if `stat` still identifies it.
    pub fn trusted(&self, path: &str, stat: &StatKey) -> Option<&IndexEntry> {
        let entry = self.entries.get(path)?.known()?;
        (entry.stat == *stat
            && entry.length == stat.length
            && stat.settled(self.margin_nanos, entry.verified_at))
        .then_some(entry)
    }

    /// The proven entry for `path`; `None` also for an entry whose bound
    /// projection was not supplied (`resolve`).
    pub fn entry(&self, path: &str) -> Option<&IndexEntry> {
        self.entries.get(path)?.known()
    }

    /// Whether every entry is bound to the bound projection (a capture's
    /// next index, recorded before its acceptance ends, must be: an unbound
    /// entry would vouch for content the Store may never receive).
    pub fn every_entry_bound(&self) -> bool {
        self.binding.is_some()
            && self
                .entries
                .values()
                .all(|slot| matches!(slot, Slot::Known { bound: true, .. }))
    }

    /// Same recorded entries and binding (and so nothing to write).
    pub fn same_entries(&self, other: &Self) -> bool {
        self.worktree_id == other.worktree_id
            && self.margin_nanos == other.margin_nanos
            && self.binding == other.binding
            && self.entries == other.entries
    }

    pub fn insert(&mut self, path: String, entry: IndexEntry) {
        self.status_sections = None;
        self.entries.insert(
            path,
            Slot::Known {
                entry,
                bound: false,
            },
        );
    }

    pub fn remove_path(&mut self, path: &str) {
        self.status_sections = None;
        self.entries.remove(path);
    }

    /// Keeps the proven entries `keep` accepts, and every unresolved one.
    pub fn retain(&mut self, mut keep: impl FnMut(&str, &IndexEntry) -> bool) {
        self.status_sections = None;
        self.entries.retain(|path, slot| match slot {
            Slot::Known { entry, .. } => keep(path, entry),
            Slot::Unresolved(_) => true,
        });
    }

    /// The root Tree this index is bound to, if any.
    pub fn bound_tree(&self) -> Option<&TreeId> {
        self.binding.as_ref().map(|binding| &binding.tree)
    }

    /// Whether some entries wait for the bound projection (`resolve`).
    pub fn has_unresolved(&self) -> bool {
        self.entries
            .values()
            .any(|slot| matches!(slot, Slot::Unresolved(_)))
    }

    /// Whether the index is bound to the projection of this digest.
    pub fn is_bound_to(&self, digest: &[u8; 32]) -> bool {
        self.binding
            .as_ref()
            .is_some_and(|binding| &binding.digest == digest)
    }

    /// Binds the index to `projection`, the checkout projection of `tree`:
    /// each proven entry equal to the projection's entry for its path is
    /// then written without its FileId, length and executable bit. Entries
    /// still waiting for another projection are dropped (their files are
    /// read again).
    pub fn bind(&mut self, tree: &TreeId, projection: &[CheckoutProjectionEntry]) {
        let digest = projection_digest(projection);
        self.bind_digested(tree, projection, &digest);
    }

    /// `bind` with `digest`, which must be `projection_digest(projection)`.
    pub fn bind_digested(
        &mut self,
        tree: &TreeId,
        projection: &[CheckoutProjectionEntry],
        digest: &[u8; 32],
    ) {
        let _span = crate::perf::span("change_index.bind");
        if !self.is_bound_to(digest) {
            self.entries
                .retain(|_, slot| !matches!(slot, Slot::Unresolved(_)));
        }
        // Each projection entry's proof, found in the walk of both sorted
        // sequences that decides which entries are bound.
        let mut proofs = vec![Proof::None; projection.len()];
        let mut cursor = ProjectionCursor::new(projection);
        for (path, slot) in &mut self.entries {
            let file = cursor.file(path);
            let proof = match slot {
                Slot::Known { entry, bound } => {
                    *bound = file == Some((&entry.file_id, entry.length, entry.executable));
                    if *bound {
                        Proof::Base(entry.stat, entry.verified_at)
                    } else {
                        Proof::Other(entry.stat, entry.verified_at)
                    }
                }
                Slot::Unresolved(listing) => {
                    let length = file.map_or(0, |(_, length, _)| length);
                    Proof::Base(listing.stat_of(length), listing.verified_at)
                }
            };
            if file.is_some() {
                proofs[cursor.position()] = proof;
            }
        }
        self.binding = Some(Binding {
            tree: tree.clone(),
            digest: *digest,
        });
        // What `layrs status` reads instead.
        self.status_sections = Some(Arc::new(status_view::encode_sections(
            projection,
            self.margin_nanos,
            &|position, _| proofs[position],
        )));
        self.base_step = None;
    }

    /// The base Step whose root this index is bound to (`bind`), recorded
    /// with its status view.
    pub fn set_base_step(&mut self, step: &layrs_core::scm::StepId) {
        self.base_step = Some(step.as_str().to_owned());
    }

    /// Supplies a checkout projection. If it is exactly the projection the
    /// index is bound to (same digest), every unresolved entry takes its
    /// FileId, length and executable bit from it, and this returns true.
    /// Otherwise nothing changes: unresolved entries stay untrusted.
    pub fn resolve(&mut self, projection: &[CheckoutProjectionEntry]) -> bool {
        if self.binding.is_none() {
            return false;
        }
        let digest = projection_digest(projection);
        self.resolve_digested(projection, &digest)
    }

    /// `resolve` with `digest`, which must be `projection_digest(projection)`.
    pub fn resolve_digested(
        &mut self,
        projection: &[CheckoutProjectionEntry],
        digest: &[u8; 32],
    ) -> bool {
        if !self.is_bound_to(digest) {
            if self.binding.is_some() {
                crate::perf::count("change_index.other_projection", 1);
            }
            return false;
        }
        if !self.has_unresolved() {
            return true;
        }
        let _span = crate::perf::span("change_index.resolve");
        let mut cursor = ProjectionCursor::new(projection);
        let mut lost = Vec::new();
        for (path, slot) in &mut self.entries {
            let Slot::Unresolved(listing) = *slot else {
                continue;
            };
            match cursor.file(path) {
                Some((file_id, length, executable)) => {
                    *slot = Slot::Known {
                        entry: listing.entry_of(file_id.clone(), length, executable),
                        bound: true,
                    };
                }
                // Written against this very projection, which has no file
                // there: not a sound entry.
                None => lost.push(path.clone()),
            }
        }
        for path in lost {
            self.entries.remove(&path);
        }
        true
    }

    pub fn clear(&mut self) {
        self.status_sections = None;
        self.entries.clear();
    }

    /// An index read as empty (damaged, or in another encoding) holds the
    /// conservative margin, which every later save would keep: a capture
    /// about to fill it asks the volume of `checkout_root` again.
    pub fn restore_margin(&mut self, checkout_root: &Path) {
        if self.entries.is_empty() && !self.unreadable {
            self.margin_nanos = margin_nanos(checkout_root);
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
