//! Check the Conflicts of renames against authorized immutable source Trees.
//! Shape/hash validation alone never permits a coupled placement reference.
use super::*;
use layrs_weave::graph_merge::{
    GraphMergeLimits, MergeObjects, PlannedConflict, RenameMerge, validate_conflict_layout,
};

/// Whether a Conflict of a rename names the merge that `record` tells.
pub(super) fn matches_receipt(
    conflict: &PlannedConflict,
    record: &layrs_sync::v3::WeaveReceiptRecord,
) -> bool {
    use layrs_sync::v3::MergeBase;
    let sides = record
        .source_heads
        .iter()
        .chain(&record.target_heads_before);
    let sides: BTreeSet<_> = sides.collect();
    let bases = record.merge_bases.iter().map(|base| match base {
        MergeBase::Step { step_id, .. } => Some(step_id),
        _ => None,
    });
    RenameMerge::of([conflict]).iter().all(|merge| {
        merge.sides().iter().eq(sides.iter().copied())
            && merge.bases().iter().map(Some).eq(bases.clone())
    })
}

pub(super) async fn validate(
    repo: &PgV3Repository,
    space: &SpaceId,
    closure: &mut VerifiedClosure,
    steps: &mut SpaceSteps,
    roots: &BTreeSet<TreeId>,
    byte_budget: &mut u64,
) -> V3StoreResult<()> {
    let merges = RenameMerge::of(closure.conflict_documents.values());
    if merges.is_empty() {
        return Ok(());
    }
    let limits = GraphMergeLimits::default();
    let mut objects = MergeObjects {
        trees: closure.trees.clone(),
        conflicts: closure.conflict_documents.clone(),
        ..MergeObjects::default()
    };
    let mut level = BTreeSet::new();
    for merge in &merges {
        for id in merge.bases().iter().chain(merge.sides()) {
            level.insert(steps.get(id).await?.root_tree_id().clone());
        }
        // The merge library finds the bases of the sides again.
        steps.merge_bases(merge.sides()).await?;
    }
    objects.steps = steps.read().clone();
    let mut seen = BTreeSet::new();
    let mut paths = 0;
    let mut depth = 0;
    while !level.is_empty() {
        within(depth, limits.max_depth, "depth of the merged Trees")?;
        read_trees(repo, space, &level, &mut objects.trees, byte_budget).await?;
        let mut next = BTreeSet::new();
        for id in level {
            let entries = objects.trees[&id].entries();
            paths += entries.len();
            within(paths, limits.max_input_paths, "paths of the merged Trees")?;
            next.extend(entries.iter().filter_map(|e| e.target().tree_id().cloned()));
            seen.insert(id);
        }
        next.retain(|id| !seen.contains(id));
        level = next;
        depth += 1;
    }
    // Origin snapshots are proof input, not additional live result roots.
    // Their old Conflict objects must not be added to the Weave conflict set.
    for merge in &merges {
        merge
            .validate(&objects, limits)
            .map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
    }
    validate_conflict_layout(&objects, &roots.iter().cloned().collect::<Vec<_>>(), limits)
        .map_err(|e| V3StoreError::CorruptObject(e.to_string()))
}

fn within(count: usize, limit: usize, resource: &'static str) -> V3StoreResult<()> {
    if count > limit {
        let limit = limit as u64;
        return Err(V3StoreError::LimitExceeded { resource, limit });
    }
    Ok(())
}

/// Adds to `trees` those of `ids` it lacks.
async fn read_trees(
    repo: &PgV3Repository,
    space: &SpaceId,
    ids: &BTreeSet<TreeId>,
    trees: &mut BTreeMap<TreeId, Tree>,
    byte_budget: &mut u64,
) -> V3StoreResult<()> {
    let lacking: Vec<_> = ids.iter().filter(|id| !trees.contains_key(id)).collect();
    let names = lacking.iter().map(|id| id.as_str()).collect();
    let descriptors = load_descriptors(repo, space, names).await?;
    let mut wanted = Vec::with_capacity(lacking.len());
    for id in &lacking {
        let descriptor = descriptors.get(id.as_str()).ok_or(V3StoreError::NotFound)?;
        if descriptor.kind != ObjectKind::Tree {
            return Err(V3StoreError::IdentityMismatch);
        }
        charge_closure(byte_budget, descriptor.canonical_byte_len)?;
        wanted.push(descriptor);
    }
    let mut read = read_ahead(repo, wanted.into_iter());
    for id in lacking {
        let bytes = read.next().await.expect("one read per Tree")?;
        let tree: Tree = serde_json::from_slice(&bytes)
            .map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
        if tree.id() != id {
            return Err(V3StoreError::IdentityMismatch);
        }
        trees.insert(id.clone(), tree);
    }
    Ok(())
}
