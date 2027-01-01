use super::*;
use crate::reconciliation::{FailureAction, FileMergeLimits};
use std::{fs, path::Path};
mod ahead;
mod blocks;
mod choices;
mod crossed;
mod lazy;
mod renames;
mod replay;
mod text;

fn policy() -> FileMergePolicy {
    FileMergePolicy {
        unsupported: FailureAction::StructuralFallback,
        quota: FailureAction::Reject,
        limits: FileMergeLimits::default(),
    }
}
/// A merge without Lens, whose File content `source` holds.
fn merge_from(
    objects: &MergeObjects,
    source: Option<&dyn MergeFileSource>,
    heads: [&[StepId]; 2],
    policy: FileMergePolicy,
    limits: GraphMergeLimits,
) -> MergeResult<GraphMergePlan> {
    plan_with(None, objects, source, heads, policy, limits)
}
fn file(objects: &mut MergeObjects, name: &str, bytes: &[u8]) -> TreeEntry {
    let id = FileId::from_bytes(bytes);
    objects.files.insert(id.clone(), bytes.to_vec());
    TreeEntry::new(
        RepoPathComponent::parse(name).unwrap(),
        TreeEntryTarget::file(id),
        false,
    )
}
fn step(objects: &mut MergeObjects, entries: Vec<TreeEntry>, parents: &[StepId]) -> StepId {
    let tree = Tree::new(entries).unwrap();
    let step = Step::new(parents.to_vec(), tree.id().clone()).unwrap();
    objects.trees.insert(tree.id().clone(), tree);
    let id = step.id().clone();
    objects.steps.insert(id.clone(), step);
    id
}
fn file_step(objects: &mut MergeObjects, bytes: &[u8], parents: &[StepId]) -> StepId {
    let entry = file(objects, "code.ts", bytes);
    step(objects, vec![entry], parents)
}
fn merge(
    objects: &MergeObjects,
    source: &[StepId],
    target: &[StepId],
    policy: FileMergePolicy,
    limits: GraphMergeLimits,
) -> MergeResult<GraphMergePlan> {
    merge_from(objects, None, [source, target], policy, limits)
}
fn resolve_terms(
    objects: &MergeObjects,
    parent: &StepId,
    terms: &BTreeMap<ConflictId, ObjectId>,
    limits: GraphMergeLimits,
) -> MergeResult<InstallationBundle> {
    let choices = ConflictChoices::Terms(terms);
    resolve_conflicts(objects, None, parent, choices, limits)
}
fn resolve_replacements(
    objects: &MergeObjects,
    parent: &StepId,
    replacements: &BTreeMap<ConflictId, ConflictReplacement>,
    limits: GraphMergeLimits,
) -> MergeResult<InstallationBundle> {
    let choices = ConflictChoices::Replacements(replacements);
    resolve_conflicts(objects, None, parent, choices, limits)
}
fn plan(objects: &MergeObjects, source: &[StepId], target: &[StepId]) -> GraphMergePlan {
    merge(
        objects,
        source,
        target,
        policy(),
        GraphMergeLimits::default(),
    )
    .unwrap()
}
fn branches() -> (MergeObjects, StepId, StepId, StepId) {
    let mut objects = MergeObjects::default();
    let base = file_step(&mut objects, b"a\nb\nc\n", &[]);
    let a = file_step(&mut objects, b"A\nb\nc\n", std::slice::from_ref(&base));
    let b = file_step(&mut objects, b"a\nb\nC\n", std::slice::from_ref(&base));
    (objects, base, a, b)
}

#[test]
fn dag_merge_creates_one_canonical_join_and_is_side_order_independent() {
    let (objects, base, a, b) = branches();
    let merged = plan(&objects, std::slice::from_ref(&a), std::slice::from_ref(&b));
    assert_eq!(merged.merge_bases(), &[base]);
    let mut expected = vec![a.clone(), b.clone()];
    expected.sort();
    assert_eq!(merged.step().parent_step_ids(), expected);
    assert!(merged.conflicts().is_empty());
    let root = &merged.trees[merged.step().root_tree_id()];
    assert_eq!(
        merged.files[root.entries()[0].target().file_id().unwrap()],
        b"A\nb\nC\n"
    );
    let reverse = plan(&objects, &[b], &[a]);
    assert_eq!(merged.step(), reverse.step());
    assert_eq!(merged.trees, reverse.trees);
    assert_eq!(merged.files, reverse.files);
}

