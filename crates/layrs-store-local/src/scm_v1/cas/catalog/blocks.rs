//! The blocks a catalog reads: the decompressed ones it keeps for its next
//! reads, and the pack files a bulk read holds open.
use super::super::pack;
use super::*;
use std::collections::{HashMap, VecDeque};

/// Decompressed blocks a catalog keeps for its next reads (a checkout reads
/// many small records of the same block in a row). Every record is still
/// verified against its id at each read, and the cache lives only as long
/// as the catalog (one SQLite snapshot): a later operation rereads the disk
/// and sees any damage done since. The count bound matters for small
/// blocks: a batch pack's 16 KiB blocks read in random order (a whole
/// checkout of an unconsolidated pack) need many more than 64 entries
/// within the byte bound.
const RECENT_BLOCKS: usize = 1024;

/// Raw bytes the recent blocks of a catalog may hold together.
const RECENT_BYTES: usize = 16 * 1024 * 1024;

/// The largest block kept, but for a block of Trees: a shared block is at
/// most `CLUSTER_BLOCK` raw bytes (the margin is slack); a larger one holds
/// a single large record, rarely read again.
const RECENT_BLOCK_MAX: usize = CLUSTER_BLOCK + 64;

/// The largest block of Trees kept.
const RECENT_TREE_BLOCK_MAX: usize = TREE_CLUSTER_BLOCK + 64;

/// Whether a decompressed block joins the recent blocks. A block of Trees
/// is known by its first record: a group starts a block, so it holds Trees
/// only.
fn kept_in_recent(raw: &[u8]) -> bool {
    let limit = if raw.first() == Some(&pack::kind_code(StoreObjectKind::Tree)) {
        RECENT_TREE_BLOCK_MAX
    } else {
        RECENT_BLOCK_MAX
    };
    raw.len() <= limit
}

/// Most pack files a held catalog keeps open (`hold_pack_files`): two
/// descriptors each (the file and its pinned directory).
const HELD_PACKS_MAX: usize = 16;

/// Most pack files every held catalog of this process keeps open together:
/// concurrent staging sessions share it. Past it, a read opens its pack for
/// that read only.
const HELD_PACKS_PROCESS_MAX: usize = 32;

/// Pack files kept open by the held catalogs of this process.
fn held_packs() -> &'static std::sync::atomic::AtomicUsize {
    static HELD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    &HELD
}

/// A kept block's raw bytes and its registered hash check.
type RecentBlock = (Arc<Vec<u8>>, Option<bool>);

/// The decompressed blocks a catalog keeps, by (pack, block): the raw
/// bytes and their registered hash check (not yet, passed, or failed); the
/// newest first in `order`, within `RECENT_BLOCKS` and `RECENT_BYTES`.
#[derive(Default)]
pub(super) struct RecentBlocks {
    entries: HashMap<(usize, u32), RecentBlock>,
    order: VecDeque<(usize, u32)>,
    bytes: usize,
}

impl fmt::Debug for RecentBlocks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecentBlocks")
            .field("blocks", &self.order.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl RecentBlocks {
    fn get(&self, key: (usize, u32)) -> Option<RecentBlock> {
        self.entries
            .get(&key)
            .map(|(raw, checked)| (Arc::clone(raw), *checked))
    }

    /// Keeps a block read cold, unless another reader kept it meanwhile, then
    /// drops the oldest past the bounds (the newest always stays).
    fn insert(&mut self, key: (usize, u32), raw: Arc<Vec<u8>>, checked: Option<bool>) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.bytes += raw.len();
        self.entries.insert(key, (raw, checked));
        self.order.push_front(key);
        while self.order.len() > 1
            && (self.order.len() > RECENT_BLOCKS || self.bytes > RECENT_BYTES)
        {
            if let Some(old) = self.order.pop_back() {
                if let Some((raw, _)) = self.entries.remove(&old) {
                    self.bytes -= raw.len();
                }
            }
        }
    }

    /// Records the hash check of `raw` on its entry, only if that entry still
    /// holds the very buffer that was hashed: meanwhile the block may have been
    /// evicted and read again, other bytes under the same key.
    fn mark_checked(&mut self, key: (usize, u32), raw: &Arc<Vec<u8>>, passed: bool) {
        if let Some(entry) = self.entries.get_mut(&key) {
            if Arc::ptr_eq(&entry.0, raw) {
                entry.1 = Some(passed);
            }
        }
    }
}

/// A bulk read's hold on a catalog's pack files: while one is alive, the
/// catalog keeps the pack files it reads open instead of opening one per
/// block; they are closed when the last hold is dropped.
pub(crate) struct CatalogHold(Arc<RegisteredCatalog>);

