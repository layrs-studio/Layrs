use super::{NativeClientError, Result};
use layrs_core::scm::{FileId, FileManifest, TreeId};
use layrs_store::scm::CanonicalObject;
use layrs_store_local::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use std::{collections::BTreeMap, sync::Arc};
#[cfg(any(test, feature = "test-support"))]
mod builder;
mod content;
mod folders;
#[cfg(test)]
mod lot_tests;
mod spool;
#[cfg(any(test, feature = "test-support"))]
pub use builder::SnapshotBuilder;
pub(super) use content::{CapturedContent, Lot};
pub(super) use folders::Base;
pub use spool::SnapshotChunkSpool;

/// What a capture found. A copy of it shares the content, which nothing is added to.
#[derive(Clone, Debug)]
pub struct PreparedSnapshot {
    root_tree_id: TreeId,
    pub(super) objects: Vec<CanonicalObject>,
    pub(super) chunks: Arc<SnapshotChunkSpool>,
}
impl PreparedSnapshot {
    /// A capture that found exactly its base projection: no new object, and
    /// the root is that projection's Tree (what building it would give).
    pub(super) fn unchanged(root_tree_id: TreeId) -> Self {
        Self {
            root_tree_id,
            objects: Vec::new(),
            chunks: Arc::default(),
        }
    }

    pub fn root_tree_id(&self) -> &TreeId {
        &self.root_tree_id
    }
    pub fn objects(&self) -> &[CanonicalObject] {
        &self.objects
    }
}
