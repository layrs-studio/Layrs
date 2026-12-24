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
    let objects = vec![
        CanonicalObject::ChunkRaw(whole),
        CanonicalObject::ChunkRaw(left),
        CanonicalObject::ChunkRaw(right),
        CanonicalObject::FileManifest(one),
        CanonicalObject::FileManifest(two),
        CanonicalObject::Tree(tree.clone()),
    ];
    plant(&root, objects.clone(), Vec::new());
    mutate(&root, |connection| {
        connection
            .execute(
                "INSERT INTO object_pins VALUES('pin:tree',?1,'test',NULL,0)",
                [tree.id().as_str()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO gc_roots VALUES('pin','pin:tree',?1,0)",
                [tree.id().as_str()],
            )
            .unwrap();
    });
    let report = audit(&root);
    assert!(report.gc_reachability.unreachable_objects.is_empty());
    assert_eq!(
        report.gc_reachability.reachable_objects,
        objects.len() as u64
    );
}

#[test]
fn a_root_row_no_metadata_explains_is_invalid_and_retains_nothing() {
    let root = TestRoot::new("gc-substitute-root");
    initialize(&root);
    let kept = Chunk::new(b"pinned".to_vec()).unwrap();
    let substitute = Chunk::new(b"not the pinned object".to_vec()).unwrap();
    plant(
        &root,
        vec![
            CanonicalObject::ChunkRaw(kept.clone()),
            CanonicalObject::ChunkRaw(substitute.clone()),
        ],
        Vec::new(),
    );
    let set_root = |object: &Chunk| {
        mutate(&root, |connection| {
            connection.execute("DELETE FROM gc_roots", []).unwrap();
            connection
                .execute(
                    "INSERT INTO gc_roots VALUES('pin','pin:kept',?1,0)",
                    [object.id().as_str()],
                )
                .unwrap();
        });
    };
    mutate(&root, |connection| {
        connection
            .execute(
                "INSERT INTO object_pins VALUES('pin:kept',?1,'test',NULL,0)",
                [kept.id().as_str()],
            )
            .unwrap();
    });
    set_root(&substitute);
    let report = audit(&root);
    for object in [&kept, &substitute] {
        assert!(report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::GcRootInvalid
                && finding.object_id.as_deref() == Some(object.id().as_str())
        }));
    }
    assert_eq!(report.gc_reachability.roots, 0);
    assert_eq!(report.gc_reachability.reachable_objects, 0);

    set_root(&kept);
    let report = audit(&root);
    assert_no_invalid_root(&report);
    assert_eq!(report.gc_reachability.roots, 1);
    assert_eq!(
        report.gc_reachability.unreachable_objects,
        [substitute.id().to_string()]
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
fn worktree_roots_active_view_base_step_and_materialized_tree_outside_heads() {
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
    let missing_roots = || {
        audit(&root)
            .findings
            .into_iter()
            .filter(|finding| finding.code == FsckFindingCode::GcRootInvalid)
            .count()
    };
    assert_eq!(missing_roots(), 3);
    mutate(&root, |connection| {
        for object in [
            view.id().as_str(),
            base_step.id().as_str(),
            tree.id().as_str(),
        ] {
            connection
                .execute(
                    "INSERT INTO gc_roots VALUES('worktree',?1,?2,0)",
                    params![worktree_id.as_str(), object],
                )
                .unwrap();
        }
    });
    let report = audit(&root);
    assert_no_invalid_root(&report);
    assert_eq!(report.gc_reachability.roots, 3);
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
