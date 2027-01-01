use super::capture::BeforeScan;
use super::snapshot::{Base, CapturedContent};
use super::worktree_operations::own_worktree;
use super::{NativeClientError, PreparedSnapshot, Result};
use layrs_core::scm::{FileId, TreeId};
use layrs_store_local::scm_v1;
use layrs_store_local::scm_v1::change_index::{ChangeIndex, IndexEntry, StatKey};
use layrs_store_local::scm_v1::checkout::{
    CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader, Passes, TrustedFile,
};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::path::Path;

/// The folder of `state`, to read.
pub(super) fn open_folder(state: &super::WorkspaceState) -> Result<CheckoutReader> {
    let worktree = &state.worktree;
    let identity = Some(worktree.filesystem_identity());
    Ok(CheckoutReader::open(worktree.checkout_root(), identity)?)
}

/// The first capture of a folder without a Store, and the folder's identity.
pub(super) fn capture_new_checkout(root: &Path) -> Result<(String, IndexedCapture)> {
    let checkout = CheckoutReader::open(root, None)?;
    let mut content = CapturedContent::default();
    let verified_at = scm_v1::change_index::now();
    // It only records content, and decides no deletion: one pass is enough.
    let nothing = &BTreeSet::new();
    let observe = &mut |read| content.add(read);
    let captured = checkout.capture_streaming(nothing, None, None, Passes::Single, observe)?;
    let snapshot = PreparedSnapshot::from_streaming(&captured.entries, content, None)?;
    let capture = IndexedCapture {
        next: Some(NextIndex::Deferred(ScanProof {
            hashed: captured.hashed,
            trusted: captured.trusted,
            verified_at,
        })),
        pending: Some(PendingProjection {
            root: snapshot.root_tree_id().clone(),
            entries: captured.entries,
            refs: None,
        }),
        snapshot,
        session: None,
    };
    Ok((checkout.identity(), capture))
}

/// What `index` proves of a listed file, which then need not be read.
pub(super) fn trusted_file(
    index: &ChangeIndex,
    path: &str,
    listed: &Metadata,
) -> Option<TrustedFile> {
    let entry = index.trusted(path, &StatKey::of(listed)?)?;
    Some(TrustedFile {
        file_id: entry.file_id.clone(),
        length: entry.length,
        executable: entry.executable,
    })
}

/// A capture made with a change index, and what to record with it.
pub(super) struct IndexedCapture {
    pub(super) snapshot: PreparedSnapshot,
    /// The index to record once the capture is accepted; none when the loaded
    /// one already says all of it.
    pub(super) next: Option<NextIndex>,
    /// The projection of a new Tree.
    pub(super) pending: Option<PendingProjection>,
    /// The session the new Trees were read in after the scan, for the plan's
    /// own reads.
    pub(super) session: Option<scm_v1::NativeStoreOpen>,
}

impl IndexedCapture {
    pub(super) fn unchanged(root: TreeId) -> Self {
        Self {
            snapshot: PreparedSnapshot::unchanged(root),
            next: None,
            pending: None,
            session: None,
        }
    }
}

impl super::NativeWorkspace {
    /// What the folder holds. Reads every file, and keeps nothing.
    pub(super) fn observe_folder(
        &self,
        state: &super::WorkspaceState,
        passes: Passes,
    ) -> Result<Vec<CheckoutProjectionEntry>> {
        let step = super::references::base_step(state)?;
        let base = self.read_step_projection_once_in(state.space.id(), &step)?;
        let checkout = open_folder(state)?;
        let found = checkout.observe(&*tracked(&base), Some(&base), None, passes)?;
        Ok(found.entries)
    }

    /// Whether the folder holds other files than those its Worktree was last
    /// left with.
    pub(super) fn is_folder_edited(&self, state: &super::WorkspaceState) -> Result<bool> {
        let folder = self.observe_folder(state, Passes::Equal)?;
        let tree = scm_v1::checkout::projection_tree_id(&folder)?;
        Ok(own_worktree(state)?.materialized_tree_id() != Some(&tree))
    }

