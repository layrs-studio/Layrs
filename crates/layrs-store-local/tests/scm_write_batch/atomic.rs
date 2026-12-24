use super::*;

#[test]
fn guarded_accept_checks_before_cas_and_before_commit_with_rollback_and_replay() {
    let root = unique_root("guarded");
    let batch = initialize(&root, "guarded");
    let operation = OperationId::parse("operation:guarded").unwrap();
    let mut repository = NativeScmRepository::new(&root);
    let failure = || layrs_store::scm::StoreError::Backend {
        message: "filesystem guard refused".into(),
    };
    assert!(
        repository
            .apply_batch_guarded(&batch, || Err(failure()))
            .is_err()
    );
    assert_no_metadata(&root, "refused before the installation");
    let mut checks = 0;
    assert!(
        repository
            .apply_batch_guarded(&batch, || {
                checks += 1;
                if checks == 2 { Err(failure()) } else { Ok(()) }
            })
            .is_err()
    );
    assert_eq!(checks, 2);
    assert!(repository.get_operation(&operation).unwrap().is_none());
    assert_no_metadata(&root, "refused before the commit");
    assert!(matches!(
        repository.apply_batch_guarded(&batch, || Ok(())).unwrap(),
        ApplyBatchOutcome::Applied { .. }
    ));
    let mut replay_checks = 0;
    assert!(matches!(
        repository
            .apply_batch_guarded(&batch, || {
                replay_checks += 1;
                Ok(())
            })
            .unwrap(),
        ApplyBatchOutcome::AlreadyApplied { .. }
    ));
    assert_eq!(replay_checks, 2);
    assert!(repository.get_operation(&operation).unwrap().is_some());
    assert_clean(&root);
    cleanup(&root);
}

