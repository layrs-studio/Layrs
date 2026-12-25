//! Persistent cache of checkout projections, keyed by root Tree: `status`,
//! `step` and transitions need not re-read a Step's Trees and file lengths on
//! every command.
//!
//! A projection is a pure function of its root Tree (content-addressed, and
//! each FileId fixes its length), so a cached value never goes stale and a
//! capture may record it before its Step is admitted. Callers still check
//! the Step's admission; the cache only answers what the Tree projects to. It is
//! derived data, like the change index (ADR 0025) or git's index and
//! commit-graph:
//!
//! - Each projection is one value of the derived cache database
//!   (`derived_cache`), written without sync.
//! - A value whose binding, structure or trailing blake3 checksum is wrong
//!   is ignored and the projection is read from the Store again.
//! - Callers sample hits against a recomputation and delete a wrong value.
use super::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use super::derived_cache::{Access, Projections, Unread};
use layrs_core::scm::TreeId;
use std::io;
use std::path::Path;

mod format;
mod memory;
mod retention;

pub use format::FileRefs;
use format::{
    ChangeRef, Decoding, Form, Parsed, apply, changes_between, encode, parse, verify, well_formed,
};
use memory::{
    forget_complete, generation, last_complete, lift_quarantine, quarantine, quarantined,
    remember_complete,
};
pub use retention::KEPT_COMPLETE;
use retention::{KEPT, prune};
pub(crate) use retention::{newest_seq, trim};

/// Bound on what a corrupt file can make a reader allocate.
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ENTRIES: usize = layrs_core::scm::MAX_CHECKOUT_ENTRIES;
/// A delta is written while it changes at most this share of the paths.
const DELTA_MAX_PERCENT: usize = 25;

/// The cached projection of `root_tree`, if a value exists whose binding,
/// structure and checksum are all intact (and, for a delta, those of the
/// exact complete projection it applies to). A value that fails is removed,
/// so the next `save` writes it again.
pub fn load(
    store_root: &Path,
    root_tree: &TreeId,
    refs: Option<&dyn FileRefs>,
) -> Option<Vec<CheckoutProjectionEntry>> {
    let _span = crate::perf::span("projection_cache.load");
    let cache = Projections::open(store_root, Access::Read);
    let decoding = Decoding::new(refs);
    let mut stored = false;
    let loaded = cache
        .as_ref()
        .and_then(|cache| resolve(cache, root_tree, &mut stored, &decoding));
    let checked = {
        let _span = crate::perf::span("projection_cache.well_formed");
        loaded.filter(|(_, entries)| well_formed(entries))
    };
    let Some((projection_tree, entries)) = checked else {
        if decoding.lacked_refs() {
            // Sound for a caller with the Store's positions: kept.
            return None;
        }
        drop(cache);
        if stored {
            remove(store_root, root_tree);
        } else {
            forget_complete(root_tree);
        }
        return None;
    };
    {
        let _span = crate::perf::span("projection_cache.remember");
        super::checkout::remember_projection_tree_id(&entries, &projection_tree);
    }
    Some(entries)
}

/// The projection of `root_tree` with its own Tree, a delta applied to its
/// base; `stored` is set when a value was found at all.
fn resolve(
    cache: &Projections,
    root_tree: &TreeId,
    stored: &mut bool,
    decoding: &Decoding<'_>,
) -> Option<(TreeId, Vec<CheckoutProjectionEntry>)> {
    let value = read(cache, root_tree, stored, decoding)?;
    let entries = match value.form {
        Form::Complete(entries) => entries,
        Form::Delta {
            base_root,
            base_checksum,
            changes,
        } => {
            let base = match last_complete(&base_root, &base_checksum) {
                Some(bytes) => parse(&bytes, &base_root, base_checksum, decoding),
                None => read(cache, &base_root, &mut false, decoding),
            }?;
            match base.form {
                Form::Complete(entries) if base.checksum == base_checksum => {
                    apply(entries, changes)?
                }
                _ => return None,
            }
        }
    };
    Some((value.projection_tree, entries))
}

/// One cached value bound to `root_tree`, its checksum checked; `stored` is
/// set when a value was found at all.
fn read(
    cache: &Projections,
    root_tree: &TreeId,
    stored: &mut bool,
    decoding: &Decoding<'_>,
) -> Option<Parsed> {
    if quarantined(root_tree) {
        return None;
    }
    let generation = generation();
    let fetched = {
        let _span = crate::perf::span("projection_cache.read_file");
        cache.fetch(root_tree.as_str(), MAX_BYTES)
    };
    // A value there, or a damaged one, is removed if it fails; one the database
    // could not answer (busy) is kept.
    *stored = matches!(fetched, Ok(Some(_)) | Err(Unread::Malformed));
    verified(fetched.ok()??, root_tree, generation, decoding)
}

/// `verify`, remembering the bytes of a complete projection read at
/// `generation`.
fn verified(
    bytes: Vec<u8>,
    root_tree: &TreeId,
    generation: u64,
    decoding: &Decoding<'_>,
) -> Option<Parsed> {
    let parsed = verify(&bytes, root_tree, decoding)?;
    if matches!(parsed.form, Form::Complete(_)) {
        remember_complete(root_tree, parsed.checksum, bytes, generation);
    }
    Some(parsed)
}

