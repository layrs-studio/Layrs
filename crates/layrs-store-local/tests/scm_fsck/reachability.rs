use super::*;

fn assert_no_invalid_root(report: &FsckReport) {
    let invalid: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.code == FsckFindingCode::GcRootInvalid)
        .collect();
    assert!(invalid.is_empty(), "{invalid:#?}");
}

#[test]
fn an_observation_retains_its_step() {
    let root = TestRoot::new("gc-observation");
    initialize(&root);
    let tree = Tree::new(Vec::new()).unwrap();
    let observed = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let loose_end = Step::new(vec![observed.id().clone()], tree.id().clone()).unwrap();
    plant(
        &root,
        vec![
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(observed.clone()),
            CanonicalObject::Step(loose_end.clone()),
        ],
        vec![EntityRecord::StepObservation(observation(
            "observation:gc-only",
            &observed,
            None,
        ))],
    );
    let report = audit(&root);
    assert_no_invalid_root(&report);
    assert_eq!(
        report.gc_reachability.unreachable_objects,
        [loose_end.id().to_string()]
    );
}

#[test]
fn gc_tree_file_closure_retains_every_manifest_and_all_chunks() {
    let root = TestRoot::new("gc-file-closure");
    initialize(&root);
    let whole = Chunk::new(b"abcdef".to_vec()).unwrap();
    let left = Chunk::new(b"abc".to_vec()).unwrap();
    let right = Chunk::new(b"def".to_vec()).unwrap();
    let one = FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&whole))
        .unwrap();
    let two = FileManifest::from_chunks(
        ChunkingDescriptor::deterministic_fixed(3).unwrap(),
        &[left.clone(), right.clone()],
    )
    .unwrap();
    assert_eq!(one.file_id(), two.file_id());
    let tree = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("file.txt").unwrap(),
        TreeEntryTarget::file(one.file_id().clone()),
        false,
    )])
    .unwrap();
    let step = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let objects = vec![
        CanonicalObject::ChunkRaw(whole),
        CanonicalObject::ChunkRaw(left),
        CanonicalObject::ChunkRaw(right),
        CanonicalObject::FileManifest(one),
        CanonicalObject::FileManifest(two),
        CanonicalObject::Tree(tree.clone()),
        CanonicalObject::Step(step.clone()),
    ];
    plant(
        &root,
        objects.clone(),
        vec![EntityRecord::StepObservation(observation(
            "observation:tree",
            &step,
            None,
        ))],
    );
    let report = audit(&root);
    assert!(report.gc_reachability.unreachable_objects.is_empty());
    assert_eq!(
        report.gc_reachability.reachable_objects,
        objects.len() as u64
    );
}

#[test]
fn an_operation_retains_its_view_and_every_rewritten_step() {
    let root = TestRoot::new("gc-operation-rewrite");
    initialize(&root);
    let space = space("space:rewrite");
    let tree = Tree::new(Vec::new()).unwrap();
    let old_step = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let new_step = Step::new(vec![old_step.id().clone()], tree.id().clone()).unwrap();
    let unrelated = Step::new(vec![new_step.id().clone()], tree.id().clone()).unwrap();
    let view = view(&space, Vec::new(), Vec::new());
    let rewrite = RewriteTarget::new(old_step.id().clone(), vec![new_step.id().clone()]).unwrap();
    plant(
        &root,
        vec![
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(old_step),
            CanonicalObject::Step(new_step),
            CanonicalObject::Step(unrelated.clone()),
            CanonicalObject::RepositoryView(view.clone()),
        ],
        vec![
            EntityRecord::Space(space),
            EntityRecord::Operation(rewriting_operation(
                "operation:rewrite",
                &view,
                OperationKind::RewriteSteps,
                &[],
                vec![rewrite],
            )),
        ],
    );
    let report = audit(&root);
    assert_no_invalid_root(&report);
    assert_eq!(report.gc_reachability.roots, 3);
    assert_eq!(
        report.gc_reachability.unreachable_objects,
        [unrelated.id().to_string()]
    );
}

#[test]
fn a_worktree_retains_its_view_base_step_and_materialized_tree() {
    let root = TestRoot::new("gc-worktree-state");
    initialize(&root);
    let space = space("space:worktree-gc");
    let tree = Tree::new(Vec::new()).unwrap();
    let base_step = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let worktree_id = WorktreeId::parse("worktree:gc-state").unwrap();
    let state = WorktreeViewState::new(
        worktree_id.clone(),
        None,
        Some(base_step.id().clone()),
        Some(tree.id().clone()),
        WorktreeStatus::Ready,
    );
    let view = view(&space, Vec::new(), vec![state]);
    let operation = operation(
        "operation:worktree-gc",
        &view,
        OperationKind::Initialize,
        &[],
    );
    let worktree = Worktree::new(
        worktree_id.clone(),
        StoreId::parse("store:fsck").unwrap(),
        space.id().clone(),
        operation.id().clone(),
        "C:/checkout",
        "filesystem:gc",
        epoch(),
        Metadata::empty(),
    )
    .unwrap();
    plant(
        &root,
        vec![
            CanonicalObject::Tree(tree.clone()),
            CanonicalObject::Step(base_step.clone()),
            CanonicalObject::RepositoryView(view.clone()),
        ],
        vec![
            EntityRecord::Space(space),
            EntityRecord::Operation(operation),
            EntityRecord::Worktree(worktree),
        ],
    );
    let report = audit(&root);
    assert_no_invalid_root(&report);
    assert_eq!(report.gc_reachability.reachable_objects, 3);
    assert!(report.gc_reachability.unreachable_objects.is_empty());
}