impl CatalogHold {
    /// Whether this hold is on `catalog`.
    pub(crate) fn holds(&self, catalog: &Arc<RegisteredCatalog>) -> bool {
        Arc::ptr_eq(&self.0, catalog)
    }
}

impl Drop for CatalogHold {
    fn drop(&mut self) {
        let catalog = &self.0;
        // Under the lock a reader checks `holds` before keeping a file.
        let mut open = catalog
            .open_packs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if catalog
            .holds
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            held_packs().fetch_sub(open.len(), std::sync::atomic::Ordering::AcqRel);
            open.clear();
        }
    }
}

impl RegisteredCatalog {
    /// Block `block` of pack `pack`, decompressed. Content records are
    /// verified against their ids by their readers; its registered hash is
    /// not checked here (`checked_block` does).
    pub(super) fn block(
        &self,
        cas: &NativeCas,
        pack: usize,
        block: u32,
    ) -> CasResult<Arc<Vec<u8>>> {
        self.cached_block(cas, pack, block, false)
    }

    /// `block`, checked against its registered hash before it is served: every
    /// history read and every consolidation copy reads through this.
    pub(crate) fn checked_block(
        &self,
        cas: &NativeCas,
        pack: usize,
        block: u32,
    ) -> CasResult<Arc<Vec<u8>>> {
        self.cached_block(cas, pack, block, true)
    }

    fn cached_block(
        &self,
        cas: &NativeCas,
        pack: usize,
        block: u32,
        check: bool,
    ) -> CasResult<Arc<Vec<u8>>> {
        let loaded = &self.packs[pack].pack;
        let failed = || {
            pack::pack_corruption(
                &loaded.path,
                format!("pack block {block} differs from its registered hash"),
            )
        };
        let cached = self
            .recent
            .lock()
            .ok()
            .and_then(|recent| recent.get((pack, block)));
        if let Some((raw, checked)) = cached {
            match (check, checked) {
                (false, _) | (true, Some(true)) => return Ok(raw),
                (true, Some(false)) => return Err(failed()),
                (true, None) => {
                    // Hashed outside the lock: other readers keep using it.
                    let passed =
                        pack::check_block_hash(&loaded.index, block, &raw, &loaded.path).is_ok();
                    if let Ok(mut recent) = self.recent.lock() {
                        recent.mark_checked((pack, block), &raw, passed);
                    }
                    return if passed { Ok(raw) } else { Err(failed()) };
                }
            }
        }
        let raw = Arc::new(self.read_pack_block(cas, pack, block)?);
        crate::perf::count("cas.block_decompressed", 1);
        #[cfg(any(test, feature = "test-support"))]
        BLOCKS_READ.with(|count| count.set(count.get() + 1));
        // A failed check is kept too, so a damaged block is not decompressed
        // again for each of its records.
        let checked =
            check.then(|| pack::check_block_hash(&loaded.index, block, &raw, &loaded.path).is_ok());
        if kept_in_recent(&raw) {
            if let Ok(mut recent) = self.recent.lock() {
                recent.insert((pack, block), Arc::clone(&raw), checked);
            }
        }
        if checked == Some(false) {
            return Err(failed());
        }
        Ok(raw)
    }

