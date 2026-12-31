mod worktree_support;
use layrs_client_core::native_scm::*;
use layrs_core::scm::WorktreeStatus;
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::{
    self,
    checkout::CheckoutReader,
    materialize::{MaterializationFaults, MaterializationPoint, NoMaterializationFaults},
    worktrees::WorktreeCreationLease,
};
use std::{
    fs, io,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Barrier,
    },
    time::Duration,
};
use worktree_support::*;

fn lease(workspace: &NativeWorkspace, root: &Path) -> WorktreeCreationLease {
    let store_id = workspace.open_store().unwrap().store_id().clone();
    let identity = CheckoutReader::open(root, None).unwrap().identity();
    WorktreeCreationLease::acquire(
        workspace.store_root(),
        workspace.store_identity(),
        workspace.metadata_identity(),
        &store_id,
        root,
        &identity,
        |path| Ok(CheckoutReader::open(path, None)?.identity()),
    )
    .unwrap()
}

struct BeforeLease(Barrier);
impl WorktreeCreationFaults for BeforeLease {
    fn before_creation_lease(&self) -> io::Result<()> {
        self.0.wait();
        Ok(())
    }
    fn after_locator(&self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn concurrent_same_root_creation_has_one_registration_and_preserves_winner() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let base = own(&primary);
    let root = fixture.directory("same-root");
    let boundary = BeforeLease(Barrier::new(2));
    let results = std::thread::scope(|scope| {
        let create = || {
            primary.create_worktree_with_creation_faults(
                &root,
                base.active_layer_id().unwrap(),
                base.base_step_id().unwrap(),
                &NoMaterializationFaults,
                &boundary,
            )
        };
        let left = scope.spawn(create);
        let right = scope.spawn(create);
        (left.join().unwrap(), right.join().unwrap())
    });
    assert_ne!(results.0.is_ok(), results.1.is_ok());
    let (winner, error) = match results {
        (Ok(winner), Err(error)) | (Err(error), Ok(winner)) => (winner, error),
        _ => unreachable!(),
    };
    assert!(
        matches!(
            error,
            NativeClientError::InvalidState("secondary Worktree directory must be empty")
        ),
        "{error:?}"
    );
    let locator = scm_v1::worktrees::read_locator(&root).unwrap();
    assert_eq!(winner.worktree_id(), &locator.worktree_id);
    assert_eq!(primary.list_worktrees().unwrap().len(), 2);
    assert_eq!(own(&winner).status(), WorktreeStatus::Ready);
    assert_eq!(own(&winner).base_step_id(), base.base_step_id());
    assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"base\0bytes");
    assert_eq!(own(&primary), base);
    assert_clean(&primary, &[base.base_step_id().unwrap().clone()]);
}

struct Stage;
impl WorktreeCreationFaults for Stage {
    fn after_locator(&self) -> io::Result<()> {
        Ok(())
    }
    fn before_locator_publication(&self) -> io::Result<()> {
        Err(io::Error::other("staged reservation"))
    }
}

#[test]
fn concurrent_resume_of_one_staged_locator_keeps_exact_id_and_base() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let base = own(&primary);
    let root = fixture.directory("pending");
    assert!(primary
        .create_worktree_with_creation_faults(
            &root,
            base.active_layer_id().unwrap(),
            base.base_step_id().unwrap(),
            &NoMaterializationFaults,
            &Stage,
        )
        .is_err());
    let bytes = fs::read(root.join(".layrs.reservation")).unwrap();
    let pending = scm_v1::worktrees::read_creation_locator(&root).unwrap();
    let start = Barrier::new(2);
    let (left, right) = std::thread::scope(|scope| {
        let resume = || {
            start.wait();
            NativeWorkspace::resume_worktree(&root)
        };
        let left = scope.spawn(resume);
        let right = scope.spawn(resume);
        (
            left.join().unwrap().unwrap(),
            right.join().unwrap().unwrap(),
        )
    });
    for workspace in [&left, &right] {
        assert_eq!(workspace.worktree_id(), &pending.worktree_id);
        assert_eq!(own(workspace).status(), WorktreeStatus::Ready);
        assert_eq!(own(workspace).base_step_id(), base.base_step_id());
    }
    assert_eq!(primary.list_worktrees().unwrap().len(), 2);
    assert_eq!(fs::read(root.join(".layrs")).unwrap(), bytes);
    assert!(!root.join(".layrs.reservation").exists());
    assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"base\0bytes");
    assert_clean(&primary, &[base.base_step_id().unwrap().clone()]);
}