#[test]
fn already_present_sources_still_join_a_multi_head_target() {
    let (objects, _, a, b) = branches();
    let forward = plan(&objects, &[a.clone(), b.clone()], &[a.clone(), b.clone()]);
    let reverse = plan(&objects, &[b.clone(), a.clone()], &[b.clone(), a.clone()]);
    let mut parents = vec![a, b];
    parents.sort();
    assert_eq!(forward.step().parent_step_ids(), parents);
    assert_eq!(forward.step(), reverse.step());
    assert_eq!(forward.merge_bases(), reverse.merge_bases());
}

#[test]
fn conflicts_have_canonical_terms_and_keep_every_original_value() {
    let (mut objects, base, a, _) = branches();
    let b = file_step(&mut objects, b"B\nb\nc\n", std::slice::from_ref(&base));
    let merged = plan(&objects, std::slice::from_ref(&a), std::slice::from_ref(&b));
    let conflict = merged.conflicts().values().next().unwrap();
    let value = conflict.document();
    assert_eq!(value["schemaVersion"], "layrs.scm.conflict.v1");
    assert_eq!(value["bases"].as_array().unwrap().len(), 1);
    assert_eq!(value["sides"].as_array().unwrap().len(), 2);
    for term in value["bases"]
        .as_array()
        .unwrap()
        .iter()
        .chain(value["sides"].as_array().unwrap())
    {
        let mut projection = term.clone();
        projection.as_object_mut().unwrap().remove("termId");
        assert_eq!(
            term["termId"],
            json!(digest("layrs-conflict-term-v1", &projection).unwrap())
        );
        let origin = StepId::parse(term["provenance"]["stepId"].as_str().unwrap()).unwrap();
        let original = &objects.trees[objects.steps[&origin].root_tree_id()];
        assert_eq!(
            term["values"][0]["value"]["objectId"],
            json!(original.entries()[0].target().file_id().unwrap())
        );
    }
    let mut projection = value.clone();
    projection.as_object_mut().unwrap().remove("conflictId");
    assert_eq!(
        value["conflictId"],
        json!(digest("layrs-conflict-v1", &projection).unwrap())
    );
    assert_eq!(merged.conflicts(), plan(&objects, &[b], &[a]).conflicts());
    assert_eq!(value["blocks"].as_array().unwrap().len(), 1);
    // Only immutable original fragments, never rendered marker text.
    assert!(
        merged
            .files
            .values()
            .all(|bytes| !bytes.windows(7).any(|w| w == b"<<<<<<<"))
    );
}

#[test]
fn delete_modify_and_empty_file_are_distinct() {
    let (mut objects, base, a, _) = branches();
    let deleted = step(&mut objects, vec![], std::slice::from_ref(&base));
    let merged = plan(&objects, &[a], &[deleted]);
    let conflict = merged.conflicts().values().next().unwrap().document();
    assert_eq!(conflict["kind"], "delete_modify");
    assert!(
        conflict["sides"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["values"][0]["value"] == json!({"kind":"absent"}))
    );
    assert!(conflict["lensPin"].is_null());
}

