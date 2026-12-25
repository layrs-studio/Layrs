//! What a checkout write teaches the change index (ADR 0025). The index is a
//! cache: failing to record it only makes the next command read more files, and
//! one bound to a write whose commit then fails is a miss.
use super::change_index::{ChangeIndex, IndexEntry, projection_digest};
use super::*;

/// The files a write proved, by path.
pub(super) type Proven = Vec<(String, IndexEntry)>;

/// The index of a checkout, resolved against the projection before a write and
/// ready for the one after it: none of it depends on the written files.
pub(super) struct PreparedIndex<'a> {
    index: ChangeIndex,
    store_root: &'a Path,
    change: &'a Change<'a>,
    digest: [u8; 32],
}

impl<'a> PreparedIndex<'a> {
    /// None for a checkout that has no index.
    pub fn load(
        store_root: &'a Path,
        worktree: &WorktreeId,
        change: &'a Change<'a>,
    ) -> Option<Self> {
        let _span = crate::perf::span("materialize.change_index_load");
        let mut index = ChangeIndex::load(store_root, worktree)?;
        index.resolve(change.before);
        Some(Self {
            index,
            store_root,
            change,
            digest: projection_digest(change.after),
        })
    }

    /// Records what the write proved, bound to its projection and, when known,
    /// to the Step it is of.
    pub fn record(mut self, proven: Proven, step: Option<&StepId>) {
        let _span = crate::perf::span("materialize.change_index");
        for path in &self.change.paths {
            self.index.remove_path(path);
        }
        for (path, entry) in proven {
            self.index.insert(path, entry);
        }
        self.index
            .bind_digested(&self.change.projection, self.change.after, &self.digest);
        if let Some(step) = step {
            self.index.set_base_step(step);
        }
        save(&self.index, self.store_root);
    }
}

/// Records the files of a first checkout.
pub(super) fn record_first(store_root: &Path, worktree: &WorktreeId, proven: Proven) {
    let _span = crate::perf::span("materialize.change_index");
    let Some(mut index) = ChangeIndex::load(store_root, worktree) else {
        return;
    };
    index.clear();
    for (path, entry) in proven {
        index.insert(path, entry);
    }
    save(&index, store_root);
}

fn save(index: &ChangeIndex, store_root: &Path) {
    if index.save(store_root).is_err() {
        crate::perf::count("materialize.change_index_unsaved", 1);
    }
}
