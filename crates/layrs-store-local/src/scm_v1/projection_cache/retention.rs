//! Which projections stay recorded.
use super::*;
use crate::scm_v1::derived_cache::ProjectionRow;
use std::collections::BTreeSet;

/// Projections kept: those of the Trees most recently written (each Worktree
/// and Room base, recent Steps), most of them small deltas.
pub(super) const KEPT: usize = 8;
/// Complete projections kept, each about 40 bytes per path: the bases of a
/// project and two Rooms on other Steps keep theirs.
pub const KEPT_COMPLETE: usize = 3;

/// Keeps the `KEPT` most recently written projections (`kept`, just
/// written, always) and the complete projections they apply to, with at most
/// `KEPT_COMPLETE` complete ones; a delta whose complete projection goes goes
/// too. Best effort: a removed projection is read from the Store when needed.
pub(super) fn prune(cache: &Projections, kept: &str) {
    let mut rows = cache.rows();
    if let Some(at) = rows.iter().position(|row| row.root == kept) {
        let just = rows.remove(at);
        rows.insert(0, just);
    }
    // The newest complete projections, by root.
    let complete: Vec<&str> = rows
        .iter()
        .filter(|row| row.base.is_none())
        .map(|row| row.root.as_str())
        .take(KEPT_COMPLETE)
        .collect();
    // Deltas fill what the complete projections leave of `KEPT`.
    let mut retained = complete.len();
    let mut removed_complete = Vec::new();
    let mut removed_deltas = Vec::new();
    for row in &rows {
        let keep = match &row.base {
            Some(base) => {
                let keep = complete.contains(&base.as_str()) && retained < KEPT;
                retained += usize::from(keep);
                keep
            }
            None => complete.contains(&row.root.as_str()),
        };
        if keep || row.root == kept {
            continue;
        }
        if row.base.is_some() {
            removed_deltas.push(row);
        } else {
            removed_complete.push(row);
        }
    }
    // Deltas first, then the complete projections, each only while it is as
    // read and no delta applies to it: a value written or touched since stays.
    for row in removed_deltas.into_iter().chain(removed_complete) {
        cache.remove_unused(&row.root, row.seq);
    }
}

/// The sequence of the most recently written or touched projection of the
/// Store at `store_root` (0 when none); `None` without a readable cache.
pub(crate) fn newest_seq(store_root: &Path) -> Option<i64> {
    Projections::open(store_root, Access::Write)?.newest_seq()
}

/// Maintenance, as `git gc` keeps only the index: removes the projections
/// recorded at or before sequence `through` whose root is not `needed` (the
/// Trees Worktrees and Rooms stand on, read after `through`) and that no kept
/// delta applies to. A value written or touched since `through` stays, and so
/// does the complete projection it applies to. Best effort: a removed
/// projection is read from the Store when needed. How many were removed.
pub(crate) fn trim(store_root: &Path, needed: &BTreeSet<String>, through: i64) -> usize {
    let Some(cache) = Projections::open(store_root, Access::Write) else {
        return 0;
    };
    let rows = cache.rows();
    let kept = |row: &ProjectionRow| row.seq > through || needed.contains(&row.root);
    let bases: BTreeSet<&str> = rows
        .iter()
        .filter(|row| kept(row))
        .filter_map(|row| row.base.as_deref())
        .collect();
    let mut removed = 0;
    // Deltas first, then the complete projections, each only if no delta still
    // applies to it (`remove_unused`, in one statement): a delta recorded
    // meanwhile keeps its base.
    for deltas in [true, false] {
        for row in &rows {
            if row.base.is_some() != deltas || kept(row) || bases.contains(row.root.as_str()) {
                continue;
            }
            if cache.remove_unused(&row.root, row.seq) {
                removed += 1;
                if let Ok(tree) = TreeId::parse(row.root.clone()) {
                    forget_complete(&tree);
                }
            }
        }
    }
    removed
}
