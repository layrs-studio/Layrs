//! Explicit delta application. The chosen source parent is the base even when
//! target history has a different merge base. No synthetic ancestry is created.
use super::*;

#[allow(clippy::too_many_arguments)]
pub fn plan_replay(
    objects: &MergeObjects,
    file_source: Option<&dyn MergeFileSource>,
    source: &StepId,
    selected_parent: Option<&StepId>,
    target: &StepId,
    inverse: bool,
    file_policy: FileMergePolicy,
    limits: GraphMergeLimits,
) -> MergeResult<InstallationBundle> {
    let files = checked_input(objects, file_source, limits)?;
    let parent = match (objects.step(source)?.parent_step_ids(), selected_parent) {
        ([], None) if !inverse => None,
        ([parent], None) => Some(parent),
        (parents, Some(parent)) if parents.contains(parent) => Some(parent),
        _ => {
            return Err(invalid(
                "replay requires an explicit actual parent for a merge; root revert is unsupported",
            ));
        }
    };
    let (bases, incoming) = if inverse {
        (
            vec![source.clone()],
            parent
                .ok_or_else(|| invalid("root revert unsupported"))?
                .clone(),
        )
    } else {
        (
            parent.cloned().into_iter().collect::<Vec<_>>(),
            source.clone(),
        )
    };
    let mut sides = vec![incoming.clone(), target.clone()];
    sides.sort();
    sides.dedup();
    let mut validator = InputValidator::new(objects, &files, limits);
    for id in sides.iter().chain(&bases) {
        validator.tree(objects.step(id)?.root_tree_id(), &mut String::new(), 0)?;
    }
    let placeholder = Step::new(
        vec![target.clone()],
        objects.steps[target].root_tree_id().clone(),
    )
    .map_err(invalid)?;
    let plan = GraphMergePlan {
        source_heads: vec![incoming],
        target_heads: vec![target.clone()],
        merge_bases: bases.clone(),
        step: placeholder,
        trees: BTreeMap::new(),
        files: BTreeMap::new(),
        conflicts: BTreeMap::new(),
        executions: vec![],
        file_policy,
        limits,
        semantic_execution: true,
        enforced_host: None,
    };
    let mut planner = Planner::new(objects, &files, None, plan);
    // A replay delta base need not be the sides' DAG merge base. Do not emit
    // a rename Conflict claiming Weave ancestry for that different operation.
    // The validator above already checked exactly this base/side closure and
    // budget, so the exact-value analysis runs on the validated input.
    if bases.len() == 1
        && sides.len() == 2
        && !renames::analyze_validated(objects, &bases[0], &sides, limits)?
            .conflicts
            .is_empty()
    {
        return Err(GraphMergeError::Unsupported(
            "resolve coupled movements in a Weave before replay".into(),
        ));
    }
    let root = planner.tree("", &objects.roots(&bases), &objects.roots(&sides), 0)?;
    planner.plan.step = Step::new(vec![target.clone()], root.clone()).map_err(invalid)?;
    planner.retain_conflicts(&root, 0)?;
    let bundle = planner.plan.installation_bundle()?;
    if bundle.canonical_len()? > limits.max_output_bytes {
        return Err(GraphMergeError::Limit("replay output bytes"));
    }
    Ok(bundle)
}
