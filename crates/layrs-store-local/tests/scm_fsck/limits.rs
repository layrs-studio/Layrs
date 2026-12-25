use super::*;

#[test]
fn invalid_core_payload_never_yields_a_projection_rebuild_action() {
    let root = TestRoot::new("typed-rebuild");
    initialize(&root);
    mutate(&root, |connection| {
        connection.execute(
            "INSERT INTO layers(layer_id,space_id,payload_json) VALUES('layer:invalid','space:missing','{}')",
            [],
        ).unwrap();
    });
    let report = audit(&root);
    assert!(report.findings.iter().any(|finding| {
        finding.code == FsckFindingCode::ProjectionDivergence
            && finding.entity_id.as_deref() == Some("layer:invalid")
            && finding.message.contains("rejected by Core")
    }));
    assert!(
        !report
            .projection_rebuild_plan
            .actions
            .iter()
            .any(|action| { action.entity_id == "layer:invalid" })
    );
}

#[test]
fn an_uncheckpointed_wal_ends_the_inspection() {
    let root = TestRoot::new("wal-finding");
    initialize(&root);
    let wal_path = PathBuf::from(format!("{}-wal", root.database().display()));
    fs::write(&wal_path, b"uncheckpointed").unwrap();
    let report = fsck_existing(root.path(), FsckOptions { max_findings: 1 }).unwrap();
    assert_eq!(report.findings[0].code, FsckFindingCode::UncheckpointedWal);
}

/// One walk judges all the heads of a Layer, so no number of them stops the
/// inspection.
#[test]
fn every_head_that_another_descends_from_is_reported() {
    let root = TestRoot::new("chained-heads");
    initialize(&root);
    let space = space("space:pairs");
    let layer = layer("layer:pairs", &space);
    let tree = Tree::new(Vec::new()).unwrap();
    let mut steps = vec![Step::new(Vec::new(), tree.id().clone()).unwrap()];
    for _ in 1..100 {
        let parent = steps.last().unwrap().id().clone();
        steps.push(Step::new(vec![parent], tree.id().clone()).unwrap());
    }
    let heads = steps.iter().map(|step| step.id().clone()).collect();
    let heads = LayerHeadSet::new(layer.id().clone(), heads).unwrap();
    let mut objects = vec![
        CanonicalObject::Tree(tree),
        CanonicalObject::RepositoryView(view(&space, vec![heads], Vec::new())),
    ];
    objects.extend(steps.into_iter().map(CanonicalObject::Step));
    plant(
        &root,
        objects,
        vec![EntityRecord::Space(space), EntityRecord::Layer(layer)],
    );
    let report = audit(&root);
    assert!(!report.is_truncated());
    let chained = report
        .findings
        .iter()
        .filter(|finding| finding.code == FsckFindingCode::ViewHeadsNotAntichain);
    assert_eq!(chained.count(), 99);
}

#[test]
fn oversized_format_is_bounded_before_read_and_fsck_is_read_only() {
    let root = TestRoot::new("bounded-format-bytes");
    initialize(&root);
    let format_path = root.path().join("FORMAT");
    let file = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&format_path)
        .unwrap();
    file.set_len(128 * 1024).unwrap();
    drop(file);
    let before = snapshot(root.path());
    let report = fsck_existing(root.path(), FsckOptions { max_findings: 1 }).unwrap();
    assert_eq!(report.findings[0].code, FsckFindingCode::WorkBudgetExceeded);
    assert!(report.is_truncated());
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn oversized_entity_payload_reserves_budget_finding_when_cap_is_full() {
    let root = TestRoot::new("bounded-entity-payload");
    initialize(&root);
    mutate(&root, |connection| {
        connection
            .execute(
                "INSERT INTO marker_proofs VALUES('marker:missing','proof:missing',0)",
                [],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO spaces(space_id,payload_json) VALUES('space:huge',json_object('schemaVersion','layrs.space.v1','spaceId','space:huge','name','Huge','createdAt','1970-01-01T00:00:00Z','metadata',json_array(json_object('key','padding','value',printf('%.*c',?1,'x')))))",
            [17 * 1024 * 1024_u64],
        ).unwrap();
    });
    let report = fsck_existing(root.path(), FsckOptions { max_findings: 1 }).unwrap();
    assert_eq!(report.findings.len(), 1);
    assert_eq!(report.findings[0].code, FsckFindingCode::WorkBudgetExceeded);
    assert!(report.is_truncated());
}

#[test]
fn large_cas_object_is_audited_whatever_the_finding_cap() {
    let root = TestRoot::new("bounded-cas-object");
    initialize(&root);
    let chunk = Chunk::new(vec![42; 5 * 1024 * 1024]).unwrap();
    plant(
        &root,
        vec![CanonicalObject::ChunkRaw(chunk.clone())],
        Vec::new(),
    );
    let report = fsck_existing(root.path(), FsckOptions { max_findings: 1 }).unwrap();
    assert!(report.is_clean(), "{:?}", report.findings);
    assert_eq!(report.checked_objects, 1);
    let audit = open_audit(root.path()).unwrap();
    NativeCas::open_audit(&audit)
        .unwrap()
        .verify(&StoreObjectId::ChunkRaw(chunk.id().clone()))
        .unwrap();
}
