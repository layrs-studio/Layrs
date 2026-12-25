//! What a batch does to the history records of a Store: the sequences it
//! takes, its own records while it is validated, the damaged ones it needs.
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use layrs_core::scm::{
    CaptureReason, Layer, LayerHeadSet, LayerId, LayerKind, LayerSettings, LayerStatus, Metadata,
    ObservationId, Operation, OperationId, OperationKind, RepositoryView, RepositoryViewId, Space,
    SpaceId, Step, StepId, StepObservation, StoreId, Timestamp, Tree,
};
use layrs_store::scm::{
    CanonicalObject, EntityRecord, OperationHeadsCas, RepositoryViewCas, ScmReader, ScmRepository,
    SpaceObjectAdmission, StoreMutation, TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::{
    FsckFindingCode, FsckOptions, NativeScmRepository, RepositoryFaultPoint, forget_loaded_packs,
    fsck_existing, init, set_inline_pack_limit,
};
use rusqlite::Connection;

mod common;
use common::{FailAt, TestRoot, assert_fsck_clean};

/// A Space holding one empty Step.
struct Lane {
    space: SpaceId,
    step: StepId,
    view: RepositoryViewId,
    initialize: OperationId,
}

fn timestamp() -> Timestamp {
    Timestamp::parse("2026-12-25T00:00:00Z").unwrap()
}

fn batch(
    transaction: &str,
    objects: Vec<CanonicalObject>,
    entities: Vec<EntityRecord>,
    admissions: Vec<SpaceObjectAdmission>,
    mutations: Vec<StoreMutation>,
) -> WriteBatch {
    let transaction = TransactionId::new(format!("transaction:{transaction}")).unwrap();
    WriteBatch::new(transaction, objects, entities, admissions, mutations).unwrap()
}

/// `record` alone: an import, which moves no head.
fn import(transaction: &str, record: EntityRecord) -> WriteBatch {
    batch(transaction, vec![], vec![record], vec![], vec![])
}

fn begin(root: &Path, label: &str) -> Lane {
    let space = SpaceId::parse(format!("space:{label}")).unwrap();
    let layer = Layer::new(
        LayerId::parse(format!("layer:{label}")).unwrap(),
        space.clone(),
        "Main",
        LayerKind::Base,
        LayerStatus::Active,
        vec![],
        LayerSettings::new(true, 100).unwrap(),
        timestamp(),
        Metadata::empty(),
    )
    .unwrap();
    let tree = Tree::new(vec![]).unwrap();
    let step = Step::new(vec![], tree.id().clone()).unwrap();
    let view = RepositoryView::new(
        space.clone(),
        vec![LayerHeadSet::new(layer.id().clone(), vec![step.id().clone()]).unwrap()],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let lane = Lane {
        space: space.clone(),
        step: step.id().clone(),
        view: view.id().clone(),
        initialize: OperationId::parse(format!("operation:{label}")).unwrap(),
    };
    let initialize = lane.operation(label, OperationKind::Initialize, vec![]);
    let objects = vec![
        CanonicalObject::Tree(tree),
        CanonicalObject::Step(step),
        CanonicalObject::RepositoryView(view),
    ];
    let admissions = objects
        .iter()
        .map(|object| SpaceObjectAdmission::new(space.clone(), object.object_id()))
        .collect();
    let head = lane.initialize.clone();
    let batch = batch(
        label,
        objects,
        vec![
            EntityRecord::Space(
                Space::new(space.clone(), "Space", timestamp(), Metadata::empty()).unwrap(),
            ),
            EntityRecord::Layer(layer),
            EntityRecord::Operation(initialize),
        ],
        admissions,
        vec![
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(space.clone(), 0, None, lane.view.clone()).unwrap(),
            ),
            StoreMutation::OperationHeads(
                OperationHeadsCas::new(space, vec![], head.clone(), vec![head]).unwrap(),
            ),
        ],
    );
    NativeScmRepository::new(root).apply_batch(&batch).unwrap();
    lane
}

impl Lane {
    fn operation(&self, name: &str, kind: OperationKind, parents: Vec<OperationId>) -> Operation {
        Operation::new(
            OperationId::parse(format!("operation:{name}")).unwrap(),
            self.space.clone(),
            parents,
            self.view.clone(),
            kind,
            "Operation",
            vec![],
            None,
            None,
            timestamp(),
            Metadata::empty(),
        )
        .unwrap()
    }

    fn capture(&self, name: &str, parent: &OperationId) -> Operation {
        self.operation(name, OperationKind::CaptureWorktree, vec![parent.clone()])
    }

    fn observation(&self, name: &str, operation: &OperationId) -> StepObservation {
        StepObservation::new(
            ObservationId::parse(format!("observation:{name}")).unwrap(),
            self.step.clone(),
            Some(self.space.clone()),
            Some(operation.clone()),
            None,
            None,
            None,
            timestamp(),
            CaptureReason::Received,
            Metadata::empty(),
        )
    }
}

/// A Store of which every pack is a file.
fn store(label: &str) -> TestRoot {
    let root = TestRoot::new(label);
    set_inline_pack_limit(&root.0, Some(0));
    init(&root.0, StoreId::parse(format!("store:{label}")).unwrap()).unwrap();
    root
}

fn next_sequence(root: &TestRoot) -> i64 {
    Connection::open(root.database())
        .unwrap()
        .query_row("SELECT next_sequence FROM history_clock", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn pack_files(root: &TestRoot) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(root.0.join("objects/packs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    files
}

/// A batch stopped between its published pack and its transaction gave its
/// sequences to nobody: the next batch takes them, and the stopped one, whose
/// pack is never registered, takes the following ones when it is tried again.
#[test]
fn the_sequences_of_a_stopped_batch_go_to_the_next_one() {
    let root = store("stopped-sequence");
    let lane = begin(&root.0, "stopped-sequence");
    let before = next_sequence(&root);
    let stopped = lane.capture("stopped", &lane.initialize);
    let stopped_batch = import("stopped", EntityRecord::Operation(stopped.clone()));
    let packs = pack_files(&root).len();
    NativeScmRepository::with_fault_injector(
        &root.0,
        Arc::new(FailAt::once(RepositoryFaultPoint::AfterAllCas)),
    )
    .apply_batch(&stopped_batch)
    .unwrap_err();
    assert_eq!(pack_files(&root).len(), packs + 1, "its pack is published");
    assert_eq!(next_sequence(&root), before);

    let next = lane.capture("next", &lane.initialize);
    let mut repository = NativeScmRepository::new(&root.0);
    repository
        .apply_batch(&import("next", EntityRecord::Operation(next.clone())))
        .unwrap();
    assert_eq!(next_sequence(&root), before + 1);
    assert_eq!(repository.get_operation(stopped.id()).unwrap(), None);
    assert_eq!(repository.get_operation(next.id()).unwrap(), Some(next));

    repository.apply_batch(&stopped_batch).unwrap();
    assert_eq!(next_sequence(&root), before + 2);
    assert_eq!(
        repository.get_operation(stopped.id()).unwrap(),
        Some(stopped)
    );
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// The durable horizon: a batch's pack is registered before the batch is
/// validated, and an imported Operation found there would pass for a stored
/// one, whose place in the history nobody checks again. Its parents exist, so
/// no later check would refuse it.
#[test]
fn an_operation_is_never_read_back_from_its_own_batch() {
    let root = store("own-operation");
    let lane = begin(&root.0, "own-operation");
    let other = begin(&root.0, "other");
    let mut repository = NativeScmRepository::new(&root.0);
    for (operation, reason) in [
        (
            lane.operation("rootless", OperationKind::CaptureWorktree, vec![]),
            "requires a parent",
        ),
        (
            lane.capture("foreign", &other.initialize),
            "in another Space",
        ),
    ] {
        let error = repository
            .apply_batch(&import(
                "refused",
                EntityRecord::Operation(operation.clone()),
            ))
            .unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(repository.get_operation(operation.id()).unwrap(), None);
    }
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// Beside a damaged history block, a batch that needs one of its records, or
/// carries it again, is refused as corruption (the record is unknown, neither
/// absent nor found), and one that does not need it is written.
#[test]
fn a_damaged_history_block_refuses_only_the_writes_that_need_it() {
    let root = store("damaged-history");
    let lane = begin(&root.0, "damaged-history");
    let known = pack_files(&root);
    let lost = lane.capture("lost", &lane.initialize);
    let mut repository = NativeScmRepository::new(&root.0);
    repository
        .apply_batch(&import("lost", EntityRecord::Operation(lost.clone())))
        .unwrap();
    // Its pack holds this record alone: past the pack's header (16 bytes) and
    // the block's (5), the block's stored bytes.
    let pack = pack_files(&root)
        .into_iter()
        .find(|path| !known.contains(path))
        .unwrap();
    let mut image = fs::read(&pack).unwrap();
    image[12 + 5 + 1] ^= 0x5a;
    fs::write(&pack, image).unwrap();
    forget_loaded_packs();

    let corrupt = |error: layrs_store::scm::StoreError| assert_eq!(error.code(), "corruption");
    corrupt(repository.get_operation(lost.id()).unwrap_err());
    for (transaction, record) in [
        (
            "child",
            EntityRecord::Operation(lane.capture("child", lost.id())),
        ),
        (
            "observed",
            EntityRecord::StepObservation(lane.observation("observed", lost.id())),
        ),
        ("again", EntityRecord::Operation(lost.clone())),
    ] {
        corrupt(
            repository
                .apply_batch(&import(transaction, record))
                .unwrap_err(),
        );
    }
    let sound = lane.capture("sound", &lane.initialize);
    repository
        .apply_batch(&import("sound", EntityRecord::Operation(sound.clone())))
        .unwrap();
    assert_eq!(repository.get_operation(sound.id()).unwrap(), Some(sound));
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(!report.is_clean());
    assert!(
        report
            .findings
            .iter()
            .all(|finding| finding.code == FsckFindingCode::CasCorruption),
        "only the damage is reported: {:#?}",
        report.findings
    );
}

/// A clone brings a whole history in one batch, however long: each Step is
/// checked against its parents, which must not cost the bounded ancestry
/// questions.
#[test]
fn a_batch_brings_a_history_of_17000_steps() {
    let root = store("long-history");
    let lane = begin(root.path(), "long-history");
    let tree = Tree::new(vec![]).unwrap();
    let mut history: Vec<CanonicalObject> = Vec::new();
    let mut head = lane.step.clone();
    for _ in 0..17_000 {
        let step = Step::new(vec![head], tree.id().clone()).unwrap();
        head = step.id().clone();
        history.push(CanonicalObject::Step(step));
    }
    NativeScmRepository::new(root.path())
        .apply_batch(&batch("history", history, vec![], vec![], vec![]))
        .unwrap();
    assert!(
        NativeScmRepository::new(root.path())
            .is_step_ancestor(&lane.step, &head)
            .unwrap()
    );
}