    /// A capture recognising unchanged files from the Worktree's change index
    /// (ADR 0025) without opening them. `read` was read by the caller before
    /// the scan: the projection of the base Step, whose root Tree is
    /// `base_root`. Trusted files keep their entry in the next index, every
    /// hashed file gets a fresh proven entry, and the other paths are
    /// forgotten.
    pub(super) fn capture_projection_indexed(
        &self,
        state: &super::WorkspaceState,
        base_root: &TreeId,
        read: BeforeScan,
        index: &mut ChangeIndex,
        passes: Passes,
    ) -> Result<IndexedCapture> {
        let _span = layrs_store_local::perf::span("capture.indexed");
        let BeforeScan {
            projection: base,
            tree: base_tree,
            refs,
            damaged,
            listings,
        } = read;
        // Entries written against a projection trust nothing until it is
        // supplied again.
        let bound = self.resolve_change_index(
            None,
            index,
            &base,
            refs.as_ref()
                .map(|refs| refs as &dyn scm_v1::projection_cache::FileRefs),
        );
        let index = &*index;
        let space = state.space.id();
        // The Trees of the base are read in it, and it is closed before a lot is stored.
        let session = RefCell::new(None);
        let mut store = |lot| {
            drop(session.take());
            self.client.store_lot(space, lot)
        };
        let content = CapturedContent::new(|| self.client.space_content(space));
        let mut content = content.in_lots(&mut store);
        // Taken before the listing: no hashed content is credited later than
        // the metadata observed for it.
        let verified_at = listings
            .as_ref()
            .map_or_else(scm_v1::change_index::now, |listings| listings.since());
        let checkout = open_folder(state)?
            .with_listings(listings)
            // The base Step's Tree is admitted to this Space, so its files are.
            // What is read goes back in beside an unreadable pack.
            .with_expected_stored(!damaged);
        let captured = checkout.capture_streaming(
            &*tracked(&base),
            Some(&base),
            Some(&|path, listed| trusted_file(index, path, listed)),
            passes,
            &mut |read| content.add(read),
        )?;
        layrs_store_local::perf::count("capture.index_trusted", captured.trusted as u64);
        layrs_store_local::perf::count("capture.index_hashed", captured.hashed.len() as u64);
        let proof = ScanProof {
            hashed: captured.hashed,
            trusted: captured.trusted,
            verified_at,
        };
        // A Store with an unreadable registered pack gets the full snapshot:
        // what it cannot prove goes back in.
        if captured.entries == base && !damaged && holds_projection(base_root, &base, &base_tree)? {
            let next = proof.next_of_unchanged(index, base_root, &base, bound);
            // What follows an unchanged capture often reads its base again
            // (`room new`, `room drop`).
            let step = super::references::base_step(state)?;
            self.memoize_projection(state.space.id(), &step, base);
            return Ok(IndexedCapture {
                next: next.map(NextIndex::Ready),
                ..IndexedCapture::unchanged(base_root.clone())
            });
        }
        // Only the changed folders are built when the base is exactly its
        // root Tree as a projection (no Tombstone, Conflict or empty folder),
        // known without computing it; else every folder. `base_tree` was
        // recorded when that Tree was computed, by this process or in the
        // projection cache: trusted as git trusts its index, and checked in
        // debug builds.
        let incremental = !damaged && base_tree.as_ref() == Some(base_root);
        let entries = captured.entries;
        let folders = Base {
            entries: &base,
            root: base_root,
            read_tree: &mut |id| {
                let mut session = session.borrow_mut();
                let store = match &mut *session {
                    Some(store) => store,
                    none => none.insert(self.open_store()?),
                };
                let reader = scm_v1::NativeScmReader::new(store)?;
                layrs_store::scm::ScmReader::get_tree(&reader, id)?
                    .ok_or(NativeClientError::Missing("base Tree"))
            },
        };
        let folders = incremental.then_some(folders);
        let snapshot = PreparedSnapshot::from_streaming(&entries, content, folders)?;
        if incremental && cfg!(debug_assertions) {
            assert_eq!(
                &scm_v1::checkout::projection_tree_id(&entries)?,
                snapshot.root_tree_id(),
                "an incremental capture builds the Tree of its projection"
            );
        }
        Ok(IndexedCapture {
            next: Some(NextIndex::Deferred(proof)),
            pending: Some(PendingProjection {
                root: snapshot.root_tree_id().clone(),
                entries,
                refs,
            }),
            snapshot,
            session: session.into_inner(),
        })
    }
}

/// The paths of `base`, searched in place when sorted (a projection is); else
/// copied into a set.
pub(super) fn tracked(base: &[CheckoutProjectionEntry]) -> Box<dyn scm_v1::checkout::Tracked + '_> {
    match scm_v1::checkout::SortedPaths::new(base) {
        Some(sorted) => Box::new(sorted),
        None => Box::new(BTreeSet::from_iter(base.iter().map(|e| e.path.clone()))),
    }
}

/// Whether `root` is the Tree of its own projection, `base`. A root holding
/// what a checkout cannot represent (Tombstones, empty directories) projects to
/// another Tree, which a capture must build and carry. `known` is that Tree,
/// memoized when the projection was read: building it again would give the same.
fn holds_projection(
    root: &TreeId,
    base: &[CheckoutProjectionEntry],
    known: &Option<TreeId>,
) -> Result<bool> {
    Ok(match known {
        Some(tree) => tree == root,
        None => scm_v1::checkout::projection_tree_id(base)? == *root,
    })
}

/// The files of `entries`.
pub(super) fn file_ids<'a>(
    entries: impl IntoIterator<Item = &'a CheckoutProjectionEntry>,
) -> impl Iterator<Item = &'a FileId> {
    let entries = entries.into_iter();
    entries.filter_map(|entry| match &entry.content {
        CheckoutProjectionContent::File { file_id, .. } => Some(file_id),
        CheckoutProjectionContent::Symlink { .. } => None,
    })
}