#[test]
fn root_creation_lease_waits_beyond_short_store_transaction_budget() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let root = fixture.directory("long-creation");
    let held = lease(&primary, &root);
    let store_id = primary.open_store().unwrap().store_id().clone();
    let identity = held.checkout_identity().to_owned();
    std::thread::scope(|scope| {
        let (started, started_rx) = mpsc::channel();
        let (finished, finished_rx) = mpsc::channel();
        let workspace = &primary;
        let root = &root;
        let store_id = &store_id;
        let identity = &identity;
        let worker = scope.spawn(move || {
            let result = WorktreeCreationLease::acquire(
                workspace.store_root(),
                workspace.store_identity(),
                workspace.metadata_identity(),
                store_id,
                root,
                identity,
                |path| {
                    let identity = CheckoutReader::open(path, None)?.identity();
                    started.send(()).unwrap();
                    Ok(identity)
                },
            )
            .and_then(|acquired| acquired.verify());
            finished.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        // Creation holds the root across physical work, not just a short Store
        // transaction. Its waiter must survive the old five-second deadline.
        let waiting = finished_rx.recv_timeout(Duration::from_secs(8));
        held.verify().unwrap();
        drop(held);
        assert!(
            matches!(waiting, Err(mpsc::RecvTimeoutError::Timeout)),
            "root lease stopped waiting before its owner released it: {waiting:?}"
        );
        finished_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    });
    assert!(fs::read_dir(root).unwrap().next().is_none());
    assert_eq!(primary.list_worktrees().unwrap().len(), 1);
}

#[test]
fn namespace_gate_serializes_different_roots_without_holding_store() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let a = lease(&primary, &fixture.directory("a"));
    let b = lease(&primary, &fixture.directory("b"));
    assert_ne!(a.checkout_identity(), b.checkout_identity());
    let held = a.registration_gate().unwrap();
    std::thread::scope(|scope| {
        let (started, started_rx) = mpsc::channel();
        let (finished, finished_rx) = mpsc::channel();
        let b = &b;
        let worker = scope.spawn(move || {
            started.send(()).unwrap();
            let result = b.registration_gate().and_then(|gate| gate.verify());
            finished.send(result).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiting = finished_rx.recv_timeout(Duration::from_millis(50));
        // A normal writer still progresses while a namespace gate is held.
        fs::write(
            primary.checkout_root().unwrap().join("same.txt"),
            b"independent writer",
        )
        .unwrap();
        primary.capture().unwrap();
        held.verify().unwrap();
        drop(held);
        assert!(
            matches!(waiting, Err(mpsc::RecvTimeoutError::Timeout)),
            "gate not exclusive: {waiting:?}"
        );
        finished_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        worker.join().unwrap();
    });
    a.verify().unwrap();
    b.verify().unwrap();
    assert_eq!(primary.list_worktrees().unwrap().len(), 1);
    assert_clean(&primary, &[own(&primary).base_step_id().unwrap().clone()]);
}

struct ProbeGate<'a> {
    lease: &'a WorktreeCreationLease,
    observed: AtomicBool,
}
impl MaterializationFaults for ProbeGate<'_> {
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == MaterializationPoint::AfterJournal {
            let gate = self.lease.registration_gate()?;
            gate.verify()?;
            self.observed.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[test]
fn ordinary_materialization_releases_namespace_gate() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let base = own(&primary);
    let other = lease(&primary, &fixture.directory("other"));
    let probe = ProbeGate {
        lease: &other,
        observed: AtomicBool::new(false),
    };
    let root = fixture.directory("secondary");
    let secondary = primary
        .create_worktree_with_faults(
            &root,
            base.active_layer_id().unwrap(),
            base.base_step_id().unwrap(),
            &probe,
        )
        .unwrap();
    assert!(probe.observed.load(Ordering::SeqCst));
    assert_eq!(own(&secondary).status(), WorktreeStatus::Ready);
    assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"base\0bytes");
    assert_clean(&primary, &[base.base_step_id().unwrap().clone()]);
}

struct FullCreationBarriers {
    registered: Barrier,
    metadata: Barrier,
}
impl WorktreeCreationFaults for FullCreationBarriers {
    fn after_locator(&self) -> io::Result<()> {
        Ok(())
    }
    fn after_registration(&self) -> io::Result<()> {
        // Both callbacks run after the short namespace gate was released.
        self.registered.wait();
        Ok(())
    }
}
impl MaterializationFaults for FullCreationBarriers {
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == MaterializationPoint::BeforeMetadata {
            self.metadata.wait();
        }
        Ok(())
    }
}

