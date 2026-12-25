//! A new pinned Conflict comes from a validated Weave or a monotonic resolution
//! of the exact Conflict at the same path in one of its direct parent Steps.
use super::*;
use layrs_core::scm::{Step, TreeEntry};
use layrs_sync::v3::{ProductEnvelope, WeaveReceiptRecord};
use layrs_weave::graph_merge::PlannedConflict;
use serde_json::Value;

/// Entries that lead to the Conflicts of the new Steps.
const MAX_ENTRIES: usize = 100_000;

pub(crate) async fn validate(
    repo: &PgV3Repository,
    space: &SpaceId,
    new_steps: &[Step],
    steps: &mut SpaceSteps,
    products: &[ProductEnvelope],
    closure: &mut VerifiedClosure,
) -> V3StoreResult<()> {
    let VerifiedClosure {
        objects,
        trees,
        conflict_documents,
        ..
    } = closure;
    let checked: BTreeMap<_, _> = (conflict_documents.iter())
        .filter(|(_, c)| !c.document()["lensPin"].is_null() || c.is_multi_placement())
        .collect();
    if checked.is_empty() {
        return Ok(());
    }
    let mut byte_budget = 0;
    for descriptor in objects.values() {
        charge_closure(&mut byte_budget, descriptor.canonical_byte_len)?;
    }
    let leading = leading_entries(trees, &checked);
    let mut weaves = BTreeMap::<_, Vec<_>>::new();
    for product in products {
        if let ProductEnvelope::Weave { record, .. } = product {
            weaves
                .entry(&record.result_step_id)
                .or_default()
                .push(record);
        }
    }
    let mut visited = 0;
    for step in new_steps {
        let weaves = weaves.get(step.id()).map_or(&[][..], Vec::as_slice);
        let mut pending = vec![(String::new(), step.root_tree_id())];
        while let Some((prefix, tree)) = pending.pop() {
            for entry in leading.get(tree).into_iter().flatten() {
                visited += 1;
                if visited > MAX_ENTRIES {
                    return Err(V3StoreError::LimitExceeded {
                        resource: "entries that lead to Conflicts",
                        limit: MAX_ENTRIES as u64,
                    });
                }
                let name = entry.name().as_str();
                let path = match prefix.as_str() {
                    "" => name.to_owned(),
                    prefix => format!("{prefix}/{name}"),
                };
                let id = match entry.target() {
                    TreeEntryTarget::Tree { tree_id } => {
                        pending.push((path, tree_id));
                        continue;
                    }
                    TreeEntryTarget::Conflict { conflict_id } => conflict_id,
                    _ => continue,
                };
                let conflict = checked[id];
                let anchors = conflict.anchor_paths();
                let anchors = anchors.map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
                if !anchors.iter().any(|anchor| anchor.as_str() == path) {
                    return Err(V3StoreError::IdentityMismatch);
                }
                if weaves.iter().any(|weave| made_by(weave, id, conflict)) {
                    continue;
                }
                let mut inherited = false;
                for parent in step.parent_step_ids() {
                    let parent_step = steps.get(parent).await?;
                    let Some(entry) = conflicts::entry_at(repo, space, parent_step, &path).await?
                    else {
                        continue;
                    };
                    let TreeEntryTarget::Conflict { conflict_id: old } = entry.target() else {
                        continue;
                    };
                    if old == id {
                        inherited = true;
                        break;
                    }
                    let old = ObjectId::parse(old.as_str()).expect("typed Conflict");
                    let descriptor = load_space_descriptor(repo.pool(), space, &old).await?;
                    if descriptor.kind != ObjectKind::Conflict {
                        return Err(V3StoreError::IdentityMismatch);
                    }
                    charge_closure(&mut byte_budget, descriptor.canonical_byte_len)?;
                    let bytes =
                        read_canonical_object(repo.cas().as_ref(), &descriptor, MAX_OBJECT_BYTES)
                            .await?;
                    let before = PlannedConflict::from_canonical_bytes(&bytes)
                        .map_err(|e| V3StoreError::CorruptObject(e.to_string()))?;
                    if monotonic(before.document(), conflict.document()) {
                        if objects.len() >= walk::MAX_OBJECTS && !objects.contains_key(&old) {
                            return Err(V3StoreError::LimitExceeded {
                                resource: "Conflict lineage closure",
                                limit: walk::MAX_OBJECTS as u64,
                            });
                        }
                        objects.insert(old, descriptor);
                        inherited = true;
                        break;
                    }
                }
                if !inherited {
                    return Err(V3StoreError::InvalidDescriptor(
                        "pinned Conflict needs a matching Weave or parent resolution".into(),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The entries of each Tree through which a checked Conflict is reached. What
/// leads to none, nearly all of a project, is then met once and not once per
/// Step.
fn leading_entries<'t>(
    trees: &'t BTreeMap<TreeId, Tree>,
    checked: &BTreeMap<&ConflictId, &PlannedConflict>,
) -> BTreeMap<&'t TreeId, Vec<&'t TreeEntry>> {
    let mut holders = BTreeMap::<_, Vec<_>>::new();
    let mut pending = Vec::new();
    for tree in trees.values() {
        for entry in tree.entries() {
            let target = entry.target();
            if let Some(child) = target.tree_id() {
                holders.entry(child).or_default().push((tree.id(), entry));
            } else if target
                .conflict_id()
                .is_some_and(|id| checked.contains_key(id))
            {
                pending.push((tree.id(), entry));
            }
        }
    }
    let mut leading = BTreeMap::<_, Vec<_>>::new();
    while let Some((tree, entry)) = pending.pop() {
        let entries = leading.entry(tree).or_default();
        entries.push(entry);
        if entries.len() == 1 {
            pending.extend(holders.get(tree).into_iter().flatten().copied());
        }
    }
    leading
}

/// Whether this Weave made the Conflict.
fn made_by(weave: &WeaveReceiptRecord, id: &ConflictId, conflict: &PlannedConflict) -> bool {
    weave.conflict_ids.contains(id)
        && (!conflict.is_multi_placement() || renames::matches_receipt(conflict, weave))
}

fn monotonic(old: &Value, new: &Value) -> bool {
    if old == new {
        return true;
    }
    let mut before = old.clone();
    let mut after = new.clone();
    for key in ["conflictId", "resolutionState"] {
        before.as_object_mut().unwrap().remove(key);
        after.as_object_mut().unwrap().remove(key);
    }
    let old_blocks = before["blocks"].as_array_mut().unwrap();
    let new_blocks = after["blocks"].as_array_mut().unwrap();
    if old_blocks.len() != new_blocks.len() || old_blocks.is_empty() {
        return false;
    }
    for (old, new) in old_blocks.iter_mut().zip(new_blocks) {
        if !old["resolution"].is_null() && old["resolution"] != new["resolution"] {
            return false;
        }
        old["resolution"] = Value::Null;
        new["resolution"] = Value::Null;
    }
    before == after
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_resolution_retains_origins_and_never_rewrites_a_decision() {
        let old = serde_json::json!({"conflictId":"a","resolutionState":"unresolved","originStepIds":["origin"],"blocks":[{"blockId":"one","resolution":null},{"blockId":"two","resolution":null}]});
        let mut new = old.clone();
        new["conflictId"] = "b".into();
        new["resolutionState"] = "partial".into();
        new["blocks"][0]["resolution"] = serde_json::json!({"termId":"base"});
        assert!(monotonic(&old, &new));
        let mut forged = new.clone();
        forged["originStepIds"][0] = "other".into();
        assert!(!monotonic(&old, &forged));
        forged = new.clone();
        forged["blocks"][0]["resolution"]["termId"] = "other".into();
        assert!(!monotonic(&new, &forged));
    }
}