#[test]
fn existing_receipt_preserves_cas_before_replay_collision_and_corruption_checks() {
    struct CountAfterCas(AtomicU64);
    impl RepositoryFaultInjector for CountAfterCas {
        fn check(&self, point: RepositoryFaultPoint) -> Result<(), String> {
            if point == RepositoryFaultPoint::AfterAllCas {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }
    let root = unique_root("receipt-before-preflight");
    let original = initialize(&root, "receipt-before-preflight");
    NativeScmRepository::new(&root)
        .apply_batch(&original)
        .unwrap();
    let checks = Arc::new(CountAfterCas(AtomicU64::new(0)));
    let mut repository = NativeScmRepository::with_fault_injector(&root, checks.clone());
    // These original CAS expectations are now stale. An existing receipt must
    // bypass the advisory precheck and still reach the original replay checks.
    assert!(matches!(
        repository.apply_batch(&original).unwrap(),
        ApplyBatchOutcome::AlreadyApplied { .. }
    ));
    assert_eq!(checks.0.load(Ordering::SeqCst), 1);
    let tree = Tree::new(vec![]).unwrap();
    let mut objects = original.canonical_objects().to_vec();
    objects.push(CanonicalObject::Tree(tree.clone()));
    let collision = WriteBatch::new(
        original.transaction_id().clone(),
        objects,
        original.entity_records().to_vec(),
        original.admissions().to_vec(),
        original.mutations().to_vec(),
    )
    .unwrap();
    assert_eq!(
        repository.apply_batch(&collision).unwrap_err().code(),
        "transaction_replay_mismatch"
    );
    assert_eq!(checks.0.load(Ordering::SeqCst), 2);
    assert!(
        repository.get_tree(tree.id()).unwrap().is_none(),
        "a refused collision registers nothing"
    );
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    assert_eq!(
        connection
            .query_row::<u64, _, _>("SELECT count(*) FROM applied_transactions", [], |row| row
                .get(0))
            .unwrap(),
        1
    );
    connection
        .execute("UPDATE applied_transactions SET receipt=zeroblob(14)", [])
        .unwrap();
    drop(connection);
    assert_eq!(
        repository.apply_batch(&original).unwrap_err().code(),
        "corruption"
    );
    assert_eq!(checks.0.load(Ordering::SeqCst), 3);
    cleanup(&root);
}

#[test]
fn complete_initialize_is_atomic_readable_and_strictly_replayable() {
    let root = unique_root("apply");
    let batch = initialize(&root, "a");
    let mut repository = NativeScmRepository::new(&root);
    let first = repository.apply_batch(&batch).unwrap();
    assert!(matches!(first, ApplyBatchOutcome::Applied { .. }));
    let second = repository.apply_batch(&batch).unwrap();
    assert!(matches!(second, ApplyBatchOutcome::AlreadyApplied { .. }));

    let view = batch
        .canonical_objects()
        .iter()
        .find_map(|o| match o {
            CanonicalObject::RepositoryView(v) => Some(v),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        repository.get_repository_view(view.id()).unwrap(),
        Some(view.clone())
    );
    let current = repository
        .current_repository_view(view.space_id())
        .unwrap()
        .unwrap();
    assert_eq!(current.generation(), 1);
    assert_eq!(current.view_id(), Some(view.id()));

    assert_clean(&root);
    cleanup(&root);
}

#[test]
fn a_view_published_without_its_admission_rolls_everything_back() {
    let root = unique_root("rollback");
    let mut batch = initialize(&root, "b");
    batch = WriteBatch::new(
        batch.transaction_id().clone(),
        batch.canonical_objects().to_vec(),
        batch.entity_records().to_vec(),
        vec![],
        batch.mutations().to_vec(),
    )
    .unwrap();
    let mut repository = NativeScmRepository::new(&root);
    assert!(repository.apply_batch(&batch).is_err());
    assert_no_metadata(&root, "unadmitted View");
    cleanup(&root);
}

#[test]
fn faults_before_commit_rollback_and_fault_after_commit_recovers_by_replay() {
    let root = unique_root("faults");
    let batch = initialize(&root, "c");
    let mut repository = NativeScmRepository::with_fault_injector(
        &root,
        Arc::new(FailAt::once(
            RepositoryFaultPoint::AfterEntitiesAndProjections,
        )),
    );
    assert!(repository.apply_batch(&batch).is_err());
    assert_no_metadata(&root, "fault before the commit");

    let mut repository = NativeScmRepository::with_fault_injector(
        &root,
        Arc::new(FailAt::once(RepositoryFaultPoint::AfterCommit)),
    );
    assert!(repository.apply_batch(&batch).is_err());
    let space = batch
        .entity_records()
        .iter()
        .find_map(|e| {
            if let EntityRecord::Space(v) = e {
                Some(v)
            } else {
                None
            }
        })
        .unwrap();
    let operation = batch
        .entity_records()
        .iter()
        .find_map(|e| {
            if let EntityRecord::Operation(v) = e {
                Some(v)
            } else {
                None
            }
        })
        .unwrap();
    let durable = repository
        .current_repository_view(space.id())
        .unwrap()
        .unwrap();
    assert_eq!(durable.generation(), 1);
    assert_eq!(
        repository.operation_heads(space.id()).unwrap(),
        vec![operation.id().clone()]
    );
    assert_eq!(
        repository.get_operation(operation.id()).unwrap(),
        Some(operation.clone())
    );
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    let receipts: i64 = connection
        .query_row("SELECT count(*) FROM applied_transactions", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(receipts, 1);
    drop(connection);
    let mut retry = NativeScmRepository::new(&root);
    assert!(matches!(
        retry.apply_batch(&batch).unwrap(),
        ApplyBatchOutcome::AlreadyApplied { .. }
    ));
    assert_eq!(
        retry
            .current_repository_view(space.id())
            .unwrap()
            .unwrap()
            .generation(),
        1
    );
    assert_clean(&root);
    drop(retry);
    cleanup(&root);
}

#[test]
fn transaction_id_reuse_and_corrupt_receipts_are_rejected() {
    let root = unique_root("receipt");
    let batch = initialize(&root, "d");
    let mut repository = NativeScmRepository::new(&root);
    repository.apply_batch(&batch).unwrap();

    let other_space = Space::new(
        SpaceId::parse("space:other").unwrap(),
        "Other",
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let different = WriteBatch::new(
        batch.transaction_id().clone(),
        vec![],
        vec![EntityRecord::Space(other_space)],
        vec![],
        vec![],
    )
    .unwrap();
    assert_eq!(
        repository.apply_batch(&different).unwrap_err().code(),
        "transaction_replay_mismatch"
    );

    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    let (digest, receipt): (Vec<u8>, Vec<u8>) = connection
        .query_row(
            "SELECT request_digest, receipt FROM applied_transactions",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    drop(connection);
    let mut replay = |digest: &[u8], receipt: &[u8]| {
        let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
        connection
            .execute(
                "UPDATE applied_transactions SET request_digest=?1, receipt=?2",
                rusqlite::params![digest, receipt],
            )
            .unwrap();
        drop(connection);
        repository.apply_batch(&batch).unwrap_err().code()
    };
    assert_eq!(replay(&[0; 32], &receipt), "transaction_replay_mismatch");
    // Every byte counts: the version, the outcome, the counts and the tag.
    for at in 0..receipt.len() {
        let mut damaged = receipt.clone();
        damaged[at] ^= 1;
        assert_eq!(replay(&digest, &damaged), "corruption", "byte {at}");
    }
    let mut padded = receipt.clone();
    padded.push(0);
    assert_eq!(replay(&digest, &padded), "corruption");
    cleanup(&root);
}

#[test]
fn every_reachable_precommit_fault_boundary_leaves_no_logical_metadata() {
    let points = [
        RepositoryFaultPoint::AfterEachCas,
        RepositoryFaultPoint::AfterAllCas,
        RepositoryFaultPoint::AfterWriterOpen,
        RepositoryFaultPoint::AfterBeginImmediate,
        RepositoryFaultPoint::AfterReplayCheck,
        RepositoryFaultPoint::AfterValidation,
        RepositoryFaultPoint::AfterObjects,
        RepositoryFaultPoint::AfterEntitiesAndProjections,
        RepositoryFaultPoint::AfterAdmissions,
        RepositoryFaultPoint::AfterOperationHeadsCas,
        RepositoryFaultPoint::AfterRepositoryViewCas,
        RepositoryFaultPoint::BeforeReceipt,
        RepositoryFaultPoint::AfterReceiptBeforeCommit,
    ];
    for (index, point) in points.into_iter().enumerate() {
        let root = unique_root(&format!("matrix-{index}"));
        let batch = initialize(&root, &format!("matrix{index}"));
        let mut repository =
            NativeScmRepository::with_fault_injector(&root, Arc::new(FailAt::once(point)));
        assert!(repository.apply_batch(&batch).is_err(), "{point:?}");
        assert_no_metadata(&root, &format!("{point:?}"));
        cleanup(&root);
    }
}

#[test]
fn other_bytes_at_a_loose_path_abort_the_batch_and_are_kept() {
    let root = unique_root("cas-failure");
    let chunk = loose_chunk(7);
    let batch = initialize_with_chunks(&root, "casfailure", std::slice::from_ref(&chunk));
    let path = object_path(&root, &StoreObjectId::ChunkRaw(chunk.id().clone()));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"deliberately-invalid").unwrap();
    let mut repository = NativeScmRepository::new(&root);
    assert!(repository.apply_batch(&batch).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"deliberately-invalid");
    assert_no_metadata(&root, "other bytes");
    cleanup(&root);
}
