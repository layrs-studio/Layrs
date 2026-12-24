use super::*;

#[test]
fn unsupported_or_absent_store_is_reported_without_bootstrap() {
    let root = TestRoot::new("absent");
    let report = fsck_existing(root.path(), FsckOptions::default()).unwrap();
    assert_eq!(report.findings[0].code, FsckFindingCode::FormatInvalid);
    assert!(!root.path().exists());
}

#[test]
fn missing_and_tampered_copies_are_reported() {
    let root = TestRoot::new("cas-corruption");
    initialize(&root);
    let tampered = Chunk::new(b"tamper me".to_vec()).unwrap();
    let missing = Chunk::new(b"remove me".to_vec()).unwrap();
    let stored = |chunk: &Chunk| {
        plant(
            &root,
            vec![CanonicalObject::ChunkRaw(chunk.clone())],
            Vec::new(),
        );
        let store = open(root.path()).unwrap();
        NativeCas::open(&store)
            .unwrap()
            .locate(&StoreObjectId::ChunkRaw(chunk.id().clone()))
            .unwrap()
            .unwrap()
    };
    stored(&tampered).flip_stored_byte().unwrap();
    let report = audit(&root);
    assert!(report.findings.iter().any(|finding| {
        finding.code == FsckFindingCode::CasCorruption
            && finding.object_id.as_deref() == Some(tampered.id().as_str())
    }));

    stored(&missing).remove_stored_copy().unwrap();
    let damaged = |report: &FsckReport| {
        report
            .findings
            .iter()
            .filter(|finding| finding.code == FsckFindingCode::CasCorruption)
            .count()
    };
    assert!(damaged(&audit(&root)) > damaged(&report));
}

#[test]
fn manifest_is_reconstructed_from_verified_chunk_bytes() {
    let root = TestRoot::new("manifest-reconstruction");
    initialize(&root);
    let chunk = Chunk::new(b"manifest payload".to_vec()).unwrap();
    let manifest =
        FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
            .unwrap();
    plant(
        &root,
        vec![CanonicalObject::FileManifest(manifest.clone())],
        Vec::new(),
    );
    assert!(audit(&root).findings.iter().any(|finding| {
        finding.code == FsckFindingCode::ManifestReconstructionFailure
            && finding.object_id.as_deref() == Some(manifest.id().as_str())
    }));
}

#[test]
fn records_that_break_the_history_graphs_are_reported() {
    let root = TestRoot::new("history-corruption");
    initialize(&root);
    let ours = space("space:a");
    let theirs = space("space:b");
    let their_layer = layer("layer:b", &theirs);
    let tree = Tree::new(Vec::new()).unwrap();
    let missing = Step::new(Vec::new(), tree.id().clone()).unwrap();
    let old = Step::new(vec![missing.id().clone()], tree.id().clone()).unwrap();
    let new = Step::new(vec![old.id().clone()], tree.id().clone()).unwrap();
    let heads = LayerHeadSet::new(
        their_layer.id().clone(),
        vec![old.id().clone(), new.id().clone()],
    )
    .unwrap();
    let view = view(&ours, vec![heads], Vec::new());
    use OperationKind::{IntegrateOperations, Weave};
    plant(
        &root,
        vec![
            CanonicalObject::Tree(tree),
            CanonicalObject::Step(old.clone()),
            CanonicalObject::Step(new),
            CanonicalObject::RepositoryView(view.clone()),
        ],
        vec![
            EntityRecord::Space(ours),
            EntityRecord::Space(theirs),
            EntityRecord::Layer(their_layer),
            EntityRecord::Operation(operation(
                "operation:a",
                &view,
                Weave,
                &["operation:b", "operation:missing"],
            )),
            EntityRecord::Operation(operation("operation:b", &view, Weave, &["operation:a"])),
            EntityRecord::Operation(operation(
                "operation:one-parent",
                &view,
                IntegrateOperations,
                &["operation:a"],
            )),
        ],
    );
    let report = audit(&root);
    for (code, entity) in [
        (FsckFindingCode::StepParentMissing, old.id().as_str()),
        (FsckFindingCode::ViewHeadsNotAntichain, view.id().as_str()),
        (FsckFindingCode::CrossSpaceReference, view.id().as_str()),
        (FsckFindingCode::OperationParentMissing, "operation:a"),
        (FsckFindingCode::OperationCycle, "operation:a"),
        (FsckFindingCode::OperationCycle, "operation:b"),
        (
            FsckFindingCode::OperationHistoryInvalid,
            "operation:one-parent",
        ),
    ] {
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == code && finding.entity_id.as_deref() == Some(entity)
            }),
            "missing {code:?} of {entity}: {:#?}",
            report.findings
        );
    }
}

#[test]
fn metadata_rows_that_contradict_the_store_are_reported() {
    let root = TestRoot::new("metadata-corruption");
    initialize(&root);
    let space = space("space:a");
    let view = view(&space, Vec::new(), Vec::new());
    plant(
        &root,
        vec![CanonicalObject::RepositoryView(view.clone())],
        vec![
            EntityRecord::Space(space),
            EntityRecord::Operation(operation(
                "operation:mixed",
                &view,
                OperationKind::Initialize,
                &[],
            )),
        ],
    );
    mutate(&root, |connection| {
        connection
            .execute(
                "UPDATE stores SET payload_json='{\"storeId\":\"store:wrong\"}'",
                [],
            )
            .unwrap();
        connection.execute("INSERT INTO layers(layer_id,space_id,layer_kind,layer_status,payload_json,created_at_ms) VALUES('layer:orphan','space:missing','base','active','{}',0)", []).unwrap();
        connection.execute(
            "INSERT INTO recovery_operations(
                recovery_operation_id,idempotency_key,request_digest,worktree_id,operation_id,
                recovery_type,state,payload_json,evidence_json,attempt_count,owner_token,last_error,
                created_at_ms,updated_at_ms,completed_at_ms
             ) VALUES('operation:mixed','recovery:test','digest','worktree:missing','operation:mixed',
                      'restore','pending','{}','{}',0,NULL,NULL,0,0,NULL)",
            [],
        ).unwrap();
        connection
            .execute(
                "INSERT INTO gc_roots VALUES('pin','pin:missing',?1,0)",
                [oid(777)],
            )
            .unwrap();
    });
    let codes = codes(&root);
    for expected in [
        FsckFindingCode::StoreIdMismatch,
        FsckFindingCode::ProjectionDivergence,
        FsckFindingCode::ForeignKeyViolation,
        FsckFindingCode::RecoveryOperationMixing,
        FsckFindingCode::GcRootInvalid,
    ] {
        assert!(codes.contains(&expected), "missing {expected:?}: {codes:?}");
    }
}

#[test]
fn findings_are_globally_capped_and_truncation_is_counted() {
    let root = TestRoot::new("cap");
    initialize(&root);
    mutate(&root, |connection| {
        for value in 100..120 {
            connection
                .execute(
                    "INSERT INTO gc_roots VALUES('pin',?1,?2,0)",
                    params![format!("pin:{value}"), oid(value)],
                )
                .unwrap();
        }
    });
    let report = fsck_existing(root.path(), FsckOptions { max_findings: 3 }).unwrap();
    assert_eq!(report.findings.len(), 3);
    assert!(report.truncated_count >= 17);
}