    /// Test support: how many pack files this catalog keeps open now.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn held_pack_count(&self) -> usize {
        self.open_packs.lock().map_or(0, |open| open.len())
    }

    /// A hold on this catalog's pack files for a bulk read (see
    /// `CatalogHold`).
    pub(crate) fn hold_pack_files(self: &Arc<Self>) -> CatalogHold {
        let _open = self
            .open_packs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        CatalogHold(Arc::clone(self))
    }

    /// Block `block` of pack `pack`. Without a hold the pack file is opened for
    /// this read only; while one is held, through the file kept open (opened on
    /// first use, at most `HELD_PACKS_MAX`).
    fn read_pack_block(&self, cas: &NativeCas, pack: usize, block: u32) -> CasResult<Vec<u8>> {
        let loaded = &self.packs[pack].pack;
        let held = || self.holds.load(std::sync::atomic::Ordering::Acquire) > 0;
        if loaded.is_inline() || !held() {
            return loaded.read_block(cas, block);
        }
        let kept = self
            .open_packs
            .lock()
            .ok()
            .and_then(|open| open.get(&pack).cloned());
        let file = match kept {
            Some(file) => file,
            None => {
                let _span = crate::perf::span("cas.pack_open");
                let file = Arc::new(loaded.open(cas)?);
                if let Ok(mut open) = self.open_packs.lock() {
                    let reserved = || {
                        held_packs()
                            .fetch_update(
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                                |kept| (kept < HELD_PACKS_PROCESS_MAX).then_some(kept + 1),
                            )
                            .is_ok()
                    };
                    if held()
                        && !open.contains_key(&pack)
                        && open.len() < HELD_PACKS_MAX
                        && reserved()
                    {
                        open.insert(pack, Arc::clone(&file));
                    }
                }
                file
            }
        };
        pack::read_block(file.file(), &loaded.path, &loaded.index, block)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(crate) static BLOCKS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test support: pack blocks the catalogs of this thread read and
/// decompressed (a block served from a catalog's recent blocks is not
/// counted), and those a keys row's rebuild read, since the thread started.
#[cfg(any(test, feature = "test-support"))]
pub fn blocks_read_on_this_thread() -> usize {
    BLOCKS_READ.with(std::cell::Cell::get)
}

#[cfg(test)]
mod recent_block_tests {
    use super::{RECENT_BLOCKS, RECENT_BYTES, RecentBlocks};
    use std::sync::Arc;

    /// A check is recorded only on the buffer that was hashed, not on other
    /// bytes cached under the same key meanwhile.
    #[test]
    fn a_check_marks_only_the_buffer_it_hashed() {
        let hashed = Arc::new(vec![1_u8; 8]);
        let replaced = Arc::new(vec![1_u8; 8]);
        let mut recent = RecentBlocks::default();
        recent.insert((0, 7), Arc::clone(&replaced), None);
        recent.mark_checked((0, 7), &hashed, true);
        assert_eq!(recent.get((0, 7)).unwrap().1, None);
        recent.mark_checked((0, 7), &replaced, false);
        assert_eq!(recent.get((0, 7)).unwrap().1, Some(false));
        recent.insert((0, 8), Arc::clone(&hashed), None);
        recent.mark_checked((0, 8), &hashed, true);
        assert_eq!(recent.get((0, 8)).unwrap().1, Some(true));
    }

    /// Up to `RECENT_BLOCKS` small blocks stay (a whole checkout of 16 KiB
    /// blocks in random order), the bytes stay within `RECENT_BYTES`, the
    /// oldest leave first, the newest always stays, and a block kept already is
    /// not kept twice.
    #[test]
    fn recent_blocks_keep_many_small_blocks_within_their_bytes() {
        let mut recent = RecentBlocks::default();
        for block in 0..RECENT_BLOCKS as u32 {
            recent.insert((0, block), Arc::new(vec![0; 16 * 1024]), None);
        }
        assert!((0..RECENT_BLOCKS as u32).all(|block| recent.get((0, block)).is_some()));
        recent.insert((0, 0), Arc::new(vec![1; 16 * 1024]), Some(true));
        assert_eq!(recent.get((0, 0)).unwrap().1, None);
        recent.insert((1, 0), Arc::new(vec![0; 16 * 1024]), None);
        assert!(recent.get((0, 0)).is_none());
        assert!(recent.get((0, 1)).is_some());
        assert_eq!(recent.order.len(), RECENT_BLOCKS);
        let large = RECENT_BYTES / 4 + 1;
        for block in 0..4 {
            recent.insert((2, block), Arc::new(vec![0; large]), None);
        }
        assert!(recent.bytes <= RECENT_BYTES);
        assert!(recent.get((2, 3)).is_some() && recent.get((2, 0)).is_none());
        recent.insert((3, 0), Arc::new(vec![0; RECENT_BYTES + 1]), None);
        assert!(recent.get((3, 0)).is_some());
        assert_eq!(recent.order.len(), 1);
    }

    /// Blocks past the shared bound join the recent blocks only as blocks
    /// of Trees.
    #[test]
    fn only_tree_blocks_are_kept_past_the_shared_bound() {
        use super::{RECENT_BLOCK_MAX, RECENT_TREE_BLOCK_MAX, kept_in_recent, pack};
        use layrs_store::scm::StoreObjectKind;
        let block = |kind: StoreObjectKind, len: usize| {
            let mut raw = vec![0_u8; len];
            raw[0] = pack::kind_code(kind);
            raw
        };
        let (tree, chunk) = (StoreObjectKind::Tree, StoreObjectKind::ChunkRaw);
        assert!(kept_in_recent(&block(chunk, RECENT_BLOCK_MAX)));
        assert!(!kept_in_recent(&block(chunk, RECENT_BLOCK_MAX + 1)));
        assert!(kept_in_recent(&block(tree, RECENT_TREE_BLOCK_MAX)));
        assert!(!kept_in_recent(&block(tree, RECENT_TREE_BLOCK_MAX + 1)));
    }
}
