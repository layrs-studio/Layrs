//! Exact restricted publications use the ordinary atomic Sync commit/Gates.
//! Internal preparation supplies all file bytes and reconstructs all changed
//! Trees; clients can never nominate an arbitrary full Tree or privileged actor.
use super::closure::MAX_OBJECT_BYTES;
use super::*;
use layrs_core::scm::{LayerHeadSet, ObjectId, RepositoryView, Step, Tree, TreeEntryTarget};
use layrs_sync::v3::*;
use std::collections::BTreeMap;

mod candidate;
mod integrate;
mod prepare;
mod scoped;
pub use candidate::{ScopedPatchCandidate, load_candidate};
use path_patch_scope::{PatchIdentity, ScopedPatch};

pub struct PgPathPatchService {
    repository: PgV3Repository,
    cursors: EventCursorCodec,
}
impl PgPathPatchService {
    pub fn new(repository: PgV3Repository, cursors: EventCursorCodec) -> Self {
        Self {
            repository,
            cursors,
        }
    }
}

fn invalid(error: impl std::fmt::Display) -> V3StoreError {
    V3StoreError::InvalidDescriptor(error.to_string())
}
