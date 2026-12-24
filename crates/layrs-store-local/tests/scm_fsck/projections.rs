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
fn missing_bootstrap_store_identity_is_corruption() {
    let root = TestRoot::new("missing-store-identity");
    initialize(&root);
    mutate(&root, |connection| {
        connection.execute("DELETE FROM stores", []).unwrap();
    });
    assert!(codes(&root).contains(&FsckFindingCode::StoreIdMismatch));
}

#[test]
fn store_projection_accepts_only_the_exact_canonical_format_payload() {
    let root = TestRoot::new("store-payload-exact");
    initialize(&root);
    for invalid in [
        r#"{"extra":true,"storeId":"store:fsck"}"#,
        r#"{"storeId":"store:replacement"}"#,
    ] {
        mutate(&root, |connection| {
            connection
                .execute("UPDATE stores SET payload_json=?1", [invalid])
                .unwrap();
        });
        let report = audit(&root);
        assert!(report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::StoreIdMismatch
                && finding
                    .message
                    .contains("exactly the canonical FORMAT Store payload")
        }));
    }
}

#[test]
fn space_created_at_millis_is_checked_and_rebuildable_from_typed_payload() {
    let root = TestRoot::new("space-created-at");
    initialize(&root);
    mutate(&root, |connection| {
        connection.execute(
            r#"INSERT INTO spaces VALUES(
                'space:timestamp',
                '{"schemaVersion":"layrs.space.v1","spaceId":"space:timestamp","name":"Space","createdAt":"1970-01-01T00:00:01Z","metadata":[]}',
                999
            )"#,
            [],
        ).unwrap();
    });
    assert_timestamp_rebuild(&root, "spaces", "space:timestamp");
}

#[test]
fn fractional_entity_timestamp_roundtrips_and_fsck_is_clean_for_its_projection() {
    let root = TestRoot::new("fractional-created-at");
    initialize(&root);
    let space = Space::new(
        SpaceId::parse("space:fractional").unwrap(),
        "Fractional",
        Timestamp::parse("1970-01-01T00:00:00.1239Z").unwrap(),
        Metadata::empty(),
    )
    .unwrap();
    let payload = String::from_utf8(canonical_json(&space).unwrap()).unwrap();
    mutate(&root, |connection| {
        connection
            .execute(
                "INSERT INTO spaces(space_id,payload_json,created_at_ms) VALUES(?1,?2,123)",
                params![space.id().as_str(), payload],
            )
            .unwrap();
    });

    let store = open(root.path()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(reader.get_space(space.id()).unwrap(), Some(space.clone()));
    drop(reader);
    drop(store);

    let report = audit(&root);
    assert!(!report.findings.iter().any(|finding| {
        finding.code == FsckFindingCode::ProjectionDivergence
            && finding.entity_id.as_deref() == Some(space.id().as_str())
    }));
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
fn layer_created_at_millis_is_checked_and_rebuildable_from_typed_payload() {
    let root = TestRoot::new("layer-created-at");
    initialize(&root);
    mutate(&root, |connection| {
        connection.execute(
            r#"INSERT INTO layers VALUES(
                'layer:timestamp','space:timestamp','base','active',
                '{"schemaVersion":"layrs.layer.v1","layerId":"layer:timestamp","spaceId":"space:timestamp","name":"Layer","kind":"base","status":"active","parentLayerIds":[],"settings":{"automaticCapture":true,"automaticCaptureIdleMs":1000},"createdAt":"1970-01-01T00:00:01Z","metadata":[]}',
                999
            )"#,
            [],
        ).unwrap();
    });
    assert_timestamp_rebuild(&root, "layers", "layer:timestamp");
}

#[test]
fn worktree_created_at_millis_is_checked_and_rebuildable_from_typed_payload() {
    let root = TestRoot::new("worktree-created-at");
    initialize(&root);
    mutate(&root, |connection| {
        connection.execute(
            r#"INSERT INTO worktrees VALUES(
                'worktree:timestamp','store:fsck','space:timestamp','operation:timestamp',
                'C:/checkout','filesystem:timestamp',
                '{"schemaVersion":"layrs.worktree.v1","worktreeId":"worktree:timestamp","storeId":"store:fsck","spaceId":"space:timestamp","activeOperationId":"operation:timestamp","checkoutRoot":"C:/checkout","filesystemIdentity":"filesystem:timestamp","createdAt":"1970-01-01T00:00:01Z","metadata":[]}',
                999
            )"#,
            [],
        ).unwrap();
    });
    assert_timestamp_rebuild(&root, "worktrees", "worktree:timestamp");
}
