use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use layrs_core::scm::{
    Chunk, ChunkingDescriptor, FileManifest, Layer, LayerHeadSet, LayerId, LayerKind,
    LayerSettings, LayerStatus, Metadata, Operation, OperationId, OperationKind, Release,
    ReleaseId, ReleasePublication, ReleasePublicationId, RepoPathComponent, RepositoryView, Space,
    SpaceId, Step, StoreId, Timestamp, Tree, TreeEntry, TreeEntryTarget, TreeId, Worktree,
    WorktreeId, WorktreeStatus, WorktreeViewState,
};
use layrs_store::scm::{
    ApplyBatchOutcome, CanonicalObject, EntityRecord, OperationHeadsCas, RepositoryViewCas,
    ScmReader, ScmRepository, SpaceObjectAdmission, StoreMutation, StoreObjectId, TransactionId,
    WorktreeActiveOperationCas, WriteBatch,
};
use layrs_store_local::scm_v1::{
    CasFaultPoint, FsckOptions, NativeCas, NativeScmRepository, RepositoryFaultInjector,
    RepositoryFaultPoint, fsck_existing, init, open, open_exclusive, set_inline_pack_limit,
};
use rusqlite::Connection;

mod common;
use common::{FailAt, assert_clean, cleanup, unique_root};

#[path = "scm_write_batch/atomic.rs"]
mod atomic;
#[path = "scm_write_batch/history.rs"]
mod history;
#[path = "scm_write_batch/integrity.rs"]
mod integrity;
#[path = "scm_write_batch/publication.rs"]
mod publication;
#[path = "scm_write_batch/streaming.rs"]
mod streaming;

fn initialize(root: &Path, label: &str) -> WriteBatch {
    let store_id = StoreId::parse(format!("store:{label}")).unwrap();
    drop(init(root, store_id).unwrap());
    let space = Space::new(
        SpaceId::parse(format!("space:{label}")).unwrap(),
        "Space",
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let view = RepositoryView::new(space.id().clone(), vec![], vec![], vec![], vec![]).unwrap();
    let operation = Operation::new(
        OperationId::parse(format!("operation:{label}")).unwrap(),
        space.id().clone(),
        vec![],
        view.id().clone(),
        OperationKind::Initialize,
        "Initialize",
        vec![],
        None,
        None,
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    WriteBatch::new(
        TransactionId::new(format!("transaction:{label}")).unwrap(),
        vec![CanonicalObject::RepositoryView(view.clone())],
        vec![
            EntityRecord::Space(space.clone()),
            EntityRecord::Operation(operation.clone()),
        ],
        vec![SpaceObjectAdmission::new(
            space.id().clone(),
            StoreObjectId::RepositoryView(view.id().clone()),
        )],
        vec![
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(space.id().clone(), 0, None, view.id().clone()).unwrap(),
            ),
            StoreMutation::OperationHeads(
                OperationHeadsCas::new(
                    space.id().clone(),
                    vec![],
                    operation.id().clone(),
                    vec![operation.id().clone()],
                )
                .unwrap(),
            ),
        ],
    )
    .unwrap()
}

fn timestamp() -> Timestamp {
    Timestamp::parse("2026-07-20T00:00:00Z").unwrap()
}

/// No row any batch writes: what a refused or failed first batch leaves.
fn assert_no_metadata(root: &Path, context: &str) {
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    for table in [
        "cas_packs",
        "cas_pack_inline",
        "cas_pack_keys",
        "loose_objects",
        "space_pack_admissions",
        "space_loose_admissions",
        "spaces",
        "space_initializers",
        "current_repository_views",
        "operation_heads",
        "gc_roots",
        "applied_transactions",
    ] {
        let count: i64 = connection
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "{context}: {table}");
    }
    let clock: i64 = connection
        .query_row("SELECT next_sequence FROM history_clock", [], |r| r.get(0))
        .unwrap();
    assert_eq!(clock, 1, "{context}");
}

/// `initialize` with `chunks` admitted to its Space.
fn initialize_with_chunks(root: &Path, label: &str, chunks: &[Chunk]) -> WriteBatch {
    let initial = initialize(root, label);
    let space = initial.admissions()[0].space_id();
    let mut objects = initial.canonical_objects().to_vec();
    let mut admissions = initial.admissions().to_vec();
    for chunk in chunks {
        objects.push(CanonicalObject::ChunkRaw(chunk.clone()));
        admissions.push(SpaceObjectAdmission::new(
            space.clone(),
            StoreObjectId::ChunkRaw(chunk.id().clone()),
        ));
    }
    WriteBatch::new(
        initial.transaction_id().clone(),
        objects,
        initial.entity_records().to_vec(),
        admissions,
        initial.mutations().to_vec(),
    )
    .unwrap()
}

/// A chunk too large for a pack: stored in a file of its own.
fn loose_chunk(byte: u8) -> Chunk {
    Chunk::new(vec![byte; 2 * 1024 * 1024]).unwrap()
}

fn object_path(root: &Path, id: &StoreObjectId) -> PathBuf {
    let store = open(root).unwrap();
    NativeCas::open(&store).unwrap().object_path(id).unwrap()
}
