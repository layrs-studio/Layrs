//! Remote canonical hashes do not establish the truth of rename provenance.
use super::*;
use layrs_weave::graph_merge::{
    validate_conflict_layout, GraphMergeLimits, MergeObjects, PlannedConflict,
};

/// Checks the Conflicts that the new Steps place, against the whole history when
/// one of them comes from a rename. What `graph` leaves out is read in `held`.
pub(super) fn validate(graph: &GraphObjects, held: Option<&NativeScmReader>) -> RemoteResult<()> {
    let mut objects = MergeObjects::default();
    let roots = graph.steps.values().map(Step::root_tree_id);
    for id in graph.conflicts_under(roots, held)? {
        let conflict = graph.object(&StoreObjectId::Conflict(id), held)?;
        add(&mut objects, &conflict)?;
    }
    if !objects.conflicts.values().any(|c| c.is_multi_placement()) {
        return Ok(());
    }
    let mut pending: Vec<_> = graph.objects.keys().cloned().collect();
    let mut met = BTreeSet::new();
    while let Some(id) = pending.pop() {
        let judged = matches!(
            id,
            StoreObjectId::Step(_) | StoreObjectId::Tree(_) | StoreObjectId::Conflict(_)
        );
        if judged && met.insert(id.clone()) {
            let object = graph.object(&id, held)?;
            pending.extend(graph::Names::of(&object)?.objects);
            add(&mut objects, &object)?;
        }
    }
    let limits = GraphMergeLimits::default();
    if objects.steps.len() > limits.max_steps {
        return Err(NativeRemoteError::Invalid("rename source Step budget"));
    }
    for conflict in objects
        .conflicts
        .values()
        .filter(|c| c.is_multi_placement())
    {
        conflict
            .validate_rename_context(&objects, limits)
            .map_err(|_| {
                NativeRemoteError::Invalid("remote rename differs from original Trees or ancestry")
            })?;
    }
    let roots = objects
        .steps
        .values()
        .map(|s| s.root_tree_id().clone())
        .collect::<BTreeSet<_>>();
    validate_conflict_layout(&objects, &roots.into_iter().collect::<Vec<_>>(), limits).map_err(
        |_| {
            NativeRemoteError::Invalid(
                "remote rename anchor occurrences are incomplete or misplaced",
            )
        },
    )
}

fn add(objects: &mut MergeObjects, object: &CanonicalObject) -> RemoteResult<()> {
    match object {
        CanonicalObject::Step(step) => {
            objects.steps.insert(step.id().clone(), step.clone());
        }
        CanonicalObject::Tree(tree) => {
            objects.trees.insert(tree.id().clone(), tree.clone());
        }
        CanonicalObject::Conflict(conflict) => {
            let parsed = PlannedConflict::from_canonical_bytes(conflict.canonical_json())
                .map_err(|_| NativeRemoteError::Invalid("invalid remote Conflict"))?;
            objects.conflicts.insert(parsed.id(), parsed);
        }
        _ => (),
    }
    Ok(())
}
