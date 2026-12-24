//! What tests force for the Store at one root, in this process. A product
//! build forces nothing.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Forced {
    /// The largest pack a batch registers inline.
    pub(super) inline_pack_limit: Option<usize>,
    /// The in-batch consolidation budget, on disk and decompressed.
    pub(super) consolidation_budget: Option<u64>,
    /// The largest decompressed total of packs copied clustered.
    pub(super) cluster_max_raw: Option<u64>,
    /// The page count past which maintenance rewrites the metadata database.
    pub(super) vacuum_min_pages: Option<u64>,
}

#[cfg(not(any(test, feature = "test-support")))]
pub(super) fn forced(_root: &std::path::Path) -> Forced {
    Forced::default()
}

#[cfg(any(test, feature = "test-support"))]
pub(super) use setters::forced;
#[cfg(any(test, feature = "test-support"))]
pub use setters::{
    set_cluster_max_raw, set_consolidation_budget, set_inline_pack_limit, set_vacuum_min_pages,
};

#[cfg(any(test, feature = "test-support"))]
mod setters {
    use super::Forced;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf, absolute};
    use std::sync::{LazyLock, Mutex, PoisonError};

    static FORCED: LazyLock<Mutex<HashMap<PathBuf, Forced>>> = LazyLock::new(Default::default);

    fn with<T>(root: &Path, visit: impl FnOnce(&mut Forced) -> T) -> T {
        let root = absolute(root).unwrap_or_else(|_| root.to_path_buf());
        let mut stores = FORCED.lock().unwrap_or_else(PoisonError::into_inner);
        visit(stores.entry(root).or_default())
    }

    pub(in crate::scm_v1) fn forced(root: &Path) -> Forced {
        with(root, |forced| *forced)
    }

    /// Test support: packs of at most `bytes` are registered inline (0:
    /// always a file). For the Store at `root` in this process, as the
    /// others; `None` restores the default.
    pub fn set_inline_pack_limit(root: &Path, bytes: Option<usize>) {
        with(root, |forced| forced.inline_pack_limit = bytes);
    }

    /// Test support: a batch's own consolidation writes at most `bytes`, on
    /// disk and decompressed; larger packs wait for maintenance.
    pub fn set_consolidation_budget(root: &Path, bytes: Option<u64>) {
        with(root, |forced| forced.consolidation_budget = bytes);
    }

    /// Test support: packs of at most `bytes` decompressed are copied
    /// clustered (0: always the plain copy).
    pub fn set_cluster_max_raw(root: &Path, bytes: Option<u64>) {
        with(root, |forced| forced.cluster_max_raw = bytes);
    }

    /// Test support: maintenance rewrites a metadata database of `pages` or
    /// more.
    pub fn set_vacuum_min_pages(root: &Path, pages: Option<u64>) {
        with(root, |forced| forced.vacuum_min_pages = pages);
    }
}
