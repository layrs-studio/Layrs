//! Bounds on what one batch may carry, and on what validating it may walk.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

// A file is two objects (manifest and chunk). A capture stores the rest of a
// larger folder ahead of its Step, in batches of its own.
pub const MAX_BATCH_OBJECTS: usize = 262_144;
const MAX_BATCH_ENTITIES: usize = 16_384;
// One admission per new object (spooled chunks included): same bound.
const MAX_BATCH_ADMISSIONS: usize = MAX_BATCH_OBJECTS;
const MAX_BATCH_MUTATIONS: usize = 4_096;
// The history the complete resolver loads.
pub(super) const MAX_GRAPH_NODES: usize = 16_384;
pub(super) const MAX_GRAPH_EDGES: usize = 16_384;
// What one object may name. The references of a whole batch have no bound:
// they are part of its objects, already in memory, and validating them looks
// each up without keeping it.
pub const MAX_OBJECT_DEPENDENCIES: usize = 262_144;
pub(super) const MAX_ANCESTOR_QUERIES: usize = 4_096;
pub(super) const MAX_ANCESTOR_RELATIONS: usize = 1_000_000;
// What a batch admits, and as much again that the Store holds. A batch for one Space
// adds what its objects name; the closure of a Weave has this alone.
pub(super) const MAX_ADMISSION_VISITS: usize = 2 * MAX_BATCH_ADMISSIONS;
// References of the objects a walk reads from the Store and keeps in memory.
pub(super) const MAX_ADMISSION_EDGE_VISITS: usize = 1_048_576;

/// Pure static preflight, before CAS preparation as well as inside admission.
/// This does not relax Step/Operation DAG limits or validate authority/closure.
/// Returns how many references its objects hold, but those of a Conflict.
pub fn preflight_batch_budgets(batch: &WriteBatch) -> Result<usize> {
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
    batch.canonical_objects().iter().try_fold(0, |all, object| {
        let references = admission_dependency_count(object);
        require_budget(
            "references of one object",
            references,
            MAX_OBJECT_DEPENDENCIES,
        )?;
        Ok(all + references)
    })
}

pub(super) fn admission_dependency_count(object: &CanonicalObject) -> usize {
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
