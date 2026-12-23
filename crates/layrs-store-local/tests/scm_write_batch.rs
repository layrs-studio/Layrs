use std::fs;
use std::path::Path;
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
    RepositoryFaultPoint, fsck_existing, open, open_exclusive,
};
use rusqlite::Connection;

mod common;
use common::{FailAt, assert_clean, cleanup, init, unique_root};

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