/// The projection of the Tree a capture builds, to record in the projection
/// cache: the next command finds it without re-reading the Trees (derived
/// data, by Tree id; a failed write only costs that read).
pub(super) struct PendingProjection {
    root: layrs_core::scm::TreeId,
    entries: Vec<CheckoutProjectionEntry>,
    /// File record positions of the catalog the capture read its base from
    /// (files new in this capture are named by id).
    pub(super) refs: Option<scm_v1::FileRecordRefs>,
}

impl PendingProjection {
    /// Binds `index` to this projection, the next capture's base.
    fn bind(&self, index: &mut ChangeIndex) {
        index.bind(&self.root, &self.entries);
    }

    pub(super) fn save(&self, store_root: &Path) {
        // Built from these very entries: the Tree of their projection,
        // remembered for this process (off the capture's critical path).
        scm_v1::checkout::remember_projection_tree_id(&self.entries, &self.root);
        scm_v1::projection_cache::save(
            store_root,
            &self.root,
            &self.root,
            &self.entries,
            self.refs
                .as_ref()
                .map(|refs| refs as &dyn scm_v1::projection_cache::FileRefs),
        );
    }
}

/// The content captured at `path`: a capture lists its entries in path order.
pub(super) fn content_of<'a>(
    entries: &'a [CheckoutProjectionEntry],
    path: &str,
) -> Option<&'a CheckoutProjectionContent> {
    let at = entries.binary_search_by(|entry| entry.path.as_str().cmp(path));
    Some(&entries[at.ok()?].content)
}

/// What a scan proved of the files: those it read, with the stamp observed
/// since `verified_at`, and how many the index vouched for.
pub(super) struct ScanProof {
    hashed: Vec<(String, Option<StatKey>)>,
    trusted: usize,
    verified_at: i64,
}

impl ScanProof {
    /// The next change index: an entry for each file of the captured `entries`,
    /// proven now or kept from `index` when it still names the same content.
    fn next_index(&self, index: &ChangeIndex, entries: &[CheckoutProjectionEntry]) -> ChangeIndex {
        let _span = layrs_store_local::perf::span("capture.next_index");
        let mut next = index.clone();
        // Nothing read and every entry of the index trusted: each file came
        // from its own entry (same FileId), so these entries are the next ones.
        if self.hashed.is_empty() && self.trusted == index.len() {
            return next;
        }
        // Both in path order.
        let mut files = entries.iter().peekable();
        next.retain(|path, old| {
            while files.next_if(|entry| entry.path.as_str() < path).is_some() {}
            files
                .next_if(|entry| entry.path == path)
                .is_some_and(|entry| {
                    matches!(&entry.content, CheckoutProjectionContent::File { file_id, .. }
                    if *file_id == old.file_id)
                })
        });
        for (path, stamp) in &self.hashed {
            next.remove_path(path);
            let (
                Some(CheckoutProjectionContent::File {
                    file_id,
                    byte_length,
                    executable,
                }),
                Some(stat),
            ) = (content_of(entries, path), *stamp)
            else {
                continue;
            };
            next.insert(
                path.clone(),
                IndexEntry {
                    file_id: file_id.clone(),
                    length: *byte_length,
                    executable: *executable,
                    stat,
                    verified_at: self.verified_at,
                    native: None,
                },
            );
        }
        next
    }

    /// The next index of a folder that holds `base`, whose Tree is `root`; none
    /// when every entry was trusted and is already bound to that projection.
    fn next_of_unchanged(
        &self,
        index: &ChangeIndex,
        root: &TreeId,
        base: &[CheckoutProjectionEntry],
        bound: bool,
    ) -> Option<ChangeIndex> {
        let same = bound
            && self.hashed.is_empty()
            && self.trusted == index.len()
            && index.bound_tree() == Some(root)
            && index.every_entry_bound();
        (!same).then(|| {
            let mut next = self.next_index(index, base);
            next.bind(root, base);
            next
        })
    }
}

/// The change index a capture records next: built (no new projection), or
/// left to the caller, who builds it from the base index and the pending
/// projection while it accepts the capture.
pub(super) enum NextIndex {
    Ready(ChangeIndex),
    Deferred(ScanProof),
}

impl NextIndex {
    /// The index, built now if it was left to the caller.
    pub(super) fn build(
        self,
        index: &ChangeIndex,
        pending: Option<&PendingProjection>,
    ) -> ChangeIndex {
        match self {
            Self::Ready(next) => next,
            Self::Deferred(proof) => {
                let entries = pending.map_or(&[][..], |pending| &pending.entries[..]);
                let mut next = proof.next_index(index, entries);
                if let Some(pending) = pending {
                    pending.bind(&mut next);
                }
                next
            }
        }
    }
}