/// Records the projection of `root_tree`. Best effort: a cache that cannot
/// be written only makes the next command read the Store. A projection
/// already recorded is kept (a Tree's projection never changes; a damaged
/// file is removed by `load`). One close to the most recent complete
/// projection is recorded as a delta to it.
pub fn save(
    store_root: &Path,
    root_tree: &TreeId,
    projection_tree: &TreeId,
    entries: &[CheckoutProjectionEntry],
    refs: Option<&dyn FileRefs>,
) {
    let projection = Projection {
        root_tree,
        projection_tree,
        entries,
        refs,
    };
    projection.record(store_root, false);
}

/// Replaces the cached projection of `root_tree` (found to differ from its
/// recomputation) with `entries`, a complete form written in one upsert. The
/// root is quarantined in this process first: it is never read again here (nor
/// a delta through it) until the replacement is written. Another process may
/// still read the wrong value until then, as when a removed cache file could
/// not be deleted; its own sampling catches it the same way.
pub fn replace(
    store_root: &Path,
    root_tree: &TreeId,
    projection_tree: &TreeId,
    entries: &[CheckoutProjectionEntry],
    refs: Option<&dyn FileRefs>,
) {
    quarantine(root_tree);
    let projection = Projection {
        root_tree,
        projection_tree,
        entries,
        refs,
    };
    // `record` lifts the quarantine once the replacement is written.
    if !(0..3).any(|_| projection.record(store_root, true)) {
        crate::perf::count("projection_cache.replace_failed", 1);
    }
}

/// What a caller found `root_tree` to project to.
struct Projection<'a> {
    root_tree: &'a TreeId,
    projection_tree: &'a TreeId,
    entries: &'a [CheckoutProjectionEntry],
    refs: Option<&'a dyn FileRefs>,
}

/// The complete projection a delta may apply to, as its row was read.
struct Base {
    root: TreeId,
    seq: i64,
    checksum: [u8; 32],
    entries: Vec<CheckoutProjectionEntry>,
}

impl Projection<'_> {
    /// Writes the projection; whether it is recorded. A replacement is always
    /// a complete form: it never reads a delta base, which may be the very
    /// value it replaces.
    fn record(&self, store_root: &Path, replacing: bool) -> bool {
        let _span = crate::perf::span("projection_cache.save");
        let root = self.root_tree.as_str();
        if self.entries.len() > MAX_ENTRIES || !well_formed(self.entries) {
            return replacing
                && Projections::open(store_root, Access::Create)
                    .is_some_and(|cache| cache.remove(root));
        }
        let Some(cache) = Projections::open(store_root, Access::Create) else {
            return false;
        };
        // A root this process found wrong is written again, never kept by a
        // touch.
        let quarantined = quarantined(self.root_tree);
        let replacing = replacing || quarantined;
        if !replacing && cache.touch(root) {
            // Recorded already: only marked recent, so pruning keeps it.
            return true;
        }
        let as_delta = if replacing {
            Ok(false)
        } else {
            self.write_delta(&cache)
        };
        let Ok(as_delta) = as_delta else {
            return false;
        };
        if !as_delta && !self.write(&cache, None).unwrap_or(false) {
            return false;
        }
        // Pruning is only needed once a complete projection was added (at most
        // `KEPT_COMPLETE` stay) or more than `KEPT` are recorded. A delta added
        // within `KEPT` breaks neither rule.
        if !as_delta || cache.count() > KEPT {
            prune(&cache, root);
        }
        if quarantined {
            lift_quarantine(self.root_tree);
        }
        true
    }

    /// Writes the projection as a delta to the newest complete one, when few
    /// paths differ. Not written either when that one was removed or changed
    /// meanwhile (maintenance's trim, another writer).
    fn write_delta(&self, cache: &Projections) -> io::Result<bool> {
        let Some(base) = self.newest_base(cache) else {
            return Ok(false);
        };
        let changes = changes_between(&base.entries, self.entries);
        if changes.len() * 100 > self.entries.len() * DELTA_MAX_PERCENT {
            return Ok(false);
        }
        self.write(cache, Some((&base, &changes)))
    }

    /// Writes the projection complete, or as the changes to a base.
    fn write(
        &self,
        cache: &Projections,
        delta: Option<(&Base, &[ChangeRef<'_>])>,
    ) -> io::Result<bool> {
        let encoded = delta.map(|(base, changes)| (&base.root, &base.checksum, changes));
        let (root, tree) = (self.root_tree, self.projection_tree);
        let (value, uses_refs) = encode(root, tree, self.entries, encoded, self.refs);
        let base = delta.map(|(base, _)| (base.root.as_str(), base.seq));
        cache.insert(root.as_str(), base, uses_refs, &value)
    }

    fn newest_base(&self, cache: &Projections) -> Option<Base> {
        let generation = generation();
        let (root, seq, bytes) = cache.newest_complete(MAX_BYTES, self.refs.is_some())?;
        let root = TreeId::parse(root).ok()?;
        // Never a base this process found wrong.
        if quarantined(&root) {
            return None;
        }
        let value = verified(bytes, &root, generation, &Decoding::new(self.refs))?;
        let Form::Complete(entries) = value.form else {
            return None;
        };
        Some(Base {
            root,
            seq,
            checksum: value.checksum,
            entries,
        })
    }
}

/// Forgets a cached projection found to differ from its recomputation.
pub fn remove(store_root: &Path, root_tree: &TreeId) {
    // Removed, then forgotten: a read that saw the value began before the
    // forget, so it cannot remember it again.
    if let Some(cache) = Projections::open(store_root, Access::Write) {
        cache.remove(root_tree.as_str());
    }
    forget_complete(root_tree);
}

#[cfg(test)]
mod tests;
