//! Bounds on what one batch may carry, and on what validating it may walk.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

// One initial capture of an N-file tree carries ~2N objects (manifest + chunk
// per file) plus Trees; 262,144 admits the 100k-entry checkout bound.
pub(in crate::scm_v1) const MAX_BATCH_OBJECTS: usize = 262_144;
const MAX_BATCH_ENTITIES: usize = 16_384;
// One admission per new object (spooled chunks included): same bound.
const MAX_BATCH_ADMISSIONS: usize = MAX_BATCH_OBJECTS;
const MAX_BATCH_MUTATIONS: usize = 4_096;
pub(super) const MAX_GRAPH_NODES: usize = 16_384;
pub(super) const MAX_GRAPH_EDGES: usize = 16_384;
// Object references scale with file paths/chunks, independently from history
// parent edges. Keep this bounded by the existing closure traversal budget.
pub(super) const MAX_OBJECT_DEPENDENCIES: usize = 262_144;
pub(super) const MAX_ANCESTOR_QUERIES: usize = 4_096;
pub(super) const MAX_ANCESTOR_RELATIONS: usize = 1_000_000;
// New objects only: durably admitted dependencies end the walk. Sized for an
// initial capture at MAX_BATCH_OBJECTS (each object visited once, file and
// chunk references counted as edges).
pub(super) const MAX_ADMISSION_VISITS: usize = 524_288;
pub(super) const MAX_ADMISSION_EDGE_VISITS: usize = 1_048_576;

/// Pure static preflight, before CAS preparation as well as inside admission.
/// This does not relax Step/Operation DAG limits or validate authority/closure.
pub fn preflight_batch_budgets(batch: &WriteBatch) -> Result<()> {
    require_budget(
        "batch objects",
        batch.canonical_objects().len(),
        MAX_BATCH_OBJECTS,
    )?;
    require_budget(
        "batch entities",
        batch.entity_records().len(),
        MAX_BATCH_ENTITIES,
    )?;
    require_budget(
        "batch admissions",
        batch.admissions().len(),
        MAX_BATCH_ADMISSIONS,
    )?;
    require_budget(
        "batch mutations",
        batch.mutations().len(),
        MAX_BATCH_MUTATIONS,
    )?;
    let object_edges = batch
        .canonical_objects()
        .iter()
        .try_fold(0_usize, |count, object| {
            count.checked_add(admission_dependency_count(object)).ok_or(
                StoreError::AdmissionBudgetExceeded {
                    resource: "object graph edges",
                    limit: MAX_OBJECT_DEPENDENCIES,
                },
            )
        })?;
    require_budget("object graph edges", object_edges, MAX_OBJECT_DEPENDENCIES)
}

fn admission_dependency_count(object: &CanonicalObject) -> usize {
    match object {
        CanonicalObject::Product(value) => value.direct_dependencies().len(),
        CanonicalObject::ChunkRaw(_)
        | CanonicalObject::Symlink(_)
        | CanonicalObject::Tombstone(_)
        | CanonicalObject::Conflict(_) => 0,
        CanonicalObject::FileManifest(value) => value.chunks().len(),
        CanonicalObject::Tree(value) => value.entries().len(),
        CanonicalObject::Step(value) => 1 + value.parent_step_ids().len(),
        CanonicalObject::RepositoryView(value) => {
            value
                .layer_heads()
                .iter()
                .map(|heads| heads.step_ids().len())
                .sum::<usize>()
                + value
                    .worktrees()
                    .iter()
                    .map(|state| {
                        usize::from(state.base_step_id().is_some())
                            + usize::from(state.materialized_tree_id().is_some())
                    })
                    .sum::<usize>()
        }
    }
}

pub(super) fn require_budget(resource: &'static str, actual: usize, limit: usize) -> Result<()> {
    if actual > limit {
        Err(StoreError::AdmissionBudgetExceeded { resource, limit })
    } else {
        Ok(())
    }
}

/// A bound on what validation walks, charged as it goes.
pub(super) struct Budget {
    resource: &'static str,
    limit: usize,
    spent: AtomicUsize,
}

impl Budget {
    pub(super) fn new(resource: &'static str, limit: usize) -> Self {
        Self {
            resource,
            limit,
            spent: AtomicUsize::new(0),
        }
    }

    pub(super) fn charge(&self, amount: usize) -> Result<()> {
        let spent = self.spent.fetch_add(amount, Ordering::Relaxed);
        require_budget(self.resource, spent.saturating_add(amount), self.limit)
    }
}
