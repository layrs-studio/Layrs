use super::*;
use crate::graph_merge::RenameMerge;
use crate::graph_merge::renames::conflicts as rename_conflicts;

fn snapshot(objects: &mut MergeObjects, files: &[(&str, &[u8])], parents: &[StepId]) -> StepId {
    let entries = files
        .iter()
        .map(|(path, bytes)| file(objects, path, bytes))
        .collect();
    step(objects, entries, parents)
}

fn validate(objects: &MergeObjects, conflict: &PlannedConflict) -> MergeResult<()> {
    RenameMerge::of([conflict])[0].validate(objects, GraphMergeLimits::default())
}

fn fixture(
    left: &[(&str, &[u8])],
    right: &[(&str, &[u8])],
) -> (MergeObjects, StepId, StepId, StepId) {
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a.txt", b"exact\0\xff")], &[]);
    let left = snapshot(&mut objects, left, std::slice::from_ref(&base));
    // Distinct parent chain allows equal final snapshots with distinct heads.
    let middle = snapshot(
        &mut objects,
        &[("a.txt", b"exact\0\xff")],
        std::slice::from_ref(&base),
    );
    let right = snapshot(&mut objects, right, &[middle]);
    (objects, base, left, right)
}

#[test]
fn exact_moves_unilateral_and_same_destination_remain_clean_without_changing_sources() {
    for right in [
        vec![("a.txt", b"exact\0\xff".as_slice())],
        vec![("b.txt", b"exact\0\xff".as_slice())],
    ] {
        let (objects, base, left, right) = fixture(&[("b.txt", b"exact\0\xff")], &right);
        let conflicts = rename_conflicts(
            &objects,
            &base,
            &[left.clone(), right.clone()],
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert!(conflicts.is_empty());
        let merged = plan(
            &objects,
            std::slice::from_ref(&left),
            std::slice::from_ref(&right),
        );
        let tree = &merged.trees[merged.step.root_tree_id()];
        assert_eq!(tree.entries().len(), 1);
        assert_eq!(tree.entries()[0].name().as_str(), "b.txt");
        assert_eq!(
            tree.entries()[0].target().file_id().unwrap(),
            &FileId::from_bytes(b"exact\0\xff")
        );
        assert_eq!(merged.step.parent_step_ids().len(), 2);
        assert!(
            objects.trees[objects.steps[&base].root_tree_id()]
                .entries()
                .iter()
                .any(|e| e.name().as_str() == "a.txt")
        );
    }
}

#[test]
fn concurrent_move_modify_delete_and_destination_divergence_are_one_complete_conflict() {
    for (right, expected_paths) in [
        (vec![("a.txt", b"changed".as_slice())], 2),
        (vec![], 2),
        (vec![("c.txt", b"exact\0\xff".as_slice())], 3),
        (
            vec![
                ("a.txt", b"exact\0\xff".as_slice()),
                ("b.txt", b"collision".as_slice()),
            ],
            2,
        ),
    ] {
        let (objects, base, left, right) = fixture(&[("b.txt", b"exact\0\xff")], &right);
        let conflicts = rename_conflicts(
            &objects,
            &base,
            &[left.clone(), right.clone()],
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert_eq!(conflicts.len(), 1);
        let conflict = &conflicts[0];
        let doc = conflict.document();
        assert_eq!(doc["kind"], "rename");
        assert_eq!(doc["placements"].as_array().unwrap().len(), expected_paths);
        for term in doc["bases"]
            .as_array()
            .unwrap()
            .iter()
            .chain(doc["sides"].as_array().unwrap())
        {
            assert_eq!(term["values"].as_array().unwrap().len(), expected_paths);
        }
        let reversed = rename_conflicts(
            &objects,
            &base,
            &[right.clone(), left.clone()],
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert_eq!(conflicts, reversed);
        let merged = plan(&objects, &[left], &[right]);
        assert_eq!(merged.conflicts.len(), 1);
        let parsed =
            PlannedConflict::from_canonical_bytes(&conflict.canonical_bytes().unwrap()).unwrap();
        validate(&objects, &parsed).unwrap();
        assert_eq!(merged.conflicts.values().next().unwrap(), &parsed);
        assert_eq!(
            merged.trees[merged.step.root_tree_id()].entries().len(),
            expected_paths
        );
        for entry in merged.trees[merged.step.root_tree_id()].entries() {
            assert_eq!(entry.target().conflict_id(), Some(&parsed.id()));
        }
        let mut installed = objects.clone();
        install(&mut installed, &merged);
        for term in doc["bases"]
            .as_array()
            .unwrap()
            .iter()
            .chain(doc["sides"].as_array().unwrap())
        {
            let origin = StepId::parse(term["provenance"]["stepId"].as_str().unwrap()).unwrap();
            let chosen = ObjectId::parse(term["termId"].as_str().unwrap()).unwrap();
            let resolved = resolve_terms(
                &installed,
                merged.step.id(),
                &BTreeMap::from([(parsed.id(), chosen)]),
                GraphMergeLimits::default(),
            )
            .unwrap();
            assert_eq!(
                resolved.step.root_tree_id(),
                objects.steps[&origin].root_tree_id()
            );
            assert!(resolved.conflicts.is_empty());
            assert_eq!(resolved.step.parent_step_ids(), [merged.step.id().clone()]);
        }
        assert!(
            resolve_replacements(
                &installed,
                merged.step.id(),
                &BTreeMap::from([(
                    parsed.id(),
                    ConflictReplacement {
                        bytes: b"manual".to_vec(),
                        executable: Some(false)
                    }
                )]),
                GraphMergeLimits::default()
            )
            .is_err()
        );
        let mut entries = merged.trees[merged.step.root_tree_id()].entries().to_vec();
        entries.pop();
        let incomplete = step(&mut installed, entries, &[merged.step.id().clone()]);
        let chosen = ObjectId::parse(doc["bases"][0]["termId"].as_str().unwrap()).unwrap();
        assert!(
            resolve_terms(
                &installed,
                &incomplete,
                &BTreeMap::from([(parsed.id(), chosen)]),
                GraphMergeLimits::default()
            )
            .is_err()
        );
    }
}

#[test]
fn equal_files_are_never_matched_by_path_order() {
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a", b"x"), ("copy", b"x")], &[]);
    let origin = std::slice::from_ref(&base);
    let mut conflicts = |left: &[(&str, &[u8])], right: &[(&str, &[u8])]| {
        let sides = [left, right].map(|files| snapshot(&mut objects, files, origin));
        rename_conflicts(&objects, &base, &sides, GraphMergeLimits::default()).unwrap()
    };
    let (left_a, left_both) = (
        [("b", &b"x"[..]), ("copy", b"x")],
        [("b", &b"x"[..]), ("c", b"x")],
    );
    let changed_a = [("a", &b"y"[..]), ("copy", b"x")];
    let found = conflicts(&left_both, &changed_a);
    let [source, destination] = ["source", "destination"];
    let expected = [
        ("a", source),
        ("b", destination),
        ("c", destination),
        ("copy", source),
    ];
    assert_eq!(found.iter().map(roles).collect::<Vec<_>>(), [expected]);
    // One that stays in place has not moved: it is not in the conflict.
    let found = conflicts(&left_a, &changed_a);
    let expected = [("a", source), ("b", destination)];
    assert_eq!(found.iter().map(roles).collect::<Vec<_>>(), [expected]);
    assert_eq!(conflicts(&left_a, &[("a", b"x"), ("copy", b"y")]), []);
}

#[test]
fn copies_modified_content_and_mode_changes_are_not_invented_as_exact_moves() {
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a", b"same")], &[]);
    let retained = snapshot(
        &mut objects,
        &[("a", b"same"), ("b", b"same")],
        std::slice::from_ref(&base),
    );
    let modified = snapshot(
        &mut objects,
        &[("b", b"similar")],
        std::slice::from_ref(&base),
    );
    let entry = file(&mut objects, "b", b"same");
    let changed_mode = TreeEntry::new(entry.name().clone(), entry.target().clone(), true);
    let changed_mode = step(
        &mut objects,
        vec![changed_mode],
        std::slice::from_ref(&base),
    );
    // It changes the file itself: with a move on the other side, a conflict.
    let right = snapshot(
        &mut objects,
        &[("a", b"other")],
        std::slice::from_ref(&base),
    );
    for left in [retained, modified, changed_mode] {
        let sides = [left, right.clone()];
        let conflicts =
            rename_conflicts(&objects, &base, &sides, GraphMergeLimits::default()).unwrap();
        assert!(conflicts.is_empty());
    }
}

#[test]
fn two_distinct_sources_competing_for_one_destination_form_one_component() {
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a", b"x"), ("c", b"y")], &[]);
    let left = snapshot(
        &mut objects,
        &[("b", b"x"), ("c", b"y")],
        std::slice::from_ref(&base),
    );
    let right = snapshot(
        &mut objects,
        &[("a", b"x"), ("b", b"y")],
        std::slice::from_ref(&base),
    );
    let conflicts =
        rename_conflicts(&objects, &base, &[left, right], GraphMergeLimits::default()).unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        roles(&conflicts[0]),
        [("a", "source"), ("b", "destination"), ("c", "source")]
    );
}

#[test]
fn a_folder_that_a_move_puts_in_place_of_a_file_is_in_the_conflict() {
    let mut objects = MergeObjects::default();
    let entry = file(&mut objects, "a", b"same");
    let dir = Tree::new(vec![entry]).unwrap();
    objects.trees.insert(dir.id().clone(), dir.clone());
    let parent_entry = |name| {
        TreeEntry::new(
            RepoPathComponent::parse(name).unwrap(),
            TreeEntryTarget::tree(dir.id().clone()),
            false,
        )
    };
    let replaced = file(&mut objects, "new", b"a file here");
    let base = step(
        &mut objects,
        vec![parent_entry("old"), replaced.clone()],
        &[],
    );
    let left = step(
        &mut objects,
        vec![parent_entry("new")],
        std::slice::from_ref(&base),
    );
    let changed = file(&mut objects, "a", b"modified");
    let changed_dir = Tree::new(vec![changed]).unwrap();
    let id = changed_dir.id().clone();
    objects.trees.insert(id.clone(), changed_dir);
    let right = step(
        &mut objects,
        vec![
            TreeEntry::new(
                RepoPathComponent::parse("old").unwrap(),
                TreeEntryTarget::tree(id),
                false,
            ),
            replaced,
        ],
        std::slice::from_ref(&base),
    );
    let conflicts = rename_conflicts(
        &objects,
        &base,
        &[left.clone(), right],
        GraphMergeLimits::default(),
    )
    .unwrap();
    let conflict = &conflicts[0];
    let paths: BTreeSet<_> = conflict.document()["placements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, BTreeSet::from(["old/a", "new", "new/a"]));
}

#[test]
fn proposed_rename_rejects_tampered_or_missing_context_and_bounded_output() {
    let (objects, base, left, right) =
        fixture(&[("b.txt", b"exact\0\xff")], &[("a.txt", b"changed")]);
    let conflicts = rename_conflicts(
        &objects,
        &base,
        &[left.clone(), right.clone()],
        GraphMergeLimits::default(),
    )
    .unwrap();
    let conflict = &conflicts[0];
    // Even a self-consistent, fully rehashed document is not proof that the
    // declared base really held those bytes at that placement.
    let mut forged = conflict.document().clone();
    let value = forged["bases"][0]["values"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|v| v["value"]["kind"] == "file")
        .unwrap();
    value["value"]["objectId"] = json!(FileId::from_bytes(b"changed"));
    assert!(validate(&objects, &rehashed(forged)).is_err());
    let mut tampered = conflict.document().clone();
    tampered["sides"][0]["values"].as_array_mut().unwrap().pop();
    assert!(PlannedConflict::from_canonical_bytes(&canonical_json(&tampered).unwrap()).is_err());
    assert!(matches!(
        rename_conflicts(
            &objects,
            &base,
            &[left.clone(), right.clone()],
            GraphMergeLimits {
                max_output_bytes: 10,
                ..GraphMergeLimits::default()
            }
        ),
        Err(GraphMergeError::Limit(_))
    ));
}

#[test]
fn case_and_unicode_paths_keep_exact_canonical_identity_on_every_os() {
    let mut ids = vec![];
    for destination in ["A.txt", "é.txt", "É.txt"] {
        let (objects, base, left, right) =
            fixture(&[(destination, b"exact\0\xff")], &[("a.txt", b"modified")]);
        let conflicts =
            rename_conflicts(&objects, &base, &[left, right], GraphMergeLimits::default()).unwrap();
        let conflict = &conflicts[0];
        assert!(
            conflict.document()["placements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["path"] == destination)
        );
        ids.push(conflict.id().to_string());
    }
    assert_eq!(
        ids,
        [
            "blake3:ccee92225f29ea7bf077e4d17d3ee46acc6f3a1cafb86147721486ba8db8d4fd",
            "blake3:6127616f1f8fdc47a031e90f2c91850e217a9805912413fb66dc3cb94a28a309",
            "blake3:1a4f5eee92e3412269e3bd60bdf2c6819e12b643567dc417012de0b36c3148c0",
        ]
    );
}

#[test]
fn symlink_moves_keep_exact_target_objects_and_do_not_become_files() {
    let mut objects = MergeObjects::default();
    let original = Symlink::new("../exact-target").unwrap();
    let modified = Symlink::new("../changed-target").unwrap();
    objects
        .symlinks
        .insert(original.id().clone(), original.clone());
    objects
        .symlinks
        .insert(modified.id().clone(), modified.clone());
    let link = |name, id: SymlinkId| {
        TreeEntry::new(
            RepoPathComponent::parse(name).unwrap(),
            TreeEntryTarget::symlink(id),
            false,
        )
    };
    let base = step(&mut objects, vec![link("old", original.id().clone())], &[]);
    let left = step(
        &mut objects,
        vec![link("new", original.id().clone())],
        std::slice::from_ref(&base),
    );
    let right = step(
        &mut objects,
        vec![link("old", modified.id().clone())],
        std::slice::from_ref(&base),
    );
    let conflicts =
        rename_conflicts(&objects, &base, &[left, right], GraphMergeLimits::default()).unwrap();
    assert_eq!(
        roles(&conflicts[0]),
        [("new", "destination"), ("old", "source")]
    );
    let doc = conflicts[0].document();
    for term in doc["bases"]
        .as_array()
        .unwrap()
        .iter()
        .chain(doc["sides"].as_array().unwrap())
    {
        for placed in term["values"].as_array().unwrap() {
            let value = &placed["value"];
            assert!(
                value["kind"] == "absent"
                    || (value["kind"] == "symlink" && value["executable"].is_null())
            );
        }
    }
}

/// The conflict of this content, whatever its hashes were.
fn rehashed(mut document: Value) -> PlannedConflict {
    let mut origins = BTreeSet::new();
    for role in ["bases", "sides"] {
        let terms = document[role].as_array_mut().unwrap();
        for term in terms.iter_mut() {
            origins.insert(term["provenance"]["stepId"].to_string());
            term.as_object_mut().unwrap().remove("termId");
            term["termId"] = json!(digest("layrs-conflict-term-v1", term).unwrap());
        }
        terms.sort_by_key(|term| term["termId"].to_string());
    }
    let origins = origins.iter().map(|id| serde_json::from_str(id).unwrap());
    document["originStepIds"] = Value::Array(origins.collect());
    document.as_object_mut().unwrap().remove("conflictId");
    document["conflictId"] = json!(digest("layrs-conflict-v1", &document).unwrap());
    PlannedConflict::from_canonical_bytes(&canonical_json(&document).unwrap()).unwrap()
}

/// Layrs once took into it every file equal to the one moved, one in place too.
#[test]
fn a_conflict_that_no_merge_would_make_today_stays_in_the_history() {
    let limits = GraphMergeLimits::default();
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a", b"x"), ("copy", b"x")], &[]);
    let origin = std::slice::from_ref(&base);
    let moved = snapshot(&mut objects, &[("b", b"x"), ("copy", b"x")], origin);
    let edited = snapshot(&mut objects, &[("a", b"y"), ("copy", b"x")], origin);
    // That of a side which moved both files, with what `moved` holds instead.
    let both = snapshot(&mut objects, &[("b", b"x")], origin);
    let sides = [both.clone(), edited.clone()];
    let wide = rename_conflicts(&objects, &base, &sides, limits).unwrap();
    let document = wide[0].document().to_string();
    let document = document.replace(both.as_str(), moved.as_str());
    let mut document: Value = serde_json::from_str(&document).unwrap();
    let mut placements = document["placements"].as_array().unwrap().iter();
    let copy = placements.position(|placed| placed["path"] == "copy");
    let is_of = |step: &StepId, term: &Value| term["provenance"]["stepId"] == step.as_str();
    let mut terms = document["sides"].as_array_mut().unwrap().iter_mut();
    let term = terms.find(|term| is_of(&moved, term)).unwrap();
    term["values"][copy.unwrap()]["value"] =
        json!({"kind": "file", "objectId": FileId::from_bytes(b"x"), "executable": false});
    let conflict = rehashed(document);
    validate(&objects, &conflict).unwrap();
    let sides = [moved, edited.clone()];
    let today = rename_conflicts(&objects, &base, &sides, limits).unwrap();
    assert_ne!(today[0], conflict);

    let place = |name| {
        let name = RepoPathComponent::parse(name).unwrap();
        TreeEntry::new(name, TreeEntryTarget::conflict(conflict.id()), false)
    };
    objects.conflicts.insert(conflict.id(), conflict.clone());
    let merged = step(&mut objects, ["a", "b", "copy"].map(place).into(), &sides);
    let mut terms = conflict.document()["sides"].as_array().unwrap().iter();
    let term = terms.find(|term| is_of(&edited, term)).unwrap();
    let term = ObjectId::parse(term["termId"].as_str().unwrap()).unwrap();
    let choice = BTreeMap::from([(conflict.id(), term)]);
    let resolved = resolve_terms(&objects, &merged, &choice, limits).unwrap();
    let root = |step: &StepId| objects.steps[step].root_tree_id().clone();
    assert_eq!(resolved.step.root_tree_id(), &root(&edited));
    // Two Layers that resolved it alike, one of which went on.
    let merged = [merged];
    let files = [("a", &b"y"[..]), ("copy", b"x"), ("more", b"z")];
    let [one, other] = [&files[..2], &files].map(|files| snapshot(&mut objects, files, &merged));
    let clean = plan(&objects, &[one], std::slice::from_ref(&other));
    let expected = objects.steps[&other].root_tree_id();
    assert_eq!(clean.step.root_tree_id(), expected);
}

/// The paths of a conflict, each with its role.
fn roles(conflict: &PlannedConflict) -> Vec<(&str, &str)> {
    let placements = conflict.document()["placements"].as_array().unwrap();
    let mut roles: Vec<_> = placements
        .iter()
        .map(|placed| [&placed["path"], &placed["role"]].map(|text| text.as_str().unwrap()))
        .map(|[path, role]| (path, role))
        .collect();
    roles.sort_unstable();
    roles
}

/// `base`, with `changed` on one side and only `edited` on the other.
fn one_sided(
    objects: &mut MergeObjects,
    [base, changed]: [Vec<TreeEntry>; 2],
    limits: GraphMergeLimits,
) -> MergeResult<GraphMergePlan> {
    let [before, after] = [b"before".as_slice(), b"after"].map(|b| file(objects, "edited", b));
    let with = |entries: &[TreeEntry], edited| [entries, &[edited]].concat();
    let origin = step(objects, with(&base, before.clone()), &[]);
    let origin = std::slice::from_ref(&origin);
    let left = step(objects, with(&changed, before), origin);
    let right = step(objects, with(&base, after), origin);
    merge(objects, &[left], &[right], policy(), limits)
}

#[test]
fn one_of_many_equal_files_moves_beside_the_changes_of_the_other_side() {
    let mut objects = MergeObjects::default();
    let mut entries: Vec<_> = (0..4100)
        .map(|at| file(&mut objects, &format!("empty-{at:04}"), b""))
        .collect();
    let base = entries.clone();
    entries[0] = file(&mut objects, "moved", b"");
    let merged = one_sided(&mut objects, [base, entries], GraphMergeLimits::default()).unwrap();
    assert!(merged.conflicts.is_empty());
}

#[test]
fn a_moved_folder_counts_in_the_output_only_for_the_trees_it_makes() {
    let mut objects = MergeObjects::default();
    let files = (0..64).map(|at| file(&mut objects, &format!("f{at}"), &[at]));
    let folder = Tree::new(files.collect()).unwrap();
    let target = TreeEntryTarget::tree(folder.id().clone());
    objects.trees.insert(folder.id().clone(), folder);
    let [base, moved] = ["old", "new"].map(|name| {
        let name = RepoPathComponent::parse(name).unwrap();
        vec![TreeEntry::new(name, target.clone(), false)]
    });
    let limits = GraphMergeLimits {
        max_output_bytes: 4096,
        ..GraphMergeLimits::default()
    };
    let merged = one_sided(&mut objects, [base, moved], limits).unwrap();
    assert!(merged.conflicts.is_empty());
}

#[test]
fn a_folder_repeated_at_every_level_is_read_once() {
    let mut objects = MergeObjects::default();
    let mut folder = vec![file(&mut objects, "added", b"added")];
    for _ in 0..40 {
        let tree = Tree::new(folder).unwrap();
        let target = TreeEntryTarget::tree(tree.id().clone());
        objects.trees.insert(tree.id().clone(), tree);
        folder = Vec::from(["one", "two"].map(|name| {
            let name = RepoPathComponent::parse(name).unwrap();
            TreeEntry::new(name, target.clone(), false)
        }));
    }
    let base = step(&mut objects, vec![], &[]);
    let added = step(&mut objects, folder, std::slice::from_ref(&base));
    let sides = [base.clone(), added];
    let found = rename_conflicts(&objects, &base, &sides, Default::default());
    assert_eq!(found, Ok(vec![]));
}

/// With more than two sides too, a file that two of them moved apart is in neither
/// place alone, whatever the others do.
#[test]
fn a_file_that_two_of_three_sides_moved_apart_is_in_a_conflict() {
    let mut objects = MergeObjects::default();
    let base = snapshot(&mut objects, &[("a", b"text"), ("b", b"0")], &[]);
    let mut side =
        |files: &[(&str, &[u8])]| snapshot(&mut objects, files, std::slice::from_ref(&base));
    let sides = [
        side(&[("b", b"0"), ("one", b"text")]),
        side(&[("b", b"0"), ("other", b"text")]),
        side(&[("a", b"text"), ("b", b"1")]),
        side(&[("a", b"changed"), ("b", b"0")]),
    ];
    let merge = |sides: &[StepId]| plan(&objects, &sides[..1], &sides[1..]);
    let conflicts = |sides: &[StepId]| {
        let merged = merge(sides);
        let entries = merged.trees[merged.step.root_tree_id()].entries();
        let conflicts = entries.iter().filter(|entry| is_conflict(entry));
        let names = conflicts.map(|entry| entry.name().to_string());
        names.collect::<Vec<_>>()
    };
    assert_eq!(conflicts(&sides[..3]), ["a", "one", "other"]);
    assert_eq!(conflicts(&sides), ["a", "one", "other"]);
    // A move that no other side touched is one.
    let moved = [&sides[0], &sides[2]].map(Clone::clone);
    assert!(conflicts(&moved).is_empty());

    // It is one Conflict, and one version of it leaves the file in one place.
    let merged = merge(&sides);
    let mut objects = objects.clone();
    install(&mut objects, &merged);
    let [conflict] = merged.open_conflicts()[..] else {
        panic!("one conflict");
    };
    validate(&objects, conflict).unwrap();
    let mut kept = BTreeSet::new();
    for side in conflict.0["sides"].as_array().unwrap() {
        let term = ObjectId::parse(side["termId"].as_str().unwrap()).unwrap();
        let choices = BTreeMap::from([(conflict.id(), term)]);
        let choices = ConflictChoices::Terms(&choices);
        let limits = GraphMergeLimits::default();
        let resolved = resolve_conflicts(&objects, None, merged.step().id(), choices, limits);
        let resolved = resolved.unwrap();
        let root = resolved.step.root_tree_id();
        let root = resolved
            .trees
            .iter()
            .find(|tree| tree.id() == root)
            .unwrap();
        let names = root.entries().iter().map(|entry| entry.name().as_str());
        kept.insert(names.collect::<Vec<_>>().join(" "));
    }
    assert!(
        kept.iter()
            .map(String::as_str)
            .eq(["a b", "b one", "b other"])
    );
}
