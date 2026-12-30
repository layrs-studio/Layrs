mod temp_dir;

use layrs_client_core::native_scm::*;
use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
use layrs_store_local::scm_v1::{self, NativeScmRepository};
use std::{fs, sync::mpsc, sync::Barrier, time::Duration};
use temp_dir::TempDir;

struct Fixture(TempDir, NativeWorkspace);
impl Fixture {
    fn new() -> Self {
        let root = TempDir::new("concurrent");
        fs::write(root.join("file"), b"original").unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Concurrent").unwrap();
        Self(root, workspace)
    }
}

fn prepare(client: &NativeClient, worktree: &WorktreeId, contents: &[u8]) -> PreparedMutation {
    let mut snapshot = SnapshotBuilder::new(SnapshotLimits::default());
    snapshot
        .add_file(RepoPath::parse("file").unwrap(), contents, false)
        .unwrap();
    let base = client.capture_base(worktree).unwrap();
    match client
        .prepare_capture(
            &base,
            snapshot.finish().unwrap(),
            MutationStamp::fresh().unwrap(),
        )
        .unwrap()
    {
        CapturePlan::Change(change) => change,
        _ => panic!("expected capture change"),
    }
}

fn race(root: &std::path::Path, changes: &[PreparedMutation; 2]) -> usize {
    let barrier = Barrier::new(2);
    let results = std::thread::scope(|scope| {
        let jobs: Vec<_> = changes
            .iter()
            .map(|change| {
                let barrier = &barrier;
                scope.spawn(move || {
                    let client = NativeClient::open(root).unwrap();
                    barrier.wait();
                    client.accept(change)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    let winner = results.iter().position(|result| result.is_ok()).unwrap();
    assert_eq!(
        results[1 - winner].as_ref().unwrap_err().code(),
        "cas_mismatch"
    );
    winner
}

#[test]
fn simultaneous_writers_same_worktree_have_one_winner_and_preserve_both_snapshots() {
    let fixture = Fixture::new();
    let client = NativeClient::open(fixture.1.store_root()).unwrap();
    let changes = [
        prepare(&client, fixture.1.worktree_id(), b"left"),
        prepare(&client, fixture.1.worktree_id(), b"right"),
    ];
    let winner = race(fixture.1.store_root(), &changes);
    let loser = 1 - winner;
    let repo = NativeScmRepository::new(fixture.1.store_root());
    assert!(repo
        .object_admitted_to_space(
            &StoreObjectId::Step(changes[winner].step_id().clone()),
            fixture.1.state().unwrap().space.id()
        )
        .unwrap());
    assert!(!repo
        .object_admitted_to_space(
            &StoreObjectId::Step(changes[loser].step_id().clone()),
            fixture.1.state().unwrap().space.id()
        )
        .unwrap());
    assert_eq!(fixture.1.operations(20).unwrap().len(), 2);
    assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"original");
    // Caller retains the losing snapshot and must explicitly prepare against
    // the winner; silently applying the stale batch is never permitted.
    let retry = prepare(
        &client,
        fixture.1.worktree_id(),
        if loser == 0 { b"left" } else { b"right" },
    );
    client.accept(&retry).unwrap();
    let step = repo.get_step(retry.step_id()).unwrap().unwrap();
    assert_eq!(step.parent_step_ids(), &[changes[winner].step_id().clone()]);
    assert_eq!(fixture.1.operations(20).unwrap().len(), 3);
    assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"original");
    assert!(
        scm_v1::fsck_existing(fixture.1.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

#[test]
fn guarded_restore_multihead_view_preserves_divergence_and_undo_recovers_dirty_work() {
    let fixture = Fixture::new();
    let workspace = &fixture.1;
    workspace.create_layer("topic").unwrap();
    workspace.switch_layer("topic").unwrap();
    fs::write(fixture.0.join("file"), b"right").unwrap();
    workspace.capture().unwrap();
    let right = workspace
        .create_marker("right", "")
        .unwrap()
        .target_step_id()
        .clone();
    workspace.switch_layer("main").unwrap();
    fs::write(fixture.0.join("file"), b"left").unwrap();
    workspace.capture().unwrap();
    let source = workspace.state().unwrap();
    let state = &source.view.worktrees()[0];
    let active = state.active_layer_id().unwrap();
    let left = state.base_step_id().unwrap().clone();
    let heads = source
        .view
        .layer_heads()
        .iter()
        .map(|heads| {
            if heads.layer_id() == active {
                LayerHeadSet::new(active.clone(), vec![left.clone(), right.clone()]).unwrap()
            } else {
                heads.clone()
            }
        })
        .collect();
    let view = RepositoryView::new(
        source.space.id().clone(),
        heads,
        source.view.marker_ids().to_vec(),
        source.view.release_ids().to_vec(),
        source.view.worktrees().to_vec(),
    )
    .unwrap();
    let stamp = MutationStamp::fresh().unwrap();
    let operation = Operation::new(
        stamp.operation_id,
        source.space.id().clone(),
        vec![source.operation.id().clone()],
        view.id().clone(),
        OperationKind::ReceiveRemoteState,
        "Receive divergent test head",
        vec![],
        None,
        None,
        stamp.timestamp,
        Metadata::empty(),
    )
    .unwrap();
    let mut repo = NativeScmRepository::new(workspace.store_root());
    let current = repo
        .current_repository_view(source.space.id())
        .unwrap()
        .unwrap();
    repo.apply_batch(
        &WriteBatch::new(
            stamp.transaction_id,
            vec![CanonicalObject::RepositoryView(view.clone())],
            vec![EntityRecord::Operation(operation.clone())],
            vec![SpaceObjectAdmission::new(
                source.space.id().clone(),
                StoreObjectId::RepositoryView(view.id().clone()),
            )],
            vec![
                StoreMutation::RepositoryView(
                    RepositoryViewCas::new(
                        source.space.id().clone(),
                        current.generation(),
                        current.view_id().cloned(),
                        view.id().clone(),
                    )
                    .unwrap(),
                ),
                StoreMutation::OperationHeads(
                    OperationHeadsCas::new(
                        source.space.id().clone(),
                        vec![source.operation.id().clone()],
                        operation.id().clone(),
                        vec![operation.id().clone()],
                    )
                    .unwrap(),
                ),
                StoreMutation::WorktreeActiveOperation(
                    WorktreeActiveOperationCas::new(
                        workspace.worktree_id().clone(),
                        source.operation.id().clone(),
                        operation.id().clone(),
                    )
                    .unwrap(),
                ),
            ],
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(fixture.0.join("file"), b"left changed").unwrap();
    workspace.capture().unwrap();
    fs::write(fixture.0.join("uncommitted"), b"dirty bytes").unwrap();
    let before = workspace.state().unwrap().operation.id().clone();
    let preview = workspace.preview_restore_operation(operation.id()).unwrap();
    assert_eq!(workspace.state().unwrap().operation.id(), &before);
    workspace
        .restore_operation_guarded(operation.id(), &preview.expected)
        .unwrap();
    let restored = workspace.state().unwrap();
    assert_eq!(restored.view.layer_heads(), view.layer_heads());
    assert_eq!(restored.view.marker_ids(), view.marker_ids());
    assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"left");
    assert!(!fixture.0.join("uncommitted").exists());
    workspace.undo().unwrap();
    assert_eq!(fs::read(fixture.0.join("file")).unwrap(), b"left changed");
    assert_eq!(
        fs::read(fixture.0.join("uncommitted")).unwrap(),
        b"dirty bytes"
    );
    assert!(workspace
        .state()
        .unwrap()
        .view
        .layer_heads()
        .iter()
        .find(|heads| heads.layer_id() == active)
        .unwrap()
        .step_ids()
        .contains(&right));
    assert!(
        scm_v1::fsck_existing(workspace.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

/// A write that tells when it is part way, and stays there for a while.
struct Slow(mpsc::Sender<()>);
impl MaterializationFaults for Slow {
    fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
        if point == MaterializationPoint::AfterJournal {
            self.0.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(150));
        }
        Ok(())
    }
    fn held_session(&self) -> bool {
        false
    }
}

/// Such a write looks like one that stopped: nothing is to be recovered.
#[test]
fn a_command_waits_for_the_write_that_another_makes_to_its_folder() {
    let Fixture(root, workspace) = &Fixture::new();
    let first = workspace.last_step(workspace.worktree_id()).unwrap();
    type Command = fn(&NativeWorkspace, &StepId);
    let commands: [(&str, Command); 9] = [
        ("status", |w, _| {
            let status = w.status_report(true).unwrap();
            assert_eq!((status.needs_repair, status.dirty), (false, Some(false)));
        }),
        ("diff", |w, _| assert!(w.working_diff().unwrap().is_empty())),
        ("restore --preview", |w, first| {
            let preview = w.preview_restore_step(first, None).unwrap();
            assert!(preview.changes.is_empty());
        }),
        ("recover", |w, _| assert_eq!(w.recover().unwrap(), 0)),
        ("step", |w, _| {
            assert!(matches!(w.capture(), Ok(CapturePlan::Unchanged { .. })));
        }),
        ("layer create", |w, _| {
            w.create_layer("side").unwrap();
        }),
        ("restore", |w, first| {
            w.restore_step(first, None).unwrap();
        }),
        ("layer use", |w, _| {
            w.switch_layer("side").unwrap();
        }),
        ("undo and redo", |w, _| {
            w.undo().unwrap();
            w.redo(None).unwrap();
        }),
    ];
    for (name, command) in commands {
        fs::write(root.join("file"), name).unwrap();
        workspace.capture().unwrap();
        let (started, part_way) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let writer = NativeWorkspace::open(root).unwrap();
                writer.restore_step_with_faults(&first, None, &Slow(started))
            });
            part_way.recv().unwrap();
            command(&NativeWorkspace::open(root).unwrap(), &first);
        });
        assert_eq!(fs::read(root.join("file")).unwrap(), b"original", "{name}");
    }
}