#[test]
fn a_retained_view_names_a_worktree_base_and_tree_the_store_holds() {
    let root = TestRoot::new("gc-worktree-missing");
    initialize(&root);
    let space = space("space:worktree-missing");
    let tree = Tree::new(Vec::new()).unwrap();
    let base_step = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let state = WorktreeViewState::new(
        WorktreeId::parse("worktree:past").unwrap(),
        None,
        Some(base_step.id().clone()),
        Some(tree.id().clone()),
        WorktreeStatus::Ready,
    );
    let view = view(&space, Vec::new(), vec![state]);
    let operation = operation("operation:past", &view, OperationKind::Initialize, &[]);
    plant(
        &root,
        vec![CanonicalObject::RepositoryView(view.clone())],
        vec![
            EntityRecord::Space(space),
            EntityRecord::Operation(operation),
        ],
    );
    let report = audit(&root);
    for dependency in [base_step.id().as_str(), tree.id().as_str()] {
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == FsckFindingCode::AdmissionClosureBroken
                    && finding.object_id.as_deref() == Some(view.id().as_str())
                    && finding.message.contains(dependency)
            }),
            "{dependency}: {:#?}",
            report.findings
        );
    }
}

#[test]
fn observation_operation_must_reach_the_observed_step() {
    let root = TestRoot::new("observation-reachability");
    initialize(&root);
    let space = space("space:observation");
    let layer = layer("layer:observation", &space);
    let tree = Tree::new(Vec::new()).unwrap();
    let parent = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let head = Step::new(vec![parent.id().clone()], tree.id().clone()).unwrap();
    let later = Step::new(vec![head.id().clone()], tree.id().clone()).unwrap();
    let heads = LayerHeadSet::new(layer.id().clone(), vec![head.id().clone()]).unwrap();
    let view = view(&space, vec![heads], Vec::new());
    let operation = operation(
        "operation:observation",
        &view,
        OperationKind::Initialize,
        &[],
    );
    plant(
        &root,
        vec![
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(parent.clone()),
            CanonicalObject::Step(head),
            CanonicalObject::Step(later.clone()),
            CanonicalObject::RepositoryView(view),
        ],
        vec![
            EntityRecord::Space(space),
            EntityRecord::Layer(layer),
            EntityRecord::StepObservation(observation(
                "observation:reached",
                &parent,
                Some(&operation),
            )),
            EntityRecord::StepObservation(observation(
                "observation:unreachable",
                &later,
                Some(&operation),
            )),
            EntityRecord::Operation(operation),
        ],
    );
    let unreached: Vec<_> = audit(&root)
        .findings
        .into_iter()
        .filter(|finding| {
            finding.code == FsckFindingCode::OperationHistoryInvalid
                && finding.message.contains("does not reach observed Step")
        })
        .filter_map(|finding| finding.entity_id)
        .collect();
    assert_eq!(unreached, ["observation:unreachable"]);
}

/// Only the Conflict names the Steps it comes from, and only its second
/// placement one of the Files.
#[test]
fn a_conflict_retains_all_that_it_names_and_needs_what_it_places() {
    let merged = Conflicted::new();
    let step = Step::new(Vec::new(), merged.tree.id().clone()).unwrap();
    let plant_without = |label: &str, left_out: &dyn Fn(&CanonicalObject) -> bool| {
        let root = TestRoot::new(label);
        initialize(&root);
        let mut objects = merged.origins.clone();
        objects.retain(|object| !left_out(object));
        objects.extend([
            merged.object(),
            CanonicalObject::Tree(merged.tree.clone()),
            CanonicalObject::Step(step.clone()),
        ]);
        plant(
            &root,
            objects,
            vec![EntityRecord::StepObservation(observation(
                "observation:conflict",
                &step,
                None,
            ))],
        );
        audit(&root)
    };
    let report = plant_without("conflict-complete", &|_| false);
    assert!(report.is_clean(), "{:#?}", report.findings);
    assert!(report.gc_reachability.unreachable_objects.is_empty());

    // A clone brings the Steps that its heads reach only.
    let step_left_out = |object: &CanonicalObject| matches!(object, CanonicalObject::Step(_));
    let report = plant_without("conflict-origins", &step_left_out);
    assert!(report.is_clean(), "{:#?}", report.findings);

    let names = merged.conflict.references().unwrap();
    for file in &names.files {
        let report = plant_without("conflict-file", &|object| match object {
            CanonicalObject::FileManifest(manifest) => manifest.file_id() == file,
            CanonicalObject::Step(_) | CanonicalObject::Tree(_) => true,
            _ => false,
        });
        let missing = report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::AdmissionClosureBroken
                && finding.object_id.as_deref() == Some(merged.conflict.id().as_str())
                && finding.message.contains(file.as_str())
        });
        assert!(missing, "{file}: {:#?}", report.findings);
    }
}
