use layrs_core::scm::{
    ActorId, CaptureReason, Chunk, ChunkingDescriptor, DeviceId, FileManifest, Layer, LayerHeadSet,
    LayerId, LayerKind, LayerSettings, LayerStatus, Metadata, ObservationId, Operation,
    OperationId, OperationKind, RepoPathComponent, RepositoryView, RewriteTarget, Space, SpaceId,
    Step, StepObservation, StoreId, Timestamp, Tree, TreeEntry, TreeEntryTarget, Worktree,
    WorktreeId, WorktreeStatus, WorktreeViewState, canonical_json,
};
use layrs_store::scm::{
    CanonicalObject, EntityRecord, ScmReader, StoreObjectId, TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::fsck::{NativeFsck, fsck_existing};
use layrs_store_local::scm_v1::{
    FsckFindingCode, FsckOptions, FsckReport, NativeCas, NativeScmReader, init, open, open_audit,
    plant_records,
};
use rusqlite::{Connection, params};
use std::fs;
use std::path::PathBuf;

mod common;
use common::{TestRoot, snapshot};

fn initialize(root: &TestRoot) {
    drop(init(root.path(), StoreId::parse("store:fsck").unwrap()).unwrap());
}

fn mutate(root: &TestRoot, operation: impl FnOnce(&Connection)) {
    let connection = Connection::open(root.database()).unwrap();
    connection
        .pragma_update(None, "foreign_keys", "OFF")
        .unwrap();
    operation(&connection);
    connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
}

fn audit(root: &TestRoot) -> FsckReport {
    fsck_existing(root.path(), FsckOptions::default()).unwrap()
}

fn codes(root: &TestRoot) -> Vec<FsckFindingCode> {
    audit(root)
        .findings
        .into_iter()
        .map(|finding| finding.code)
        .collect()
}

/// Records of any shape, stored as a writer stores them.
fn plant(root: &TestRoot, objects: Vec<CanonicalObject>, entities: Vec<EntityRecord>) {
    let batch = WriteBatch::new(
        TransactionId::new("transaction:plant").unwrap(),
        objects,
        entities,
        Vec::new(),
        Vec::new(),
    )
    .unwrap();
    plant_records(root.path(), &batch).unwrap();
}

fn epoch() -> Timestamp {
    Timestamp::parse("1970-01-01T00:00:00Z").unwrap()
}

fn space(id: &str) -> Space {
    Space::new(
        SpaceId::parse(id).unwrap(),
        "Space",
        epoch(),
        Metadata::empty(),
    )
    .unwrap()
}

fn layer(id: &str, space: &Space) -> Layer {
    Layer::new(
        LayerId::parse(id).unwrap(),
        space.id().clone(),
        "Layer",
        LayerKind::Base,
        LayerStatus::Active,
        Vec::new(),
        LayerSettings::new(true, 1000).unwrap(),
        epoch(),
        Metadata::empty(),
    )
    .unwrap()
}

fn view(
    space: &Space,
    heads: Vec<LayerHeadSet>,
    worktrees: Vec<WorktreeViewState>,
) -> RepositoryView {
    RepositoryView::new(space.id().clone(), heads, Vec::new(), Vec::new(), worktrees).unwrap()
}

fn operation(id: &str, view: &RepositoryView, kind: OperationKind, parents: &[&str]) -> Operation {
    rewriting_operation(id, view, kind, parents, Vec::new())
}

fn rewriting_operation(
    id: &str,
    view: &RepositoryView,
    kind: OperationKind,
    parents: &[&str],
    rewrites: Vec<RewriteTarget>,
) -> Operation {
    Operation::new(
        OperationId::parse(id).unwrap(),
        view.space_id().clone(),
        parents
            .iter()
            .map(|parent| OperationId::parse(*parent).unwrap())
            .collect(),
        view.id().clone(),
        kind,
        "summary",
        rewrites,
        None,
        None,
        epoch(),
        Metadata::empty(),
    )
    .unwrap()
}

fn observation(id: &str, step: &Step, operation: Option<&Operation>) -> StepObservation {
    StepObservation::new(
        ObservationId::parse(id).unwrap(),
        step.id().clone(),
        operation.map(|operation| operation.space_id().clone()),
        operation.map(|operation| operation.id().clone()),
        None,
        None,
        None,
        epoch(),
        CaptureReason::ManualSnapshot,
        Metadata::empty(),
    )
}

#[path = "scm_fsck/integrity.rs"]
mod integrity;
#[path = "scm_fsck/limits.rs"]
mod limits;
#[path = "scm_fsck/projections.rs"]
mod projections;
#[path = "scm_fsck/reachability.rs"]
mod reachability;

fn assert_timestamp_rebuild(root: &TestRoot, table: &str, entity_id: &str) {
    let report = audit(root);
    assert!(report.findings.iter().any(|finding| {
        finding.code == FsckFindingCode::ProjectionDivergence
            && finding.entity_id.as_deref() == Some(entity_id)
            && finding.message.contains("created_at_ms")
    }));
    assert!(report.projection_rebuild_plan.actions.iter().any(|action| {
        action.table == table
            && action.entity_id == entity_id
            && action.reason.contains("created_at_ms")
    }));
}

fn oid(value: u64) -> String {
    format!("blake3:{value:064x}")
}
