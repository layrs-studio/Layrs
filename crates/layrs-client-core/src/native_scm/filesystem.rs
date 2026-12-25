use super::capture::BeforeScan;
use super::snapshot::SnapshotChunkSpool;
use super::{CapturePlan, MutationStamp, NativeClient, PreparedSnapshot, Result, SnapshotLimits};
use layrs_core::scm::{ChunkId, FileId, SpaceId, TreeId, WorktreeId};
use layrs_store_local::scm_v1;
use layrs_store_local::scm_v1::change_index::{ChangeIndex, IndexEntry, StatKey};
use layrs_store_local::scm_v1::checkout::{
    CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader, TrustedFile,
};
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::path::Path;

/// Captures regular files and symlink targets; reserved metadata is excluded.
/// The returned identity must be recorded on the Worktree at initialization.
pub fn capture_checkout(
    root: impl AsRef<Path>,
    expected_identity: Option<&str>,
    limits: SnapshotLimits,
) -> Result<(String, PreparedSnapshot)> {
    let checkout = CheckoutReader::open(root, expected_identity)?;
    let mut chunks = SnapshotChunkSpool::new()?;
    let (entries, manifests) = checkout.capture_streaming(
        limits.into(),
        &BTreeSet::new(),
        &mut |chunk| chunks.insert(chunk),
        &mut || Ok(()),
    )?;
    let snapshot = PreparedSnapshot::from_streaming(&entries, manifests, chunks, limits)?;
    Ok((checkout.identity(), snapshot))
}

