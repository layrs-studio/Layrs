//! What this process remembers of the cache: the last complete projection it
//! verified, and the roots it found wrong.
use super::*;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Largest complete projection a process keeps in memory for its deltas
/// (about 400 000 paths).
const REMEMBERED_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The verified bytes of the last complete projection this process read,
/// and when they were read.
type Verified = (TreeId, [u8; 32], Arc<Vec<u8>>, Instant);

/// How long remembered bytes may answer a delta: the loads of one command,
/// not a long-lived process's later commands. Another process removing the
/// projection meanwhile is no more exposed than a read just before it.
const REMEMBERED_FOR: Duration = Duration::from_secs(1);

/// Incremented whenever a projection is forgotten.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Taken before a read: bytes read before a projection is forgotten are never
/// remembered after it.
pub(super) fn generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

static LAST: Mutex<Option<Verified>> = Mutex::new(None);

/// Kept so a delta bound to these exact bytes (its base checksum) applies to
/// them without reading the file again: a command often loads two
/// projections that are deltas to the same complete one. Only bytes whose
/// checksum was verified, only one projection per process, and only up to
/// `REMEMBERED_MAX_BYTES` (a larger one is read again).
pub(super) fn remember_complete(
    root_tree: &TreeId,
    checksum: [u8; 32],
    bytes: Vec<u8>,
    generation: u64,
) {
    // A quarantined root is never remembered; one quarantined after this check
    // was forgotten after it, which the generation below catches.
    if quarantined(root_tree) {
        return;
    }
    if let Ok(mut last) = LAST.lock() {
        // Under the lock `forget_complete` takes: a projection forgotten
        // since these bytes were read is not remembered again.
        if self::generation() != generation {
            return;
        }
        *last = (bytes.len() <= REMEMBERED_MAX_BYTES)
            .then(|| (root_tree.clone(), checksum, Arc::new(bytes), Instant::now()));
    }
}

/// Forgets the remembered projection of `root_tree`: a projection removed as
/// wrong must not keep answering its deltas.
pub(super) fn forget_complete(root_tree: &TreeId) {
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    GENERATION.fetch_add(1, Ordering::AcqRel);
    if last.as_ref().is_some_and(|(tree, ..)| tree == root_tree) {
        *last = None;
    }
}

/// The remembered bytes of `root_tree`'s complete projection, if they are
/// exactly those of `checksum` and were read within `REMEMBERED_FOR`.
pub(super) fn last_complete(root_tree: &TreeId, checksum: &[u8; 32]) -> Option<Arc<Vec<u8>>> {
    if quarantined(root_tree) {
        return None;
    }
    let mut last = LAST.lock().ok()?;
    let (tree, sum, bytes, read_at) = last.as_ref()?;
    if read_at.elapsed() >= REMEMBERED_FOR {
        // Expired: a long-lived process does not keep it.
        *last = None;
        return None;
    }
    (tree == root_tree && sum == checksum).then(|| {
        crate::perf::count("projection_cache.base_remembered", 1);
        bytes.clone()
    })
}

/// Roots found wrong whose replacement this process could not write yet.
static QUARANTINE: Mutex<BTreeSet<TreeId>> = Mutex::new(BTreeSet::new());

pub(super) fn quarantine(root_tree: &TreeId) {
    if let Ok(mut quarantined) = QUARANTINE.lock() {
        quarantined.insert(root_tree.clone());
    }
    // Forgotten after the quarantine: no read of the wrong bytes can be
    // remembered again.
    forget_complete(root_tree);
}

/// Once the right projection of `root_tree` is written.
pub(super) fn lift_quarantine(root_tree: &TreeId) {
    if let Ok(mut quarantined) = QUARANTINE.lock() {
        quarantined.remove(root_tree);
    }
    forget_complete(root_tree);
}

pub(super) fn quarantined(root_tree: &TreeId) -> bool {
    QUARANTINE
        .lock()
        .map_or(true, |quarantined| quarantined.contains(root_tree))
}
