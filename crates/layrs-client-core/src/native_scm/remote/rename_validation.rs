//! Remote canonical hashes do not establish the truth of rename provenance.
use super::*;
use layrs_graph::scm::Ancestry;
use layrs_weave::graph_merge::{
    validate_conflict_layout, GraphMergeLimits, MergeObjects, PlannedConflict,
};

/// Checks the Conflicts that the new Steps place when one of them comes from a
/// rename: it is found again in the Steps that it names. As on the server, each
/// limit is for one merge, or one Step, however long the history is. What
/// `graph` leaves out is read in `held`.
pub(super) fn validate(
    graph: &GraphObjects,
    held: Option<&NativeScmReader>,
    check: impl Fn() -> RemoteResult<()>,
) -> RemoteResult<()> {
    let roots: BTreeSet<_> = graph.steps.values().map(Step::root_tree_id).collect();
    let mut objects = MergeObjects::default();
    for id in graph.conflicts_under(roots.iter().copied(), held)? {
        let object = graph.object(&StoreObjectId::Conflict(id), held)?;
        let CanonicalObject::Conflict(conflict) = object.as_ref() else {
            unreachable!("read by its typed id")
        };
        let conflict = PlannedConflict::from_canonical_bytes(conflict.canonical_json())
            .map_err(|_| NativeRemoteError::Invalid("invalid remote Conflict"))?;
        objects.conflicts.insert(conflict.id(), conflict);
    }
    let renames = objects.conflicts.values();
    let renames: Vec<_> = renames
        .filter(|conflict| conflict.is_multi_placement())
        .cloned()
        .collect();
    if renames.is_empty() {
        return Ok(());
    }
    let limits = GraphMergeLimits::default();
    let mut origins = BTreeSet::new();
    let mut merges = BTreeSet::new();
    for conflict in &renames {
        let sides = steps_of(conflict, "sides")?;
        origins.extend(steps_of(conflict, "bases")?);
        origins.extend(sides.iter().cloned());
        merges.insert(sides);
    }
    let mut read = |id: &StepId| {
        let step = graph.step(id, held)?;
        let parents = step.parent_step_ids().to_vec();
        objects.steps.insert(id.clone(), step.into_owned());
        RemoteResult::Ok(parents)
    };
    for sides in &merges {
        Ancestry::read(sides, &mut read)?.merge_bases(&mut read)?;
    }
    for id in &origins {
        read(id)?;
    }
    let origins = origins.iter().map(|id| objects.steps[id].root_tree_id());
    graph.visit_trees(origins.chain(roots.iter().copied()), held, |tree| {
        objects.trees.insert(tree.id().clone(), tree.clone());
    })?;
    for conflict in &renames {
        check()?;
        conflict
            .validate_rename_context(&objects, limits)
            .map_err(|_| {
                NativeRemoteError::Invalid("remote rename differs from original Trees or ancestry")
            })?;
    }
    let conflicted = leading_to_conflicts(&objects.trees);
    for root in roots.into_iter().filter(|root| conflicted.contains(root)) {
        check()?;
        validate_conflict_layout(&objects, std::slice::from_ref(root), limits).map_err(|_| {
            NativeRemoteError::Invalid(
                "remote rename anchor occurrences are incomplete or misplaced",
            )
        })?;
    }
    Ok(())
}

/// The Steps that the terms `role` of `conflict` come from.
fn steps_of(conflict: &PlannedConflict, role: &str) -> RemoteResult<Vec<StepId>> {
    let terms = conflict.document()[role].as_array();
    let terms = terms.expect("validated terms").iter();
    let step = |term: &serde_json::Value| {
        let id = term["provenance"]["stepId"].as_str();
        Ok(StepId::parse(id.expect("validated provenance"))?)
    };
    terms.map(step).collect()
}

/// The Trees that place a Conflict, themselves or below.
fn leading_to_conflicts(trees: &BTreeMap<TreeId, Tree>) -> BTreeSet<&TreeId> {
    let mut above = BTreeMap::<_, Vec<_>>::new();
    let mut pending = Vec::new();
    for (id, tree) in trees {
        for entry in tree.entries() {
            match entry.target() {
                TreeEntryTarget::Tree { tree_id } => above.entry(tree_id).or_default().push(id),
                TreeEntryTarget::Conflict { .. } => pending.push(id),
                _ => (),
            }
        }
    }
    let mut leading = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if leading.insert(id) {
            pending.extend(above.get(id).into_iter().flatten());
        }
    }
    leading
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_weave::graph_merge::{plan_graph_merge, MergeMode};
    use layrs_weave::reconciliation::FileMergePolicy;

    fn tree(objects: &mut MergeObjects, entries: &[(&str, TreeEntryTarget)]) -> TreeId {
        let entry = |(name, target): &(&str, TreeEntryTarget)| {
            TreeEntry::new(
                RepoPathComponent::parse(*name).unwrap(),
                target.clone(),
                false,
            )
        };
        let tree = Tree::new(entries.iter().map(entry).collect()).unwrap();
        objects.trees.insert(tree.id().clone(), tree.clone());
        tree.id().clone()
    }
    fn step(objects: &mut MergeObjects, root: TreeId, parents: &[&StepId]) -> StepId {
        let step = Step::new(parents.iter().copied().cloned().collect(), root).unwrap();
        objects.steps.insert(step.id().clone(), step.clone());
        step.id().clone()
    }

    #[test]
    fn a_rename_conflict_does_not_answer_for_the_whole_history() {
        let mut objects = MergeObjects::default();
        let mut file = |bytes: &[u8]| {
            let id = FileId::from_bytes(bytes);
            objects.files.insert(id.clone(), bytes.to_vec());
            TreeEntryTarget::file(id)
        };
        let [value, changed] = [file(b"value"), file(b"changed")];
        // An old Step of more paths than a merge may read, in a few Trees.
        let mut folder = tree(&mut objects, &[("file", value.clone())]);
        for _ in 0..24 {
            let twice = ["one", "two"].map(|name| (name, TreeEntryTarget::tree(folder.clone())));
            folder = tree(&mut objects, &twice);
        }
        let old = step(&mut objects, folder, &[]);
        let root = tree(&mut objects, &[("a", value.clone())]);
        let base = step(&mut objects, root, &[&old]);
        let root = tree(&mut objects, &[("b", value)]);
        let moved = step(&mut objects, root, &[&base]);
        let root = tree(&mut objects, &[("a", changed)]);
        let edited = step(&mut objects, root, &[&base]);
        let merged = plan_graph_merge(
            &objects,
            None,
            &[moved],
            &[edited],
            FileMergePolicy::default(),
            GraphMergeLimits::default(),
            MergeMode::Structural,
        )
        .unwrap()
        .installation_bundle()
        .unwrap();

        let mut graph = GraphObjects::default();
        let steps = objects.steps.into_values().chain([merged.step]);
        let trees = objects.trees.into_values().chain(merged.trees);
        let conflicts = merged.conflicts.iter().map(|conflict| {
            let bytes = conflict.canonical_bytes().unwrap();
            CanonicalObject::Conflict(CanonicalConflict::new(conflict.id(), &bytes).unwrap())
        });
        assert!(merged.conflicts[0].is_multi_placement());
        for object in (steps.map(CanonicalObject::Step))
            .chain(trees.map(CanonicalObject::Tree))
            .chain(conflicts)
        {
            graph.insert(object).unwrap();
        }
        validate(&graph, None, || Ok(())).unwrap();
    }
}