/// The first capture of a folder without a Store, and the folder's identity.
pub(super) fn capture_new_checkout(root: &Path) -> Result<(String, IndexedCapture)> {
    let limits = SnapshotLimits::streaming();
    let checkout = CheckoutReader::open(root, None)?;
    let mut chunks = SnapshotChunkSpool::new()?;
    let verified_at = scm_v1::change_index::now();
    // It only records content, and decides no deletion: one pass is enough.
    let captured = checkout.capture_streaming_trusting_single_pass(
        limits.into(),
        &BTreeSet::new(),
        None,
        &|_, _| None,
        &mut |chunk| chunks.insert(chunk),
        &mut || Ok(()),
    )?;
    let snapshot =
        PreparedSnapshot::from_streaming(&captured.entries, captured.manifests, chunks, limits)?;
    let capture = IndexedCapture {
        next: Some(NextIndex::Deferred {
            hashed: captured.hashed,
            trusted: captured.trusted,
            verified_at,
        }),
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
    /// Reads every file. Chunks of the base's files (already admitted to the
    /// Space: durable, verified, closed) are not spooled, so the capture
    /// carries only new content instead of every chunk of the checkout.
    pub(super) fn capture_projection_streaming(
        &self,
        state: &super::WorkspaceState,
        limits: SnapshotLimits,
    ) -> Result<PreparedSnapshot> {
        let base = self.read_step_projection(&super::references::base_step(state)?)?;
        // Loaded before hashing; no Store lock is held during the scan.
        let known = self.admitted_chunks(state.space.id(), files(&base).map(|(id, _)| id))?;
        let tracked: BTreeSet<String> = base.iter().map(|e| e.path.clone()).collect();
        let checkout = CheckoutReader::open(
            state.worktree.checkout_root(),
            Some(state.worktree.filesystem_identity()),
        )?;
        let mut chunks = SnapshotChunkSpool::new()?;
        // A clean checkout equal to its base is accepted after one pass.
        let (entries, manifests) = checkout.capture_streaming_expecting(
            limits.into(),
            &tracked,
            Some(&base),
            &mut |chunk| chunks.insert_unknown(chunk, known.as_ref()),
            &mut || Ok(()),
        )?;
        let snapshot = PreparedSnapshot::from_streaming(&entries, manifests, chunks, limits)?;
        let root = snapshot.root_tree_id();
        scm_v1::projection_cache::save(self.store_root(), root, root, &entries, None);
        Ok(snapshot)
    }

    /// The chunks of `files` admitted to `space`; `None` when they are too
    /// many to load.
    fn admitted_chunks<'a>(
        &self,
        space: &SpaceId,
        files: impl Iterator<Item = &'a FileId>,
    ) -> Result<Option<BTreeSet<ChunkId>>> {
        let store = self.open_store()?;
        let reader = scm_v1::NativeScmReader::new(&store)?.with_positive_evidence();
        Ok(reader.admitted_chunk_ids_of_files(space, files, 1_000_000)?)
    }

    /// The admitted chunks a capture with an index of `indexed` entries need
    /// not spool. With an index covering most of the base, few files are read:
    /// their chunks are spooled and the batch keeps only what is new, so
    /// loading every base chunk id first costs more than it saves. Large base
    /// files are the exception: a small edit must not spool the whole file
    /// again (ADR 0027).
    fn chunks_not_to_spool(
        &self,
        space: &SpaceId,
        base: &[CheckoutProjectionEntry],
        indexed: usize,
    ) -> Result<Option<BTreeSet<ChunkId>>> {
        const LARGE_FILE_BYTES: u64 = 64 * 1024 * 1024;
        let all = indexed * 2 < files(base).count();
        let mut selected = files(base)
            .filter(|(_, length)| all || *length >= LARGE_FILE_BYTES)
            .map(|(id, _)| id)
            .peekable();
        if selected.peek().is_none() {
            return Ok(None);
        }
        self.admitted_chunks(space, selected)
    }

    /// Reads the folder, but not the files `index` proves unchanged. Returns
    /// the content the Store does not hold, and since when it was observed.
    fn scan_trusting(
        &self,
        state: &super::WorkspaceState,
        base: &[CheckoutProjectionEntry],
        index: &ChangeIndex,
        damaged: bool,
        listings: Option<scm_v1::checkout::Listings>,
        single_pass: bool,
    ) -> Result<(scm_v1::checkout::TrustedCapture, SnapshotChunkSpool, i64)> {
        let known = self.chunks_not_to_spool(state.space.id(), base, index.len())?;
        let tracked_span = layrs_store_local::perf::span("capture.tracked");
        // The base's own paths, searched in place when sorted (a projection
        // is); else copied into a set.
        let sorted = scm_v1::checkout::SortedPaths::new(base);
        let copied: BTreeSet<String>;
        let tracked: &dyn scm_v1::checkout::Tracked = match &sorted {
            Some(sorted) => sorted,
            None => {
                copied = base.iter().map(|e| e.path.clone()).collect();
                &copied
            }
        };
        drop(tracked_span);
        // Taken before the listing: no hashed content is credited later than
        // the metadata observed for it.
        let verified_at = listings
            .as_ref()
            .map_or_else(scm_v1::change_index::now, |listings| listings.since());
        let checkout = CheckoutReader::open(
            state.worktree.checkout_root(),
            Some(state.worktree.filesystem_identity()),
        )?
        .with_listings(listings)
        // The base Step's Tree is admitted to this Space, so its files are.
        // What is read goes back in beside an unreadable pack, and with an
        // empty index (`step --full`).
        .with_expected_stored(!damaged && !index.is_empty());
        let mut chunks = SnapshotChunkSpool::new()?;
        let capture = if single_pass {
            CheckoutReader::capture_streaming_trusting_single_pass
        } else {
            CheckoutReader::capture_streaming_trusting
        };
        let captured = capture(
            &checkout,
            SnapshotLimits::streaming().into(),
            tracked,
            Some(base),
            &|path, listed| trusted_file(index, path, listed),
            &mut |chunk| chunks.insert_unknown(chunk, known.as_ref()),
            &mut || Ok(()),
        )?;
        Ok((captured, chunks, verified_at))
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
        single_pass: bool,
    ) -> Result<IndexedCapture> {
        let _span = layrs_store_local::perf::span("capture.indexed");
        let BeforeScan {
            projection: base,
            tree: base_tree,
            refs,
            damaged,
            listings,
            ..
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
        let (captured, chunks, verified_at) =
            self.scan_trusting(state, &base, index, damaged, listings, single_pass)?;
        layrs_store_local::perf::count("capture.index_trusted", captured.trusted as u64);
        layrs_store_local::perf::count("capture.index_hashed", captured.hashed.len() as u64);
        let hashed = captured.hashed;
        let trusted = captured.trusted;
        // Exactly the base projection (paths, FileIds, modes): its Tree is
        // the base projection's own, memoized when the projection was read,
        // whether or not some files were read again (a racy entry hashed to
        // its base content). Building and hashing the Trees again would give
        // the same id. Only when that Tree is the base Step's root: a root
        // holding what a checkout cannot represent (Tombstones, empty
        // directories) projects to another Tree, which a capture must build
        // and carry. A Store with an unreadable registered pack gets the
        // full snapshot: what it cannot prove goes back in.
        if captured.entries == base && !damaged {
            let root = match &base_tree {
                Some(tree) => tree.clone(),
                None => scm_v1::checkout::projection_tree_id(&base)?,
            };
            if *base_root == root {
                // Every entry trusted and bound to this very projection: the
                // index built here would be this one.
                let same = bound
                    && hashed.is_empty()
                    && trusted == index.len()
                    && index.bound_tree() == Some(base_root)
                    && index.every_entry_bound();
                let next = (!same).then(|| {
                    let mut next = build_next_index(index, &base, &hashed, trusted, verified_at);
                    next.bind(base_root, &base);
                    NextIndex::Ready(next)
                });
                // What follows an unchanged capture often reads its base
                // again (`room new`, `room drop`).
                let step = super::references::base_step(state)?;
                self.memoize_projection(state.space.id(), &step, base);
                return Ok(IndexedCapture {
                    next,
                    ..IndexedCapture::unchanged(root)
                });
            }
        }
        // Only the changed folders are built when the base is exactly its
        // root Tree as a projection (no Tombstone, Conflict or empty folder),
        // known without computing it; else every folder. `base_tree` was
        // recorded when that Tree was computed, by this process or in the
        // projection cache: trusted as git trusts its index, and checked in
        // debug builds.
        let incremental = !damaged && base_tree.as_ref() == Some(base_root);
        let (snapshot, session) = if incremental {
            let store = self.open_store()?;
            let snapshot = incremental_snapshot(
                &store,
                &base,
                base_root,
                &captured.entries,
                captured.manifests,
                chunks,
            )?;
            (snapshot, Some(store))
        } else {
            let snapshot = PreparedSnapshot::from_streaming_referencing(
                &captured.entries,
                captured.manifests,
                chunks,
                SnapshotLimits::streaming(),
            )?;
            (snapshot, None)
        };
        Ok(IndexedCapture {
            next: Some(NextIndex::Deferred {
                hashed,
                trusted,
                verified_at,
            }),
            pending: Some(PendingProjection {
                root: snapshot.root_tree_id().clone(),
                entries: captured.entries,
                refs,
            }),
            snapshot,
            session,
        })
    }
}

/// The files of a projection, with their lengths.
fn files(entries: &[CheckoutProjectionEntry]) -> impl Iterator<Item = (&FileId, u64)> {
    entries.iter().filter_map(|entry| match &entry.content {
        CheckoutProjectionContent::File {
            file_id,
            byte_length,
            ..
        } => Some((file_id, *byte_length)),
        CheckoutProjectionContent::Symlink { .. } => None,
    })
}

/// The snapshot of `entries`, building only the folders that differ from
/// `base`.
fn incremental_snapshot(
    store: &scm_v1::NativeStoreOpen,
    base: &[CheckoutProjectionEntry],
    base_root: &TreeId,
    entries: &[CheckoutProjectionEntry],
    manifests: Vec<layrs_core::scm::FileManifest>,
    chunks: SnapshotChunkSpool,
) -> Result<PreparedSnapshot> {
    let reader = scm_v1::NativeScmReader::new(store)?;
    let snapshot =
        PreparedSnapshot::incremental(base, base_root, entries, manifests, chunks, &mut |id| {
            layrs_store::scm::ScmReader::get_tree(&reader, id)?
                .ok_or(super::NativeClientError::Missing("base Tree"))
        })?;
    if cfg!(debug_assertions) {
        assert_eq!(
            &scm_v1::checkout::projection_tree_id(entries)?,
            snapshot.root_tree_id(),
            "an incremental capture builds the Tree of its projection"
        );
    }
    Ok(snapshot)
}

impl NativeClient {
    /// Reads CAS preconditions before touching the filesystem. No Store lock is
    /// retained while hashing; prepare_capture rechecks the whole base afterward.
    pub fn prepare_disk_capture(
        &self,
        worktree_id: &WorktreeId,
        limits: SnapshotLimits,
        stamp: MutationStamp,
    ) -> Result<CapturePlan> {
        self.prepare_disk_capture_with_reason(
            worktree_id,
            limits,
            stamp,
            layrs_core::scm::CaptureReason::ManualSnapshot,
        )
    }

    pub fn prepare_disk_capture_with_reason(
        &self,
        worktree_id: &WorktreeId,
        limits: SnapshotLimits,
        stamp: MutationStamp,
        reason: layrs_core::scm::CaptureReason,
    ) -> Result<CapturePlan> {
        self.prepare_disk_capture_recovering(worktree_id, limits, stamp, reason, false)
    }

    /// `prepare_disk_capture_with_reason`, `recovery_required` as in
    /// `prepare_capture_recovering`.
    pub(super) fn prepare_disk_capture_recovering(
        &self,
        worktree_id: &WorktreeId,
        limits: SnapshotLimits,
        stamp: MutationStamp,
        reason: layrs_core::scm::CaptureReason,
        recovery_required: bool,
    ) -> Result<CapturePlan> {
        let base = self.capture_base(worktree_id)?;
        let workspace = super::NativeWorkspace {
            client: self.clone(),
            worktree_id: worktree_id.clone(),
            held: Default::default(),
        };
        let snapshot = workspace.capture_projection_streaming(&workspace.state()?, limits)?;
        self.prepare_capture_recovering(None, &base, snapshot, stamp, reason, recovery_required)
    }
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

/// The next change index: an entry for each file of the captured `entries`,
/// proven now (`hashed`, at `verified_at`) or kept from `index` when it still
/// names the same content.
fn build_next_index(
    index: &ChangeIndex,
    entries: &[CheckoutProjectionEntry],
    hashed: &[(String, Metadata)],
    trusted: usize,
    verified_at: i64,
) -> ChangeIndex {
    let _span = layrs_store_local::perf::span("capture.next_index");
    let mut next = index.clone();
    // Nothing read and every entry of the index trusted: each file came
    // from its own entry (same FileId), so the next index holds exactly these
    // entries.
    if hashed.is_empty() && trusted == index.len() {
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
    for (path, listed) in hashed {
        next.remove_path(path);
        let captured = entries
            .binary_search_by(|entry| entry.path.cmp(path))
            .map(|at| &entries[at].content);
        let (
            Ok(CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            }),
            Some(stat),
        ) = (captured, StatKey::of(listed))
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
                verified_at,
                native: None,
            },
        );
    }
    next
}

/// The change index a capture records next: built (no new projection), or
/// left to the caller, who builds it from the base index and the pending
/// projection while it accepts the capture.
pub(super) enum NextIndex {
    Ready(ChangeIndex),
    Deferred {
        hashed: Vec<(String, Metadata)>,
        trusted: usize,
        verified_at: i64,
    },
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
            Self::Deferred {
                hashed,
                trusted,
                verified_at,
            } => {
                let mut next = build_next_index(
                    index,
                    pending.map_or(&[][..], |pending| &pending.entries[..]),
                    &hashed,
                    trusted,
                    verified_at,
                );
                if let Some(pending) = pending {
                    pending.bind(&mut next);
                }
                next
            }
        }
    }
}
