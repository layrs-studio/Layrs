use super::*;

#[test]
fn missing_object_closure_is_rejected_before_metadata() {
    let root = unique_root("missing-closure");
    drop(init(&root, StoreId::parse("store:missing-closure").unwrap()).unwrap());
    let missing = TreeId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
    let step = Step::new(vec![], missing).unwrap();
    let space = Space::new(
        SpaceId::parse("space:missing-closure").unwrap(),
        "Missing",
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let batch = WriteBatch::new(
        TransactionId::new("transaction:missing-closure").unwrap(),
        vec![CanonicalObject::Step(step.clone())],
        vec![EntityRecord::Space(space.clone())],
        vec![SpaceObjectAdmission::new(
            space.id().clone(),
            StoreObjectId::Step(step.id().clone()),
        )],
        vec![],
    )
    .unwrap();
    let mut repository = NativeScmRepository::new(&root);
    assert!(repository.apply_batch(&batch).is_err());
    assert_no_metadata(&root, "missing closure");
    cleanup(&root);
}

/// Files a failed batch published are complete and registered nowhere; its
/// retry takes them.
#[test]
fn a_fault_after_the_second_object_leaves_complete_files_and_no_metadata() {
    let root = unique_root("multi-cas-fault");
    let chunks = [loose_chunk(1), loose_chunk(2)];
    let batch = initialize_with_chunks(&root, "multicasfault", &chunks);
    let mut repository = NativeScmRepository::with_fault_injector(
        &root,
        Arc::new(FailAt::passages(RepositoryFaultPoint::AfterEachCas, 2..=2)),
    );
    assert!(repository.apply_batch(&batch).is_err());
    assert_no_metadata(&root, "fault after the second object");
    for chunk in &chunks {
        let id = StoreObjectId::ChunkRaw(chunk.id().clone());
        assert_eq!(fs::read(object_path(&root, &id)).unwrap(), chunk.bytes());
        assert_eq!(repository.get_chunk(chunk.id()).unwrap(), None);
    }
    NativeScmRepository::new(&root).apply_batch(&batch).unwrap();
    assert_clean(&root);
    cleanup(&root);
}

/// A fault anywhere in the publication of a pack file or of a loose file is the
/// error reported, whatever objects came before; it leaves no metadata, and the
/// same batch then applies.
#[test]
fn apply_batch_cas_fault_boundaries_never_publish_metadata() {
    for (index, point) in [
        CasFaultPoint::BeforeStagingSync,
        CasFaultPoint::AfterStagingValidation,
        CasFaultPoint::AfterPublication,
        CasFaultPoint::AfterObjectDirectorySync,
        CasFaultPoint::BeforePackPublication,
        CasFaultPoint::AfterPackPublication,
    ]
    .into_iter()
    .enumerate()
    {
        let root = unique_root(&format!("cas-boundary-{index}"));
        // Small chunks whose ids sort on both sides of the loose one's.
        let mut chunks = vec![loose_chunk(3)];
        chunks.extend((0..8).map(|byte| Chunk::new(vec![byte; 64]).unwrap()));
        let batch = initialize_with_chunks(&root, &format!("casboundary{index}"), &chunks);
        set_inline_pack_limit(&root, Some(0));
        let mut repository =
            NativeScmRepository::with_cas_fault_injector(&root, Arc::new(FailAt::always(point)));
        let error = repository.apply_batch(&batch).unwrap_err().to_string();
        assert!(error.contains(&format!("injected at {point:?}")), "{error}");
        assert_no_metadata(&root, &format!("{point:?}"));
        let mut retry = NativeScmRepository::new(&root);
        assert!(matches!(
            retry.apply_batch(&batch).unwrap(),
            ApplyBatchOutcome::Applied { .. }
        ));
        let packs = fs::read_dir(root.join("objects/packs")).unwrap().count();
        assert_eq!(packs, 1, "{point:?}: an unregistered pack is collected");
        let staged = fs::read_dir(root.join("staging")).unwrap().count();
        assert_eq!(staged, 0, "{point:?}: a failed write leaves nothing staged");
        assert_clean(&root);
        cleanup(&root);
    }
}

#[test]
fn an_object_applied_again_is_stored_once_and_a_damaged_copy_is_written_again() {
    let root = unique_root("object-reapply");
    let initial = initialize(&root, "objectreapply");
    let space = initial.admissions()[0].space_id().clone();
    let object = initial.canonical_objects()[0].clone();
    let object_id = object.object_id();
    let mut repository = NativeScmRepository::new(&root);
    repository.apply_batch(&initial).unwrap();
    let mut reapply = |transaction: &str| {
        let batch = WriteBatch::new(
            TransactionId::new(transaction).unwrap(),
            vec![object.clone()],
            vec![],
            vec![SpaceObjectAdmission::new(space.clone(), object_id.clone())],
            vec![],
        )
        .unwrap();
        repository.apply_batch(&batch).unwrap();
        let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
        connection
            .query_row::<i64, _, _>("SELECT count(*) FROM cas_packs", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(reapply("transaction:object-reapply"), 1);
    let store = open(&root).unwrap();
    let copy = NativeCas::open(&store)
        .unwrap()
        .locate(&object_id)
        .unwrap()
        .unwrap();
    drop(store);
    copy.flip_stored_byte().unwrap();
    assert_eq!(reapply("transaction:object-rewrite"), 2);
    let store = open(&root).unwrap();
    assert_eq!(
        NativeCas::open(&store).unwrap().read(&object_id).unwrap(),
        object
    );
    drop(store);
    cleanup(&root);
}

#[test]
fn forward_step_reference_child_sorts_before_parent_and_roundtrips() {
    let root = unique_root("forward-step");
    drop(init(&root, StoreId::parse("store:forward-step").unwrap()).unwrap());
    let space = Space::new(
        SpaceId::parse("space:forward-step").unwrap(),
        "Forward",
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let child_tree = Tree::new(vec![]).unwrap();
    let (parent_tree, parent, child) = (0..10000)
        .find_map(|n| {
            let parent_tree = Tree::new(vec![TreeEntry::new(
                RepoPathComponent::parse(format!("n{n}")).unwrap(),
                TreeEntryTarget::tree(child_tree.id().clone()),
                false,
            )])
            .unwrap();
            let parent = Step::new(vec![], parent_tree.id().clone()).unwrap();
            let child = Step::new(vec![parent.id().clone()], child_tree.id().clone()).unwrap();
            (child.id() < parent.id()).then_some((parent_tree, parent, child))
        })
        .expect("find lexical forward-reference order");
    let objects = vec![
        CanonicalObject::Tree(child_tree.clone()),
        CanonicalObject::Tree(parent_tree.clone()),
        CanonicalObject::Step(parent.clone()),
        CanonicalObject::Step(child.clone()),
    ];
    let admissions = objects
        .iter()
        .map(|o| SpaceObjectAdmission::new(space.id().clone(), o.object_id()))
        .collect();
    let batch = WriteBatch::new(
        TransactionId::new("transaction:forward-step").unwrap(),
        objects,
        vec![EntityRecord::Space(space.clone())],
        admissions,
        vec![],
    )
    .unwrap();
    let step_ids = batch
        .canonical_objects()
        .iter()
        .filter_map(|o| {
            if let CanonicalObject::Step(v) = o {
                Some(v.id())
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(step_ids, vec![child.id(), parent.id()]);
    let mut repository = NativeScmRepository::new(&root);
    repository.apply_batch(&batch).unwrap();
    assert_eq!(
        repository.get_step(parent.id()).unwrap(),
        Some(parent.clone())
    );
    assert!(
        repository
            .is_step_ancestor(parent.id(), child.id())
            .unwrap()
    );
    drop(repository);
    assert_clean(&root);
    cleanup(&root);
}
