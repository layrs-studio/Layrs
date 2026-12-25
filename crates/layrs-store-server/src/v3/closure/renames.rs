//! Reproduce exact rename policy from authorized immutable source Trees.
//! Shape/hash validation alone never permits a coupled placement reference.
use super::*;
use layrs_core::scm::TreeId;
use layrs_weave::graph_merge::{GraphMergeLimits, MergeObjects, validate_conflict_layout};

pub(super) fn matches_receipt(
    conflict: &layrs_weave::graph_merge::PlannedConflict,
    record: &layrs_sync::v3::WeaveReceiptRecord,
) -> bool {
    use layrs_sync::v3::MergeBase;
    let sides = record
        .source_heads
        .iter()
        .chain(&record.target_heads_before)
        .map(StepId::as_str)
        .collect::<BTreeSet<_>>();
    let bases = record
        .merge_bases
        .iter()
        .filter_map(|b| match b {
            MergeBase::Step { step_id, .. } => Some(step_id.as_str()),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    origins(conflict, "sides") == sides
        && origins(conflict, "bases") == bases
        && bases.len() == record.merge_bases.len()
}

/// The Steps that the terms of one role come from.
fn origins<'a>(
    conflict: &'a layrs_weave::graph_merge::PlannedConflict,
    role: &str,
) -> BTreeSet<&'a str> {
    let terms = conflict.document()[role].as_array().unwrap().iter();
    terms
        .map(|term| term["provenance"]["stepId"].as_str().unwrap())
        .collect()
}

pub(super) async fn validate(
    repo: &PgV3Repository,
    space: &SpaceId,
    closure: &mut VerifiedClosure,
    steps: &mut SpaceSteps,
    roots: &BTreeSet<TreeId>,
    byte_budget: &mut u64,
) -> V3StoreResult<()> {
    if !closure
        .conflict_documents
        .values()
        .any(|c| c.is_multi_placement())
    {
        return Ok(());
    }
    let limits = GraphMergeLimits::default();
    let mut objects = MergeObjects {
        trees: closure
            .trees
            .iter()
            .map(|t| (t.id().clone(), t.clone()))
            .collect(),
        conflicts: closure.conflict_documents.clone(),
        ..MergeObjects::default()
    };
    let mut level = BTreeSet::new();
    for conflict in objects
        .conflicts
        .values()
        .filter(|c| c.is_multi_placement())
    {
        for id in conflict.document()["originStepIds"].as_array().unwrap() {
            let id =
                StepId::parse(id.as_str().unwrap()).map_err(|_| V3StoreError::IdentityMismatch)?;
            level.insert(steps.get(&id).await?.root_tree_id().clone());
        }
        // The merge library finds the bases of the sides again.
        let sides = origins(conflict, "sides").into_iter().map(StepId::parse);
        let sides: Vec<_> = sides
            .collect::<Result<_, _>>()
            .map_err(|_| V3StoreError::IdentityMismatch)?;
        steps.merge_bases(&sides).await?;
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
    for conflict in objects
        .conflicts
        .values()
        .filter(|c| c.is_multi_placement())
    {
        conflict
            .validate_rename_context(&objects, limits)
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
