use super::*;

#[test]
fn passive_operation_imports_are_separate_from_exact_durable_frontier_publication() {
    let root = unique_root("operation-frontier");
    let fixture = fixture();
    seed(&root, &fixture);
    let result_view_id = fixture.operation.resulting_view_id().clone();
    let timestamp = Timestamp::parse("2026-07-19T12:02:00Z").unwrap();
    let durable_heads: Vec<_> = ["a", "b", "c"]
        .into_iter()
        .map(|suffix| {
            Operation::new(
                OperationId::parse(format!("operation:frontier-{suffix}")).unwrap(),
                fixture.space.id().clone(),
                vec![fixture.operation.id().clone()],
                result_view_id.clone(),
                OperationKind::CaptureWorktree,
                format!("frontier {suffix}"),
                vec![],
                None,
                None,
                timestamp.clone(),
                Metadata::empty(),
            )
            .unwrap()
        })
        .collect();
    let durable_outside_frontier = Operation::new(
        OperationId::parse("operation:durable-outside-frontier").unwrap(),
        fixture.space.id().clone(),
        vec![fixture.operation.id().clone()],
        result_view_id.clone(),
        OperationKind::CaptureWorktree,
        "durable historical branch outside current heads",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    plant(
        &root,
        "durable-operations",
        vec![],
        durable_heads
            .iter()
            .chain([&durable_outside_frontier])
            .cloned()
            .map(EntityRecord::Operation)
            .collect(),
        vec![],
    );
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    connection
        .execute("DELETE FROM operation_heads", [])
        .unwrap();
    for (ordinal, operation) in durable_heads.iter().enumerate() {
        connection
            .execute(
                "INSERT INTO operation_heads VALUES (?1, ?2, ?3, 'frontier-seed')",
                params![
                    fixture.space.id().as_str(),
                    operation.id().as_str(),
                    i64::try_from(ordinal).unwrap()
                ],
            )
            .unwrap();
    }
    checkpoint(&connection);
    drop(connection);

    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let passive = Operation::new(
        OperationId::parse("operation:passive-import").unwrap(),
        fixture.space.id().clone(),
        vec![durable_outside_frontier.id().clone()],
        result_view_id.clone(),
        OperationKind::CaptureWorktree,
        "passive historical import",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let passive_only = WriteBatch::new(
        transaction("passive-import-only"),
        vec![],
        vec![EntityRecord::Operation(passive.clone())],
        vec![],
        vec![],
    )
    .unwrap();
    let passive_resolver = CompositeAdmissionResolver::new(&reader, &passive_only).unwrap();
    passive_resolver.validate_batch().unwrap();
    assert!(
        !passive_resolver
            .operation_dag()
            .contains(durable_outside_frontier.id())
    );
    assert!(!passive_resolver.operation_dag().contains(passive.id()));
    for durable_head in &durable_heads {
        assert!(passive_resolver.operation_dag().contains(durable_head.id()));
    }
    assert_eq!(
        reader.operation_heads(fixture.space.id()).unwrap(),
        durable_heads
            .iter()
            .map(|operation| operation.id().clone())
            .collect::<Vec<_>>()
    );

    let published_normal = Operation::new(
        OperationId::parse("operation:published-normal").unwrap(),
        fixture.space.id().clone(),
        vec![durable_heads[0].id().clone()],
        result_view_id.clone(),
        OperationKind::CaptureWorktree,
        "published normal",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let passive_child_of_publication = Operation::new(
        OperationId::parse("operation:passive-child-of-publication").unwrap(),
        fixture.space.id().clone(),
        vec![published_normal.id().clone()],
        result_view_id.clone(),
        OperationKind::CaptureWorktree,
        "passive child of same-batch publication",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let expected_heads: Vec<_> = durable_heads
        .iter()
        .map(|operation| operation.id().clone())
        .collect();
    let mut published_heads = vec![
        durable_heads[1].id().clone(),
        durable_heads[2].id().clone(),
        published_normal.id().clone(),
    ];
    published_heads.sort();
    let import_and_publication = WriteBatch::new(
        transaction("passive-import-and-publication"),
        vec![],
        vec![
            EntityRecord::Operation(passive),
            EntityRecord::Operation(published_normal.clone()),
            EntityRecord::Operation(passive_child_of_publication),
        ],
        vec![],
        vec![
            StoreMutation::OperationHeads(
                OperationHeadsCas::new(
                    fixture.space.id().clone(),
                    expected_heads.clone(),
                    published_normal.id().clone(),
                    published_heads,
                )
                .unwrap(),
            ),
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(
                    fixture.space.id().clone(),
                    1,
                    Some(result_view_id.clone()),
                    published_normal.resulting_view_id().clone(),
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap();
    CompositeAdmissionResolver::new(&reader, &import_and_publication)
        .unwrap()
        .validate_batch()
        .unwrap();

    let integrate_ab = Operation::new(
        OperationId::parse("operation:integrate-ab").unwrap(),
        fixture.space.id().clone(),
        durable_heads[..2]
            .iter()
            .map(|operation| operation.id().clone())
            .collect(),
        result_view_id.clone(),
        OperationKind::IntegrateOperations,
        "incomplete integration",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let no_cas = WriteBatch::new(
        transaction("integrate-ab-no-cas"),
        vec![],
        vec![EntityRecord::Operation(integrate_ab.clone())],
        vec![],
        vec![],
    )
    .unwrap();
    CompositeAdmissionResolver::new(&reader, &no_cas)
        .unwrap()
        .validate_batch()
        .unwrap();

    let incomplete_cas = StoreMutation::OperationHeads(
        OperationHeadsCas::new(
            fixture.space.id().clone(),
            integrate_ab.parent_operation_ids().to_vec(),
            integrate_ab.id().clone(),
            vec![integrate_ab.id().clone()],
        )
        .unwrap(),
    );
    let incomplete = WriteBatch::new(
        transaction("integrate-ab-incomplete-cas"),
        vec![],
        vec![EntityRecord::Operation(integrate_ab.clone())],
        vec![],
        vec![
            incomplete_cas,
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(
                    fixture.space.id().clone(),
                    1,
                    Some(result_view_id.clone()),
                    integrate_ab.resulting_view_id().clone(),
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap();
    let incomplete_error = match CompositeAdmissionResolver::new(&reader, &incomplete) {
        Ok(resolver) => resolver.validate_batch().unwrap_err(),
        Err(error) => error,
    };
    assert_eq!(
        incomplete_error.code(),
        "invalid_operation_heads_transition"
    );

    let complete_parent_ids = expected_heads;
    let integrate_all = Operation::new(
        OperationId::parse("operation:integrate-all").unwrap(),
        fixture.space.id().clone(),
        complete_parent_ids.clone(),
        result_view_id.clone(),
        OperationKind::IntegrateOperations,
        "complete integration",
        vec![],
        None,
        None,
        timestamp,
        Metadata::empty(),
    )
    .unwrap();
    let exact_cas = StoreMutation::OperationHeads(
        OperationHeadsCas::new(
            fixture.space.id().clone(),
            complete_parent_ids,
            integrate_all.id().clone(),
            vec![integrate_all.id().clone()],
        )
        .unwrap(),
    );
    let exact = WriteBatch::new(
        transaction("integrate-all-exact"),
        vec![],
        vec![EntityRecord::Operation(integrate_all.clone())],
        vec![],
        vec![
            exact_cas.clone(),
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(
                    fixture.space.id().clone(),
                    1,
                    Some(result_view_id.clone()),
                    integrate_all.resulting_view_id().clone(),
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap();
    CompositeAdmissionResolver::new(&reader, &exact)
        .unwrap()
        .validate_batch()
        .unwrap();

    assert_eq!(
        WriteBatch::new(
            transaction("duplicate-heads-cas"),
            vec![],
            vec![EntityRecord::Operation(integrate_all)],
            vec![],
            vec![exact_cas.clone(), exact_cas],
        )
        .unwrap_err()
        .code(),
        "duplicate_mutable_target"
    );
    let mismatched_operation_id = OperationId::parse("operation:not-in-batch").unwrap();
    let mismatched_cas = OperationHeadsCas::new(
        fixture.space.id().clone(),
        durable_heads
            .iter()
            .map(|operation| operation.id().clone())
            .collect(),
        mismatched_operation_id.clone(),
        vec![mismatched_operation_id],
    )
    .unwrap();
    let mismatch_error = WriteBatch::new(
        transaction("operation-heads-mismatch"),
        vec![],
        vec![EntityRecord::Operation(durable_heads[0].clone())],
        vec![],
        vec![StoreMutation::OperationHeads(mismatched_cas)],
    )
    .unwrap_err();
    assert_eq!(
        mismatch_error.code(),
        "operation_heads_cas_missing_operation"
    );
    drop(reader);
    drop(store);
    cleanup(&root);
}

#[test]
fn combined_history_rejects_a_second_initialize_operation() {
    let root = unique_root("combined-history-double-init");
    let fixture = fixture();
    seed(&root, &fixture);
    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let duplicate_initialize = Operation::new(
        OperationId::parse("operation:duplicate-combined-init").unwrap(),
        fixture.space.id().clone(),
        vec![],
        fixture.operation.resulting_view_id().clone(),
        OperationKind::Initialize,
        "duplicate initialize",
        vec![],
        None,
        None,
        Timestamp::parse("2026-07-19T12:03:00Z").unwrap(),
        Metadata::empty(),
    )
    .unwrap();
    let batch = WriteBatch::new(
        transaction("combined-history-double-init"),
        vec![],
        vec![EntityRecord::Operation(duplicate_initialize)],
        vec![],
        vec![],
    )
    .unwrap();
    let error = match CompositeAdmissionResolver::new(&reader, &batch) {
        Ok(resolver) => resolver.validate_batch().unwrap_err(),
        Err(error) => error,
    };
    assert_eq!(error.code(), "admission_rejected");
    assert!(error.to_string().contains("durable Initialize Operation"));
    drop(reader);
    drop(store);
    cleanup(&root);
}

#[test]
fn passive_initialize_is_unique_across_sequential_batches_even_outside_heads() {
    let root = unique_root("sequential-passive-initialize");
    let fixture = fixture();
    seed(&root, &fixture);
    let timestamp = Timestamp::parse("2026-07-19T12:03:30Z").unwrap();
    let target_space = Space::new(
        SpaceId::parse("space:sequential-passive-init").unwrap(),
        "Sequential passive init",
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let target_view =
        RepositoryView::new(target_space.id().clone(), vec![], vec![], vec![], vec![]).unwrap();
    let first = Operation::new(
        OperationId::parse("operation:sequential-passive-init-1").unwrap(),
        target_space.id().clone(),
        vec![],
        target_view.id().clone(),
        OperationKind::Initialize,
        "first passive initializer",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();

    plant(
        &root,
        "first-passive-initialize",
        vec![CanonicalObject::RepositoryView(target_view.clone())],
        vec![
            EntityRecord::Space(target_space.clone()),
            EntityRecord::Operation(first.clone()),
        ],
        vec![SpaceObjectAdmission::new(
            target_space.id().clone(),
            StoreObjectId::RepositoryView(target_view.id().clone()),
        )],
    );

    let second = Operation::new(
        OperationId::parse("operation:sequential-passive-init-2").unwrap(),
        target_space.id().clone(),
        vec![],
        target_view.id().clone(),
        OperationKind::Initialize,
        "second passive initializer",
        vec![],
        None,
        None,
        timestamp,
        Metadata::empty(),
    )
    .unwrap();
    let second_batch = WriteBatch::new(
        transaction("sequential-passive-init-second"),
        vec![],
        vec![EntityRecord::Operation(second)],
        vec![],
        vec![],
    )
    .unwrap();
    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader.initializer_in_space(target_space.id()).unwrap(),
        Some(first)
    );
    let error = CompositeAdmissionResolver::new(&reader, &second_batch)
        .err()
        .unwrap();
    assert_eq!(error.code(), "admission_rejected");
    assert!(error.to_string().contains("already has durable Initialize"));
    drop(reader);
    drop(store);
    cleanup(&root);
}

#[test]
fn an_initializer_row_its_operation_disagrees_with_is_corruption() {
    for named in ["another kind", "another Space", "nothing"] {
        let root = unique_root("initializer-row");
        let fixture = fixture();
        seed(&root, &fixture);
        let timestamp = Timestamp::parse("2026-07-19T12:03:50Z").unwrap();
        let view_id = fixture.operation.resulting_view_id();
        let operation = |id: &str, space: &SpaceId, parents, kind| {
            Operation::new(
                OperationId::parse(id).unwrap(),
                space.clone(),
                parents,
                view_id.clone(),
                kind,
                "named by the initializer row",
                vec![],
                None,
                None,
                timestamp.clone(),
                Metadata::empty(),
            )
            .unwrap()
        };
        let other_space = Space::new(
            SpaceId::parse("space:initializer-other").unwrap(),
            "Other",
            timestamp.clone(),
            Metadata::empty(),
        )
        .unwrap();
        let capture = operation(
            "operation:initializer-capture",
            fixture.space.id(),
            vec![fixture.operation.id().clone()],
            OperationKind::CaptureWorktree,
        );
        let foreign = operation(
            "operation:initializer-foreign",
            other_space.id(),
            vec![],
            OperationKind::Initialize,
        );
        let id = match named {
            "another kind" => capture.id().clone(),
            "another Space" => foreign.id().clone(),
            _ => OperationId::parse("operation:initializer-missing").unwrap(),
        };
        plant(
            &root,
            "other-operations",
            vec![],
            vec![
                EntityRecord::Space(other_space.clone()),
                EntityRecord::Operation(capture),
                EntityRecord::Operation(foreign),
            ],
            vec![],
        );
        let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
        connection
            .execute(
                "DELETE FROM space_initializers WHERE space_id=?1",
                [other_space.id().as_str()],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE space_initializers SET operation_id=?2 WHERE space_id=?1",
                params![fixture.space.id().as_str(), id.as_str()],
            )
            .unwrap();
        checkpoint(&connection);
        drop(connection);

        let store = open(&root).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let lookup_error = reader.initializer_in_space(fixture.space.id()).unwrap_err();
        assert_eq!(lookup_error.code(), "corruption", "{named}");
        let second = operation(
            "operation:initializer-second",
            fixture.space.id(),
            vec![],
            OperationKind::Initialize,
        );
        let batch = WriteBatch::new(
            transaction("initializer-second"),
            vec![],
            vec![EntityRecord::Operation(second)],
            vec![],
            vec![],
        )
        .unwrap();
        let admission_error = CompositeAdmissionResolver::new(&reader, &batch)
            .err()
            .unwrap();
        assert_eq!(admission_error.code(), "corruption", "{named}");
        drop(reader);
        drop(store);
        cleanup(&root);
    }
}

#[test]
fn worktree_cas_can_advance_only_to_the_operation_published_in_its_space() {
    let root = unique_root("worktree-publication-coupling");
    let fixture = registered_worktree_fixture();
    seed(&root, &fixture);
    let store = open(&root).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let current = fixture.operation.id().clone();
    let current_view = fixture.operation.resulting_view_id().clone();
    let timestamp = Timestamp::parse("2026-07-19T12:04:00Z").unwrap();
    let published = Operation::new(
        OperationId::parse("operation:worktree-published").unwrap(),
        fixture.space.id().clone(),
        vec![current.clone()],
        current_view.clone(),
        OperationKind::CaptureWorktree,
        "published for worktree",
        vec![],
        None,
        None,
        timestamp.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let passive = Operation::new(
        OperationId::parse("operation:worktree-passive").unwrap(),
        fixture.space.id().clone(),
        vec![current.clone()],
        current_view.clone(),
        OperationKind::CaptureWorktree,
        "passive worktree target",
        vec![],
        None,
        None,
        timestamp,
        Metadata::empty(),
    )
    .unwrap();
    let heads = StoreMutation::OperationHeads(
        OperationHeadsCas::new(
            fixture.space.id().clone(),
            vec![current.clone()],
            published.id().clone(),
            vec![published.id().clone()],
        )
        .unwrap(),
    );
    let view = StoreMutation::RepositoryView(
        RepositoryViewCas::new(
            fixture.space.id().clone(),
            1,
            Some(current_view.clone()),
            published.resulting_view_id().clone(),
        )
        .unwrap(),
    );
    let to_passive = StoreMutation::WorktreeActiveOperation(
        WorktreeActiveOperationCas::new(
            fixture.worktree.id().clone(),
            current.clone(),
            passive.id().clone(),
        )
        .unwrap(),
    );

    let passive_without_publication = WriteBatch::new(
        transaction("worktree-passive-without-publication"),
        vec![],
        vec![EntityRecord::Operation(passive.clone())],
        vec![],
        vec![to_passive.clone()],
    )
    .unwrap();
    assert_eq!(
        CompositeAdmissionResolver::new(&reader, &passive_without_publication)
            .unwrap()
            .validate_batch()
            .unwrap_err()
            .code(),
        "admission_rejected"
    );

    let passive_despite_other_publication = WriteBatch::new(
        transaction("worktree-passive-despite-publication"),
        vec![],
        vec![
            EntityRecord::Operation(passive.clone()),
            EntityRecord::Operation(published.clone()),
        ],
        vec![],
        vec![heads.clone(), view.clone(), to_passive],
    )
    .unwrap();
    assert_eq!(
        CompositeAdmissionResolver::new(&reader, &passive_despite_other_publication)
            .unwrap()
            .validate_batch()
            .unwrap_err()
            .code(),
        "admission_rejected"
    );

    let to_published = StoreMutation::WorktreeActiveOperation(
        WorktreeActiveOperationCas::new(
            fixture.worktree.id().clone(),
            current,
            published.id().clone(),
        )
        .unwrap(),
    );
    let accepted = WriteBatch::new(
        transaction("worktree-to-published"),
        vec![],
        vec![
            EntityRecord::Operation(passive),
            EntityRecord::Operation(published),
        ],
        vec![],
        vec![heads, view, to_published],
    )
    .unwrap();
    CompositeAdmissionResolver::new(&reader, &accepted)
        .unwrap()
        .validate_batch()
        .unwrap();
    drop(reader);
    drop(store);
    cleanup(&root);
}

/// The base Operation's View registers the Worktree, as the durable own-active
/// binding of a Worktree publication requires of its parent and result.
fn registered_worktree_fixture() -> Fixture {
    let mut fixture = fixture();
    let view = RepositoryView::new(
        fixture.space.id().clone(),
        vec![],
        vec![],
        vec![],
        vec![layrs_core::scm::WorktreeViewState::new(
            fixture.worktree.id().clone(),
            None,
            None,
            None,
            layrs_core::scm::WorktreeStatus::Ready,
        )],
    )
    .unwrap();
    for object in &mut fixture.objects {
        if let CanonicalObject::RepositoryView(value) = object {
            *value = view.clone();
        }
    }
    fixture.operation = Operation::new(
        fixture.operation.id().clone(),
        fixture.space.id().clone(),
        vec![],
        view.id().clone(),
        OperationKind::Initialize,
        "initialize",
        vec![],
        None,
        None,
        Timestamp::parse("2026-07-19T12:00:00Z").unwrap(),
        Metadata::empty(),
    )
    .unwrap();
    fixture
}