/// Each writes its files while the other moves the references of the Space:
/// both are recorded, on what the other left.
#[test]
fn concurrent_full_materializations_both_commit() {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let base = own(&primary);
    let roots = ["a", "b"].map(|name| fixture.directory(name));
    let barriers = FullCreationBarriers {
        registered: Barrier::new(2),
        metadata: Barrier::new(2),
    };
    let create = |root: &Path| {
        let (layer, step) = (base.active_layer_id(), base.base_step_id());
        let (layer, step) = (layer.unwrap(), step.unwrap());
        primary.create_worktree_with_creation_faults(root, layer, step, &barriers, &barriers)
    };
    std::thread::scope(|scope| {
        let creations = roots.each_ref().map(|root| scope.spawn(|| create(root)));
        creations.map(|creation| creation.join().unwrap().unwrap());
    });
    assert_eq!(primary.list_worktrees().unwrap().len(), 3);
    let store = primary.open_store().unwrap();
    let reader = scm_v1::NativeScmReader::new(&store).unwrap();
    let heads = reader
        .operation_heads(primary.state().unwrap().space.id())
        .unwrap();
    for root in &roots {
        let workspace = NativeWorkspace::open(root).unwrap();
        assert!(!workspace.needs_repair().unwrap());
        assert_eq!(own(&workspace).status(), WorktreeStatus::Ready);
        assert_eq!(own(&workspace).base_step_id(), base.base_step_id());
        assert!(heads.contains(workspace.state().unwrap().operation.id()));
        assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"base\0bytes");
        assert!(quarantines(root).is_empty());
    }
    assert_eq!(own(&primary), base);
    assert_clean(&primary, &[base.base_step_id().unwrap().clone()]);
}

/// Captures in another folder while this one is written, at one point of a write
/// that holds the Store from its journal on, or not.
struct Overtake<'a>(&'a NativeWorkspace, MaterializationPoint, bool);
impl MaterializationFaults for Overtake<'_> {
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == self.1 {
            let root = self.0.checkout_root().unwrap();
            fs::write(root.join("same.txt"), b"overtaken").unwrap();
            self.0.capture().unwrap();
        }
        Ok(())
    }
    fn held_session(&self) -> bool {
        self.2
    }
}

/// A restore whose files are staged, or written, when another folder steps on the
/// same Layer ends as one made after that Step: neither loses anything.
#[test]
fn a_restore_overtaken_by_a_step_is_recorded_after_it() {
    overtaken_restore(MaterializationPoint::AfterStaging, true);
    overtaken_restore(MaterializationPoint::BeforeMetadata, false);
}

fn overtaken_restore(at: MaterializationPoint, held: bool) {
    let fixture = Fixture::new();
    let primary = fixture.primary();
    let base = own(&primary);
    let step = base.base_step_id().unwrap();
    let root = fixture.directory("secondary");
    let secondary = primary
        .create_worktree(&root, base.active_layer_id().unwrap(), step)
        .unwrap();
    fs::write(root.join("same.txt"), b"secondary").unwrap();
    secondary.capture().unwrap();
    let restored = secondary
        .restore_step_with_faults(step, None, &Overtake(&primary, at, held))
        .unwrap();
    assert_eq!(fs::read(root.join("same.txt")).unwrap(), b"base\0bytes");
    assert_eq!(own(&secondary).base_step_id(), Some(&restored.step_id));
    assert!(!secondary.is_dirty().unwrap() && !primary.is_dirty().unwrap());
    assert_ne!(own(&primary).base_step_id(), Some(step));
    let store = primary.open_store().unwrap();
    let reader = scm_v1::NativeScmReader::new(&store).unwrap();
    for workspace in [&primary, &secondary] {
        let state = workspace.state().unwrap();
        let heads = reader.operation_heads(state.space.id()).unwrap();
        assert!(heads.contains(state.operation.id()));
    }
}

struct StopAt(MaterializationPoint);
impl MaterializationFaults for StopAt {
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == self.0 {
            Err(io::Error::other("injected fresh checkout interruption"))
        } else {
            Ok(())
        }
    }
}

fn nested_primary(fixture: &Fixture) -> NativeWorkspace {
    let root = fixture.directory("nested-primary");
    fs::create_dir_all(root.join("src/deep")).unwrap();
    fs::write(root.join("top.txt"), b"top").unwrap();
    fs::write(root.join("src/a.txt"), b"a").unwrap();
    fs::write(root.join("src/deep/b.txt"), b"b").unwrap();
    NativeWorkspace::initialize(root, "Fresh checkout").unwrap()
}