#[test]
fn unrelated_roots_retain_explicit_empty_base_set() {
    let mut objects = MergeObjects::default();
    let a = file_step(&mut objects, b"first", &[]);
    let b = file_step(&mut objects, b"second", &[]);
    let merged = plan(&objects, &[a], &[b]);
    assert!(merged.merge_bases().is_empty());
    assert!(
        merged.conflicts().values().next().unwrap().document()["bases"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn criss_cross_keeps_all_bases_in_conflict_instead_of_choosing_one() {
    let (mut objects, _, a, b) = branches();
    let parents = vec![a.clone(), b.clone()];
    let left = file_step(&mut objects, b"left", &parents);
    let right = file_step(&mut objects, b"right", &parents);
    let merged = plan(&objects, &[left], &[right]);
    let mut expected = vec![a, b];
    expected.sort();
    assert_eq!(merged.merge_bases(), expected);
    let conflict = merged.conflicts().values().next().unwrap().document();
    assert_eq!(conflict["bases"].as_array().unwrap().len(), 2);
}

#[test]
fn graph_join_is_not_noop_when_tree_is_identical_but_parents_differ() {
    let (mut objects, base, a, _) = branches();
    let b = file_step(&mut objects, b"a\nb\nc\n", std::slice::from_ref(&a));
    let c = file_step(&mut objects, b"a\nb\nc\n", std::slice::from_ref(&base));
    let merged = plan(&objects, &[b], &[c]);
    assert_eq!(
        merged.step().root_tree_id(),
        objects.steps[&base].root_tree_id()
    );
    assert_eq!(merged.step().parent_step_ids().len(), 2);
    assert_eq!(
        merge(
            &objects,
            &[base],
            &[a],
            policy(),
            GraphMergeLimits::default()
        )
        .unwrap_err(),
        GraphMergeError::NoChanges
    );
}

#[test]
fn a_bit_and_a_content_changed_apart_merge_without_a_lens() {
    let (name, before, after) = ("tool", b"\0before", b"\0after");
    let mut objects = MergeObjects::default();
    let entry = file(&mut objects, name, before);
    let runs = TreeEntry::new(entry.name().clone(), entry.target().clone(), true);
    let base = step(&mut objects, vec![entry], &[]);
    let bit = step(&mut objects, vec![runs], std::slice::from_ref(&base));
    let entry = file(&mut objects, name, after);
    let content = step(&mut objects, vec![entry.clone()], &[base]);
    let expected = TreeEntry::new(entry.name().clone(), entry.target().clone(), true);
    for heads in [[&bit, &content], [&content, &bit]] {
        let [source, target] = heads.map(std::slice::from_ref);
        let merged = plan(&objects, source, target);
        assert!(merged.conflicts.is_empty() && merged.executions.is_empty());
        let root = &merged.trees[merged.step.root_tree_id()];
        assert_eq!(root.entries(), std::slice::from_ref(&expected));
    }
}
#[test]
fn directory_file_symlink_and_binary_conflicts_keep_object_kinds() {
    for kind in ["directory_file", "type", "binary"] {
        let mut objects = MergeObjects::default();
        let base_entry = file(&mut objects, "asset.bin", &[0xff]);
        let base = step(&mut objects, vec![base_entry], &[]);
        let a_entry = file(&mut objects, "asset.bin", &[0xfe]);
        let a = step(&mut objects, vec![a_entry], std::slice::from_ref(&base));
        let target = match kind {
            "directory_file" => {
                let tree = Tree::new(vec![]).unwrap();
                let id = tree.id().clone();
                objects.trees.insert(id.clone(), tree);
                TreeEntryTarget::tree(id)
            }
            "type" => {
                let link = Symlink::new("target").unwrap();
                let id = link.id().clone();
                objects.symlinks.insert(id.clone(), link);
                TreeEntryTarget::symlink(id)
            }
            _ => file(&mut objects, "asset.bin", &[0xfd]).target().clone(),
        };
        let b = step(
            &mut objects,
            vec![TreeEntry::new(
                RepoPathComponent::parse("asset.bin").unwrap(),
                target,
                false,
            )],
            &[base],
        );
        let merged = plan(&objects, &[a], &[b]);
        assert_eq!(
            merged.conflicts().values().next().unwrap().document()["kind"],
            kind
        );
    }
}

#[test]
fn multi_heads_are_all_parents_and_permutations_are_deterministic() {
    let (mut objects, base, a, b) = branches();
    let c = file_step(&mut objects, b"third", &[base]);
    let first = plan(&objects, &[a.clone(), b.clone()], std::slice::from_ref(&c));
    let second = plan(&objects, &[b, a], &[c]);
    assert_eq!(first.step(), second.step());
    assert_eq!(first.step().parent_step_ids().len(), 3);
    assert_eq!(first.conflicts(), second.conflicts());
    assert_eq!(
        first.conflicts().values().next().unwrap().document()["sides"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}

#[test]
fn missing_and_corrupt_objects_reject_before_trivial_tree_reuse() {
    let (mut objects, _, a, b) = branches();
    let file_id = objects.files.keys().next().unwrap().clone();
    objects.files.get_mut(&file_id).unwrap().push(42);
    assert!(matches!(
        merge(
            &objects,
            std::slice::from_ref(&a),
            std::slice::from_ref(&b),
            policy(),
            GraphMergeLimits::default()
        ),
        Err(GraphMergeError::Invalid(_))
    ));
    objects.files.remove(&file_id);
    assert!(matches!(
        merge(&objects, &[a], &[b], policy(), GraphMergeLimits::default()),
        Err(GraphMergeError::Missing(_))
    ));
}

#[test]
fn graph_quotas_and_duplicate_heads_reject_without_partial_plan() {
    let (objects, _, a, b) = branches();
    for limits in [
        GraphMergeLimits {
            max_paths: 0,
            ..GraphMergeLimits::default()
        },
        GraphMergeLimits {
            max_input_bytes: 0,
            ..GraphMergeLimits::default()
        },
        GraphMergeLimits {
            max_output_bytes: 0,
            ..GraphMergeLimits::default()
        },
    ] {
        assert!(matches!(
            merge(
                &objects,
                std::slice::from_ref(&a),
                std::slice::from_ref(&b),
                policy(),
                limits
            ),
            Err(GraphMergeError::Limit(_))
        ));
    }
    assert!(matches!(
        merge(
            &objects,
            &[a.clone(), a],
            &[b],
            policy(),
            GraphMergeLimits::default()
        ),
        Err(GraphMergeError::Invalid(_))
    ));
}

fn context() -> ReceiptContext {
    ReceiptContext {
        space_id: SpaceId::parse("space:test").unwrap(),
        operation_id: OperationId::parse("operation:test").unwrap(),
        created_at: Timestamp::parse("2026-09-20T00:00:00Z").unwrap(),
        gate_snapshot_id: None,
    }
}

#[test]
fn receipt_hashes_profile_executions_and_result_conflict_closure() {
    let mut objects = MergeObjects::default();
    let mut step = |text: &str, parents| {
        let files = BTreeMap::from([("for a Lens.txt".to_owned(), text.into())]);
        lazy::snapshot(&mut objects, &files, parents)
    };
    let base = step("base", &[]);
    let sides = ["one", "other"].map(|text| step(text, std::slice::from_ref(&base)));
    let mut plan = ahead::with_lens(&objects, &sides[0], &sides[1]);
    plan.enforced_host = Some(EnforcedProfile {
        module_digest: wasm_host::module_digest(),
        worker_digest: "sha256:none".into(),
        limits: Default::default(),
        packages: vec![],
        catalogue_pins: vec![],
        associations: BTreeMap::new(),
        project_selection: false,
    });
    let receipt = plan.accepted_receipt(context()).unwrap();
    assert_eq!(
        receipt.conflict_ids,
        plan.conflicts.keys().cloned().collect::<Vec<_>>()
    );
    assert_eq!(receipt.lens_executions.len(), 1);
    assert_eq!(
        receipt.lens_executions[0].conflict_id.as_ref(),
        plan.conflicts.keys().next()
    );
    let mut value = serde_json::to_value(&receipt).unwrap();
    value.as_object_mut().unwrap().remove("weaveId");
    assert_eq!(
        receipt.weave_id,
        digest("layrs-weave-receipt-v1", &value).unwrap()
    );
}

/// A source that a receipt leaves out can change the merge without a trace.
#[test]
fn a_receipt_has_the_digest_of_every_source_of_the_merge() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut left = vec![source.join("graph_merge.rs"), source.join("graph_merge")];
    while let Some(path) = left.pop() {
        if path.file_stem().unwrap() == "tests" {
            continue;
        }
        if path.is_dir() {
            let inside = fs::read_dir(&path).unwrap();
            left.extend(inside.map(|entry| entry.unwrap().path()));
        } else {
            let text = fs::read_to_string(&path).unwrap();
            assert!(receipt::SOURCES.contains(&&*text), "{}", path.display());
        }
    }
}

fn install(objects: &mut MergeObjects, plan: &GraphMergePlan) {
    objects
        .steps
        .insert(plan.step.id().clone(), plan.step.clone());
    objects.trees.extend(plan.trees.clone());
    objects.files.extend(plan.files.clone());
    objects.conflicts.extend(plan.conflicts.clone());
}

#[test]
fn existing_conflict_can_merge_again_without_losing_any_term() {
    let (mut objects, base, a, _) = branches();
    let b = file_step(&mut objects, b"B\nb\nc\n", std::slice::from_ref(&base));
    let first = plan_graph_merge(
        &objects,
        None,
        &[a],
        &[b],
        policy(),
        GraphMergeLimits::default(),
        MergeMode::Structural,
    )
    .unwrap();
    install(&mut objects, &first);
    let another = file_step(&mut objects, b"third\nb\nc\n", &[base]);
    let next = plan(&objects, std::slice::from_ref(first.step.id()), &[another]);
    let conflict = next.conflicts.values().next().unwrap().document();
    assert_eq!(conflict["sides"].as_array().unwrap().len(), 3);
    for term in first.conflicts.values().next().unwrap().document()["sides"]
        .as_array()
        .unwrap()
    {
        assert!(conflict["sides"].as_array().unwrap().contains(term));
    }
    assert!(conflict["lensPin"].is_null());
}

#[test]
fn canonical_conflict_ingress_checks_nested_ids_and_never_drops_fields() {
    let (mut objects, base, a, _) = branches();
    let b = file_step(&mut objects, b"B\nb\nc\n", &[base]);
    let merged = plan(&objects, &[a], &[b]);
    let conflict = merged.conflicts.values().next().unwrap();
    assert_eq!(
        PlannedConflict::from_canonical_bytes(&conflict.canonical_bytes().unwrap()).unwrap(),
        *conflict
    );
    let mut corrupt = conflict.0.clone();
    corrupt["sides"][0]["values"][0]["value"]["executable"] = json!(true);
    assert!(PlannedConflict::from_canonical_bytes(&canonical_json(&corrupt).unwrap()).is_err());
    let mut extra = conflict.0.clone();
    extra["ignoredData"] = json!("must not disappear");
    assert!(PlannedConflict::from_canonical_bytes(&canonical_json(&extra).unwrap()).is_err());
}

#[test]
fn tombstone_is_absent_in_merge_and_missing_tombstone_rejects() {
    let (mut objects, base, a, _) = branches();
    let tombstone = Tombstone::new(None).unwrap();
    let id = tombstone.id().clone();
    objects.tombstones.insert(id.clone(), tombstone);
    let b = step(
        &mut objects,
        vec![TreeEntry::new(
            RepoPathComponent::parse("code.ts").unwrap(),
            TreeEntryTarget::tombstone(id.clone()),
            false,
        )],
        &[base],
    );
    let merged = plan(&objects, std::slice::from_ref(&a), std::slice::from_ref(&b));
    assert_eq!(
        merged.conflicts.values().next().unwrap().document()["kind"],
        "delete_modify"
    );
    objects.tombstones.remove(&id);
    assert!(matches!(
        merge(&objects, &[a], &[b], policy(), GraphMergeLimits::default()),
        Err(GraphMergeError::Missing(_))
    ));
}

#[test]
fn partial_file_resolution_produces_descendant_and_preserves_other_conflicts() {
    let mut objects = MergeObjects::default();
    let mut create = |bytes: &[u8], parents: &[StepId]| {
        let x = file(&mut objects, "x.txt", bytes);
        let y = file(&mut objects, "y.txt", bytes);
        step(&mut objects, vec![x, y], parents)
    };
    let base = create(b"base", &[]);
    let a = create(b"left", std::slice::from_ref(&base));
    let b = create(b"right", &[base]);
    let merged = plan(&objects, &[a], &[b]);
    assert_eq!(merged.conflicts.len(), 2);
    install(&mut objects, &merged);
    let conflict = merged.conflicts.values().next().unwrap();
    let term = ObjectId::parse(conflict.0["sides"][0]["termId"].as_str().unwrap()).unwrap();
    let resolved = resolve_terms(
        &objects,
        merged.step.id(),
        &BTreeMap::from([(conflict.id(), term)]),
        GraphMergeLimits::default(),
    )
    .unwrap();
    assert_eq!(
        resolved.step.parent_step_ids(),
        std::slice::from_ref(merged.step.id())
    );
    assert_eq!(resolved.conflicts.len(), 1);
    assert_eq!(objects.conflicts.len(), 2);
    assert_ne!(resolved.step.root_tree_id(), merged.step.root_tree_id());
    let bundle = merged.installation_bundle().unwrap();
    let bytes = canonical_json(&bundle).unwrap();
    let persisted: Value = serde_json::from_slice(&bytes).unwrap();
    let recovered: Step = serde_json::from_value(persisted["step"].clone()).unwrap();
    assert_eq!(recovered, merged.step);
    for value in persisted["conflicts"].as_array().unwrap() {
        PlannedConflict::from_canonical_bytes(&canonical_json(value).unwrap()).unwrap();
    }
}

#[test]
fn a_resolution_is_bounded_by_the_conflict_and_proposes_no_folder_it_leaves_alone() {
    let mut objects = MergeObjects::default();
    let entries = (0..20).map(|n| file(&mut objects, &format!("{n:02}.txt"), b"same"));
    let folder = Tree::new(entries.collect()).unwrap();
    let kept = TreeEntry::new(
        RepoPathComponent::parse("kept").unwrap(),
        TreeEntryTarget::tree(folder.id().clone()),
        false,
    );
    objects.trees.insert(folder.id().clone(), folder);
    let version = |objects: &mut MergeObjects, bytes: &[u8], parents: &[StepId]| {
        let code = file(objects, "code.ts", bytes);
        step(objects, vec![code, kept.clone()], parents)
    };
    let base = version(&mut objects, b"base\n", &[]);
    let ours = version(&mut objects, b"ours\n", std::slice::from_ref(&base));
    let theirs = version(&mut objects, b"theirs\n", &[base]);
    let limits = GraphMergeLimits {
        max_paths: 10,
        ..GraphMergeLimits::default()
    };
    let merged = merge(&objects, &[theirs], &[ours], policy(), limits).unwrap();
    install(&mut objects, &merged);
    let (id, conflict) = merged.conflicts.iter().next().unwrap();
    let term = conflict.document()["sides"][0]["termId"].as_str().unwrap();
    let terms = BTreeMap::from([(id.clone(), ObjectId::parse(term).unwrap())]);
    let resolved = resolve_terms(&objects, merged.step.id(), &terms, limits).unwrap();
    let proposed: Vec<_> = resolved.trees.iter().map(Tree::id).collect();
    assert_eq!(proposed, [resolved.step.root_tree_id()]);
}

#[test]
fn selected_absent_term_deletes_instead_of_creating_empty_file() {
    let (mut objects, base, a, _) = branches();
    let deleted = step(&mut objects, vec![], &[base]);
    let merged = plan(&objects, &[a], &[deleted]);
    install(&mut objects, &merged);
    let conflict = merged.conflicts.values().next().unwrap();
    let term = conflict.0["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["values"][0]["value"]["kind"] == "absent")
        .unwrap();
    let resolved = resolve_terms(
        &objects,
        merged.step.id(),
        &BTreeMap::from([(
            conflict.id(),
            ObjectId::parse(term["termId"].as_str().unwrap()).unwrap(),
        )]),
        GraphMergeLimits::default(),
    )
    .unwrap();
    assert!(resolved.conflicts.is_empty());
    assert!(
        resolved
            .trees
            .iter()
            .find(|t| t.id() == resolved.step.root_tree_id())
            .unwrap()
            .entries()
            .is_empty()
    );
}

#[test]
fn conflicts_nested_inside_retained_directory_variants_remain_in_closure() {
    fn nested(objects: &mut MergeObjects, bytes: &[u8], parents: &[StepId]) -> StepId {
        let entry = file(objects, "x.txt", bytes);
        let child = Tree::new(vec![entry]).unwrap();
        let id = child.id().clone();
        objects.trees.insert(id.clone(), child);
        step(
            objects,
            vec![TreeEntry::new(
                RepoPathComponent::parse("dir").unwrap(),
                TreeEntryTarget::tree(id),
                false,
            )],
            parents,
        )
    }
    let mut objects = MergeObjects::default();
    let base = nested(&mut objects, b"base", &[]);
    let a = nested(&mut objects, b"left", std::slice::from_ref(&base));
    let b = nested(&mut objects, b"right", std::slice::from_ref(&base));
    let first = plan(&objects, &[a], &[b]);
    install(&mut objects, &first);
    let replacement = file(&mut objects, "dir", b"now a file");
    let other = step(&mut objects, vec![replacement], &[base]);
    let merged = plan(&objects, std::slice::from_ref(first.step.id()), &[other]);
    assert_eq!(merged.conflicts.len(), 2);
    assert!(
        first
            .conflicts
            .keys()
            .all(|id| merged.conflicts.contains_key(id))
    );
    install(&mut objects, &merged);
    let outer = merged
        .conflicts
        .values()
        .find(|c| c.document()["kind"] == "directory_file")
        .unwrap();
    let selected = outer.document()["sides"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["values"][0]["value"]["kind"] == "tree")
        .unwrap();
    let bundle = resolve_terms(
        &objects,
        merged.step.id(),
        &BTreeMap::from([(
            outer.id(),
            ObjectId::parse(selected["termId"].as_str().unwrap()).unwrap(),
        )]),
        GraphMergeLimits::default(),
    )
    .unwrap();
    assert_eq!(bundle.conflicts.len(), 1);
    assert_eq!(
        bundle.conflicts[0].id(),
        first.conflicts.values().next().unwrap().id()
    );
}
#[test]
fn manual_replacements_preserve_exact_bytes_modes_and_parent_conflict() {
    let (mut objects, base, a, _) = branches();
    let b = file_step(&mut objects, b"OTHER\nb\nc\n", &[base]);
    let merged = plan(&objects, &[a], &[b]);
    install(&mut objects, &merged);
    let id = merged.conflicts.keys().next().unwrap().clone();
    let original = objects.conflicts[&id].clone();
    for bytes in [vec![0, 255, 1, 13, 10], vec![]] {
        let replacements = BTreeMap::from([(
            id.clone(),
            ConflictReplacement {
                bytes: bytes.clone(),
                executable: Some(true),
            },
        )]);
        let bundle = resolve_replacements(
            &objects,
            merged.step.id(),
            &replacements,
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert_eq!(bundle.step.parent_step_ids(), [merged.step.id().clone()]);
        assert!(bundle.conflicts.is_empty());
        let root = bundle
            .trees
            .iter()
            .find(|t| t.id() == bundle.step.root_tree_id())
            .unwrap();
        let entry = &root.entries()[0];
        assert!(entry.executable());
        assert_eq!(entry.target().file_id(), Some(&FileId::from_bytes(&bytes)));
        assert_eq!(
            bundle
                .chunks
                .iter()
                .flat_map(|c| c.bytes().iter())
                .copied()
                .collect::<Vec<_>>(),
            bytes
        );
        assert_eq!(bundle.file_manifests.len(), 1);
        assert_eq!(objects.conflicts[&id], original);
        assert!(
            resolve_replacements(
                &objects,
                merged.step.id(),
                &replacements,
                GraphMergeLimits {
                    max_output_bytes: 1,
                    ..GraphMergeLimits::default()
                }
            )
            .is_err()
        );
    }
    let unknown = ConflictId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
    assert!(
        resolve_replacements(
            &objects,
            merged.step.id(),
            &BTreeMap::from([(
                unknown,
                ConflictReplacement {
                    bytes: vec![],
                    executable: Some(false)
                }
            )]),
            GraphMergeLimits::default()
        )
        .is_err()
    );
}
