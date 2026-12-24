use layrs_core::scm::{
    Metadata, Operation, OperationId, OperationKind, RepositoryView, Space, SpaceId, StoreId,
    Timestamp, Worktree, WorktreeId,
};
use layrs_store::scm::{CanonicalObject, EntityRecord, TransactionId, WriteBatch};
use layrs_store_local::scm_v1::{
    MutationOutcome, NativeRecovery, PathEvidence, RecoveryError, RecoveryFaultPoint, RecoveryId,
    RecoveryPathPlan, RecoveryPathResult, RecoveryPathRole, RecoveryPathState, RecoveryPlan,
    RecoveryPreparation, RecoveryState, RecoveryType, init, open_exclusive, plant_records,
};
use rusqlite::Connection;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;

mod common;
use common::{FailAt, TestRoot};

fn initialize(label: &str, worktrees: &[&str]) -> TestRoot {
    let root = TestRoot::new(label);
    let store_id = StoreId::parse(format!("store:{label}")).unwrap();
    drop(init(&root.0, store_id.clone()).unwrap());
    let created = Timestamp::parse("2026-07-19T00:00:00Z").unwrap();
    let space = Space::new(
        SpaceId::parse("space:test").unwrap(),
        "Test",
        created.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let view = RepositoryView::new(space.id().clone(), vec![], vec![], vec![], vec![]).unwrap();
    let operation = Operation::new(
        OperationId::parse("operation:base").unwrap(),
        space.id().clone(),
        vec![],
        view.id().clone(),
        OperationKind::Initialize,
        "recovery test baseline",
        vec![],
        None,
        None,
        created.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let mut entities = vec![
        EntityRecord::Space(space.clone()),
        EntityRecord::Operation(operation.clone()),
    ];
    for worktree in worktrees {
        entities.push(EntityRecord::Worktree(
            Worktree::new(
                WorktreeId::parse(*worktree).unwrap(),
                store_id.clone(),
                space.id().clone(),
                operation.id().clone(),
                format!("C:/checkout/{worktree}"),
                format!("identity:{worktree}"),
                created.clone(),
                Metadata::empty(),
            )
            .unwrap(),
        ));
    }
    let baseline = WriteBatch::new(
        TransactionId::new("transaction:baseline").unwrap(),
        vec![CanonicalObject::RepositoryView(view)],
        entities,
        vec![],
        vec![],
    )
    .unwrap();
    plant_records(&root.0, &baseline).unwrap();
    let connection = Connection::open(root.database()).unwrap();
    connection
        .execute(
            "INSERT INTO operation_heads(space_id, operation_id, ordinal, updated_by_transaction_id)
             VALUES ('space:test', 'operation:base', 0, 'seed')",
            [],
        )
        .unwrap();
    drop(connection);
    root
}

fn plan(id: &str, key: &str, worktree: &str, path: &str, kind: RecoveryType) -> RecoveryPlan {
    let paths = if kind == RecoveryType::CasStagingCleanup {
        Vec::new()
    } else {
        vec![RecoveryPathPlan::new(path, RecoveryPathRole::Destination, None).unwrap()]
    };
    RecoveryPlan::new(
        RecoveryId::parse(id).unwrap(),
        key,
        WorktreeId::parse(worktree).unwrap(),
        Some(OperationId::parse("operation:base").unwrap()),
        kind,
        json!({"intent": "test"}),
        paths,
        10,
    )
    .unwrap()
}

fn preparation(path: Option<&str>, retryable: bool) -> RecoveryPreparation {
    let paths = path
        .map(|path| {
            vec![
                PathEvidence::new(
                    path,
                    RecoveryPathRole::Destination,
                    json!({"original": "absent"}),
                )
                .unwrap(),
            ]
        })
        .unwrap_or_default();
    RecoveryPreparation::new(
        json!({"backupDurable": true, "retryable": retryable}),
        paths,
    )
    .unwrap()
}

fn applied(path: &str) -> RecoveryPathResult {
    RecoveryPathResult::new(
        path,
        RecoveryPathRole::Destination,
        RecoveryPathState::Applied,
        json!({"verified": true}),
    )
    .unwrap()
}

/// What a journal must leave alone: the history packs and the heads.
fn operation_snapshot(root: &Path) -> Vec<Vec<String>> {
    let connection = Connection::open(root.join("metadata").join("layrs.sqlite3")).unwrap();
    [
        "SELECT json_array(pack_seq, name, hex(index_digest)) FROM cas_packs ORDER BY pack_seq",
        "SELECT json_array(next_sequence) FROM history_clock",
        "SELECT json_array(space_id, operation_id, ordinal, updated_by_transaction_id)
         FROM operation_heads ORDER BY space_id, ordinal",
    ]
    .into_iter()
    .map(|sql| {
        let mut statement = connection.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    })
    .collect()
}

#[path = "scm_recovery/journal.rs"]
mod journal;
#[path = "scm_recovery/leases.rs"]
mod leases;
#[path = "scm_recovery/lifecycle.rs"]
mod lifecycle;