fn quarantines(root: &Path) -> Vec<std::path::PathBuf> {
    let name = root.file_name().unwrap().to_str().unwrap();
    let prefix = format!(".{name}.layrs-abandoned-");
    fs::read_dir(root.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(&prefix))
        })
        .collect()
}

/// D2: a fresh checkout interrupted after writing in place but before its
/// metadata commit is quarantined beside the folder (never deleted), then the
/// creation resumes into the emptied folder.
#[test]
fn interrupted_fresh_checkout_is_quarantined_then_resumed() {
    let fixture = Fixture::new();
    let primary = nested_primary(&fixture);
    let base = own(&primary);
    let root = fixture.directory("fresh-interrupted");
    assert!(primary
        .create_worktree_with_faults(
            &root,
            base.active_layer_id().unwrap(),
            base.base_step_id().unwrap(),
            &StopAt(MaterializationPoint::BeforeMetadata),
        )
        .is_err());
    // Written in place before the interruption.
    assert_eq!(fs::read(root.join("src/deep/b.txt")).unwrap(), b"b");
    let secondary = NativeWorkspace::open(&root).unwrap();
    assert_eq!(own(&secondary).status(), WorktreeStatus::Stale);
    assert!(secondary.needs_repair().unwrap());
    assert!(matches!(
        NativeWorkspace::resume_worktree(&root),
        Err(NativeClientError::NeedsRepair)
    ));
    assert_eq!(secondary.recover().unwrap(), 1);
    assert!(!secondary.needs_repair().unwrap());
    let moved = quarantines(&root);
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(fs::read(moved[0].join("src/deep/b.txt")).unwrap(), b"b");
    assert_eq!(fs::read(moved[0].join("top.txt")).unwrap(), b"top");
    let left: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, vec![std::ffi::OsString::from(".layrs")]);
    NativeWorkspace::resume_worktree(&root).unwrap();
    assert_eq!(own(&secondary).status(), WorktreeStatus::Ready);
    assert_eq!(fs::read(root.join("src/a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(root.join("src/deep/b.txt")).unwrap(), b"b");
    assert!(secondary.working_diff_with(false).unwrap().is_empty());
    assert_clean(&primary, &[base.base_step_id().unwrap().clone()]);
}

/// D2: once the metadata committed, recovery keeps the fresh checkout: its
/// files are the Worktree's working copy and nothing is quarantined.
#[test]
fn fresh_checkout_interrupted_after_commit_is_kept() {
    let fixture = Fixture::new();
    let primary = nested_primary(&fixture);
    let base = own(&primary);
    let root = fixture.directory("fresh-committed");
    assert!(primary
        .create_worktree_with_faults(
            &root,
            base.active_layer_id().unwrap(),
            base.base_step_id().unwrap(),
            &StopAt(MaterializationPoint::AfterMetadata),
        )
        .is_err());
    let secondary = NativeWorkspace::open(&root).unwrap();
    assert!(!secondary.needs_repair().unwrap());
    assert_eq!(secondary.recover().unwrap(), 0);
    assert!(quarantines(&root).is_empty());
    assert_eq!(own(&secondary).status(), WorktreeStatus::Ready);
    assert_eq!(fs::read(root.join("top.txt")).unwrap(), b"top");
    assert!(secondary.working_diff_with(false).unwrap().is_empty());
}

/// ADR 0025: the files a new Room wrote are proven at creation, so its first
/// capture reads none of them, and an edit right after it, of the same
/// length, is still seen.
#[test]
fn a_new_room_trusts_its_files_at_once_and_sees_the_next_edit() {
    use layrs_store_local::scm_v1::change_index::{ChangeIndex, StatKey};
    let fixture = Fixture::new();
    let primary = nested_primary(&fixture);
    let base = own(&primary);
    let root = fixture.directory("proven-room");
    let room = primary
        .create_room_worktree(
            &root,
            base.active_layer_id().unwrap(),
            base.base_step_id().unwrap(),
        )
        .unwrap();
    let index = ChangeIndex::load(room.store_root(), room.worktree_id()).unwrap();
    let trusted = |path: &str| {
        let stat = StatKey::of(&fs::metadata(root.join(path)).unwrap()).unwrap();
        index.trusted(path, &stat).is_some()
    };
    for path in ["top.txt", "src/a.txt", "src/deep/b.txt"] {
        assert!(trusted(path), "{path}");
    }
    fs::write(root.join("top.txt"), b"TOP").unwrap();
    assert!(!trusted("top.txt"));
    assert!(matches!(room.capture().unwrap(), CapturePlan::Change(_)));
}
