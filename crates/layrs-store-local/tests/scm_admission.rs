use std::fs;
use std::path::{Path, PathBuf};

use layrs_core::scm::{
    CaptureReason, Chunk, ChunkingDescriptor, FileChunk, FileManifest, Layer, LayerHeadSet,
    LayerId, LayerKind, LayerSettings, LayerStatus, Marker, MarkerId, MarkerKind, Metadata,
    ObservationId, Operation, OperationId, OperationKind, Release, ReleaseId, ReleasePublication,
    ReleasePublicationId, RepoPathComponent, RepositoryView, RewriteTarget, Space, SpaceId, Step,
    StepId, StepObservation, StoreId, Symlink, Timestamp, Tombstone, Tree, TreeEntry,
    TreeEntryTarget, Worktree, WorktreeId, canonical_json,
};
use layrs_store::scm::{
    CanonicalConflict, CanonicalObject, EntityRecord, FileAvailability, OperationHeadsCas,
    RepositoryViewCas, ScmReader, SpaceObjectAdmission, StoreMutation, StoreObjectId,
    StoreObjectKind, TransactionId, WorktreeActiveOperationCas, WriteBatch,
};
use layrs_store_local::scm_v1::{
    CasLocation, CompositeAdmissionResolver, NativeCas, NativeScmReader, init, open, plant_records,
};
use rusqlite::{Connection, params};

mod common;
use common::{Conflicted, assert_snapshot_eq, cleanup, snapshot, unique_root};

struct Fixture {
    store_id: StoreId,
    space: Space,
    layer: Layer,
    observation: StepObservation,
    operation: Operation,
    worktree: Worktree,
    marker: Marker,
    release: Release,
    publication: ReleasePublication,
    objects: Vec<CanonicalObject>,
}

#[path = "scm_admission/budgets.rs"]
mod budgets;
#[path = "scm_admission/closure.rs"]
mod closure;
#[path = "scm_admission/history.rs"]
mod history;
#[path = "scm_admission/reads.rs"]
mod reads;

fn chunk_file_id(fixture: &Fixture) -> &layrs_core::scm::FileId {
    fixture
        .objects
        .iter()
        .find_map(|object| match object {
            CanonicalObject::FileManifest(value) => Some(value.file_id()),
            _ => None,
        })
        .unwrap()
}

fn fixture() -> Fixture {
    let timestamp = Timestamp::parse("2026-07-19T12:00:00Z").unwrap();
    let metadata = Metadata::empty();
    let store_id = StoreId::parse("store:reader").unwrap();
    let space = Space::new(
        SpaceId::parse("space:reader").unwrap(),
        "Reader",
        timestamp.clone(),
        metadata.clone(),
    )
    .unwrap();
    let layer = Layer::new(
        LayerId::parse("layer:reader").unwrap(),
        space.id().clone(),
        "Reader",
        LayerKind::Base,
        LayerStatus::Active,
        vec![],
        LayerSettings::new(true, 100).unwrap(),
        timestamp.clone(),
        metadata.clone(),
    )
    .unwrap();
    let chunk = Chunk::new(b"reader bytes".to_vec()).unwrap();
    let manifest =
        FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
            .unwrap();
    let tree = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("file.txt").unwrap(),
        TreeEntryTarget::file(manifest.file_id().clone()),
        false,
    )])
    .unwrap();
    let step = Step::new(vec![], tree.id().clone()).unwrap();
    let view = RepositoryView::new(space.id().clone(), vec![], vec![], vec![], vec![]).unwrap();
    let operation = Operation::new(
        OperationId::parse("operation:reader").unwrap(),
        space.id().clone(),
        vec![],
        view.id().clone(),
        OperationKind::Initialize,
        "initialize",
        vec![],
        None,
        None,
        timestamp.clone(),
        metadata.clone(),
    )
    .unwrap();
    let worktree = Worktree::new(
        WorktreeId::parse("worktree:reader").unwrap(),
        store_id.clone(),
        space.id().clone(),
        operation.id().clone(),
        "C:/reader",
        "volume:reader",
        timestamp.clone(),
        metadata.clone(),
    )
    .unwrap();
    let observation = StepObservation::new(
        ObservationId::parse("observation:reader").unwrap(),
        step.id().clone(),
        Some(space.id().clone()),
        Some(operation.id().clone()),
        Some(worktree.id().clone()),
        None,
        None,
        timestamp.clone(),
        CaptureReason::Received,
        metadata.clone(),
    );
    let marker = Marker::new(
        MarkerId::parse("marker:reader").unwrap(),
        space.id().clone(),
        step.id().clone(),
        MarkerKind::Checkpoint,
        "checkpoint",
        "",
        "",
        None,
        timestamp.clone(),
        vec![],
        metadata.clone(),
    )
    .unwrap();
    let release = Release::new(
        ReleaseId::parse("release:reader").unwrap(),
        space.id().clone(),
        step.id().clone(),
        "1.0.0",
        "",
        "",
        None,
        timestamp.clone(),
        vec![],
        metadata.clone(),
    )
    .unwrap();
    let publication = ReleasePublication::new(
        ReleasePublicationId::parse("release-publication:reader").unwrap(),
        release.id().clone(),
        space.id().clone(),
        Some(operation.id().clone()),
        None,
        None,
        timestamp,
        metadata,
    );
    let conflict = conflict();
    Fixture {
        store_id,
        space,
        layer,
        observation,
        operation,
        worktree,
        marker,
        release,
        publication,
        objects: vec![
            CanonicalObject::ChunkRaw(chunk),
            CanonicalObject::FileManifest(manifest),
            CanonicalObject::Tree(tree),
            CanonicalObject::Symlink(Symlink::new("target").unwrap()),
            CanonicalObject::Tombstone(Tombstone::new(None).unwrap()),
            CanonicalObject::Step(step),
            CanonicalObject::RepositoryView(view),
            CanonicalObject::Conflict(conflict),
        ],
    }
}

