use super::*;

#[test]
fn empty_native_store_is_clean_and_fsck_changes_no_bytes_or_paths() {
    let root = TestRoot::new("read-only");
    initialize(&root);
    let before = snapshot(root.path());
    let audit = open_audit(root.path()).unwrap();
    let report = NativeFsck::run(&audit, FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
    drop(audit);
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn a_database_of_another_store_is_corruption() {
    let root = TestRoot::new("store-identity");
    initialize(&root);
    mutate(&root, |connection| {
        connection
            .execute("UPDATE meta SET store_id='store:replacement'", [])
            .unwrap();
    });
    assert!(codes(&root).contains(&FsckFindingCode::StoreIdMismatch));
}

#[test]
fn an_identity_named_by_history_needs_its_row() {
    let root = TestRoot::new("history-identity");
    initialize(&root);
    let space = space("space:identities");
    let view = view(&space, Vec::new(), Vec::new());
    let captured = |id: &str, actor: Option<&str>, device: Option<&str>| {
        EntityRecord::Operation(
            Operation::new(
                OperationId::parse(id).unwrap(),
                space.id().clone(),
                Vec::new(),
                view.id().clone(),
                OperationKind::CaptureWorktree,
                "captured",
                Vec::new(),
                actor.map(|id| ActorId::parse(id).unwrap()),
                device.map(|id| DeviceId::parse(id).unwrap()),
                epoch(),
                Metadata::empty(),
            )
            .unwrap(),
        )
    };
    plant(
        &root,
        vec![CanonicalObject::RepositoryView(view.clone())],
        vec![
            EntityRecord::Space(space.clone()),
            captured("operation:anonymous", None, None),
            captured(
                "operation:identified",
                Some("actor:fsck"),
                Some("device:fsck"),
            ),
        ],
    );
    let identity_findings = || -> Vec<_> {
        audit(&root)
            .findings
            .into_iter()
            .filter(|finding| finding.message.contains("identity row"))
            .filter_map(|finding| finding.entity_id)
            .collect()
    };
    assert_eq!(identity_findings(), Vec::<String>::new());
    mutate(&root, |connection| {
        connection
            .execute("DELETE FROM history_identities", [])
            .unwrap();
    });
    assert_eq!(identity_findings(), ["actor:fsck", "device:fsck"]);
}

#[test]
fn a_column_its_payload_disagrees_with_is_reported_and_rebuildable() {
    let root = TestRoot::new("entity-columns");
    initialize(&root);
    let space = space("space:columns");
    let layer = layer("layer:columns", &space);
    let worktree = Worktree::new(
        WorktreeId::parse("worktree:columns").unwrap(),
        StoreId::parse("store:fsck").unwrap(),
        space.id().clone(),
        OperationId::parse("operation:columns").unwrap(),
        "C:/checkout",
        "filesystem:columns",
        epoch(),
        Metadata::empty(),
    )
    .unwrap();
    plant(
        &root,
        Vec::new(),
        vec![
            EntityRecord::Space(space),
            EntityRecord::Layer(layer),
            EntityRecord::Worktree(worktree),
        ],
    );
    mutate(&root, |connection| {
        connection
            .execute_batch(
                "UPDATE layers SET space_id='space:other';
                 UPDATE worktrees SET filesystem_identity='filesystem:other';",
            )
            .unwrap();
    });
    let report = audit(&root);
    for (table, entity, column) in [
        ("layers", "layer:columns", "space_id"),
        ("worktrees", "worktree:columns", "filesystem_identity"),
    ] {
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == FsckFindingCode::ProjectionDivergence
                    && finding.entity_id.as_deref() == Some(entity)
                    && finding.message.contains(column)
            }),
            "{table}: {:#?}",
            report.findings
        );
        assert!(report.projection_rebuild_plan.actions.iter().any(|action| {
            action.table == table && action.entity_id == entity && action.reason.contains(column)
        }));
    }
}