fn conflict() -> CanonicalConflict {
    let mut payload = serde_json::json!({"schemaVersion":"layrs.conflict.v1","sides":[]});
    let payload_bytes = canonical_json(&payload).unwrap();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-conflict-v1");
    hasher.update(&[0]);
    hasher.update(&payload_bytes);
    let id = layrs_core::scm::ConflictId::parse(format!("blake3:{}", hasher.finalize().to_hex()))
        .unwrap();
    payload
        .as_object_mut()
        .unwrap()
        .insert("conflictId".into(), id.to_string().into());
    CanonicalConflict::new(id, canonical_json(&payload).unwrap()).unwrap()
}

/// A Store holding every record of the fixture, admitted to its Space, whose
/// current View and head are those of the fixture's Operation.
fn seed(root: &Path, fixture: &Fixture) {
    drop(init(root, fixture.store_id.clone()).unwrap());
    plant(
        root,
        "seed",
        fixture.objects.clone(),
        vec![
            EntityRecord::Space(fixture.space.clone()),
            EntityRecord::Layer(fixture.layer.clone()),
            EntityRecord::Operation(fixture.operation.clone()),
            EntityRecord::Worktree(fixture.worktree.clone()),
            EntityRecord::Marker(fixture.marker.clone()),
            EntityRecord::Release(fixture.release.clone()),
            EntityRecord::ReleasePublication(fixture.publication.clone()),
            EntityRecord::StepObservation(fixture.observation.clone()),
        ],
        fixture
            .objects
            .iter()
            .map(|object| SpaceObjectAdmission::new(fixture.space.id().clone(), object.object_id()))
            .collect(),
    );
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    connection
        .execute(
            "INSERT INTO current_repository_views VALUES (?1, 1, ?2, 'seed')",
            params![
                fixture.space.id().as_str(),
                fixture.operation.resulting_view_id().as_str()
            ],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO operation_heads VALUES (?1, ?2, 0, 'seed')",
            params![fixture.space.id().as_str(), fixture.operation.id().as_str()],
        )
        .unwrap();
    checkpoint(&connection);
}

/// Registers records without validating them.
fn plant(
    root: &Path,
    label: &str,
    objects: Vec<CanonicalObject>,
    entities: Vec<EntityRecord>,
    admissions: Vec<SpaceObjectAdmission>,
) {
    let batch = WriteBatch::new(transaction(label), objects, entities, admissions, vec![]).unwrap();
    plant_records(root, &batch).unwrap();
}

/// The one place `id` is stored at.
fn located(root: &Path, id: &StoreObjectId) -> CasLocation {
    let store = open(root).unwrap();
    NativeCas::open(&store)
        .unwrap()
        .locate(id)
        .unwrap()
        .unwrap()
}

fn checkpoint(connection: &Connection) {
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
}

fn transaction(label: &str) -> TransactionId {
    TransactionId::new(format!("transaction:{label}")).unwrap()
}
