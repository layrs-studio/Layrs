//! A small materialization holds the exclusive Store from its journal to its
//! metadata commit (council s10, Q1). A process killed in between leaves the
//! applying journal only in the WAL: the next process folds it, sees the
//! pending journal and restores the originals (council s11 r1).
use layrs_client_core::native_scm::NativeWorkspace;
use layrs_core::scm::StepId;
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, MaterializationPoint};
use layrs_store_local::scm_v1::{open, open_exclusive};
use std::{fs, path::PathBuf, process::Command};

const CHILD: &str = "LAYRS_HELD_CRASH_CHILD";
const POINT: &str = "LAYRS_HELD_CRASH_POINT";
const TARGET: &str = "LAYRS_HELD_CRASH_TARGET";

fn files(root: &std::path::Path, old: bool) {
    for i in 0..12 {
        fs::write(
            root.join(format!("file-{i:02}")),
            if old { b"old bytes" } else { b"new bytes" },
        )
        .unwrap();
    }
}

fn assert_files(root: &std::path::Path, old: bool) {
    for i in 0..12 {
        assert_eq!(
            fs::read(root.join(format!("file-{i:02}"))).unwrap(),
            if old { b"old bytes" } else { b"new bytes" }
        );
    }
}

/// Kills the process at one point of the materialization.
struct Abort(MaterializationPoint);
impl MaterializationFaults for Abort {
    fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
        if point == self.0 {
            std::process::abort();
        }
        Ok(())
    }
}

fn point(name: &str) -> MaterializationPoint {
    match name {
        "AfterJournal" => MaterializationPoint::AfterJournal,
        "AfterBackup" => MaterializationPoint::AfterBackup,
        "AfterPath" => MaterializationPoint::AfterPath,
        "BeforeMetadata" => MaterializationPoint::BeforeMetadata,
        other => panic!("unknown point {other}"),
    }
}

/// Notes, at each point between the journal and the metadata commit, whether
/// another holder can take the Store, exclusively or shared.
struct Contender<'a> {
    store: &'a std::path::Path,
    taken: std::cell::RefCell<Vec<bool>>,
}
impl MaterializationFaults for Contender<'_> {
    fn check(&self, point: MaterializationPoint) -> std::io::Result<()> {
        if matches!(
            point,
            MaterializationPoint::AfterJournal
                | MaterializationPoint::AfterBackup
                | MaterializationPoint::AfterPath
                | MaterializationPoint::BeforeMetadata
        ) {
            let exclusive = open_exclusive(self.store).is_ok();
            assert_eq!(open(self.store).is_ok(), exclusive, "{point:?}");
            self.taken.borrow_mut().push(exclusive);
        }
        Ok(())
    }
}

/// In the child: restore the folder to the marked Step, killed at `POINT`.
fn child(root: PathBuf) {
    let workspace = NativeWorkspace::discover(&root).unwrap();
    let target = StepId::parse(std::env::var(TARGET).unwrap()).unwrap();
    let at = point(&std::env::var(POINT).unwrap());
    let _ = workspace.restore_step_with_faults(&target, None, &Abort(at));
    // Not reached: the fault aborts the process.
    std::process::exit(0);
}

#[test]
fn a_held_session_killed_mid_phase_is_recovered_from_its_wal() {
    if let Ok(root) = std::env::var(CHILD) {
        child(PathBuf::from(root));
        return;
    }
    for at in ["AfterJournal", "AfterBackup", "AfterPath", "BeforeMetadata"] {
        let root =
            std::env::temp_dir().join(format!("layrs-materialize-held-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        files(&root, true);
        let workspace = NativeWorkspace::initialize(&root, "Held fixture").unwrap();
        let target = workspace
            .create_marker("old", "")
            .unwrap()
            .target_step_id()
            .clone();
        files(&root, false);
        workspace.capture().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_held_session_killed_mid_phase_is_recovered_from_its_wal",
                "--nocapture",
            ])
            .env(CHILD, &root)
            .env(POINT, at)
            .env(TARGET, target.as_str())
            .status()
            .unwrap();
        assert!(!status.success(), "{at}: the child was not killed");
        // A real crash of a held session: the journal is only in the WAL,
        // never checkpointed.
        let wal = workspace
            .store_root()
            .join("metadata")
            .join("layrs.sqlite3-wal");
        assert!(
            fs::metadata(&wal).map(|m| m.len()).unwrap_or(0) > 0,
            "{at}: the journal is not left in the WAL"
        );
        // A new process: the journal is pending; recovery restores the
        // originals, and the Store opens with an empty WAL.
        assert!(workspace.needs_repair().unwrap(), "{at}");
        assert_eq!(workspace.recover().unwrap(), 1, "{at}");
        assert!(!workspace.needs_repair().unwrap(), "{at}");
        assert_files(&root, false);
        assert!(!workspace.is_dirty().unwrap(), "{at}");
        // The restore itself now succeeds.
        workspace.restore_step(&target, None).unwrap();
        assert_files(&root, true);
        drop(workspace);
        let _ = fs::remove_dir_all(&root);
    }
}

/// Nobody can take the Store between the validation and the commit of a small
/// materialization; past the limit it is released between its phases, and the
/// batch is validated again.
#[test]
fn only_a_small_materialization_holds_the_store_through_its_phases() {
    for (count, held) in [(64, true), (65, false)] {
        let root =
            std::env::temp_dir().join(format!("layrs-materialize-held-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let write = |bytes: &[u8]| {
            for i in 0..count {
                fs::write(root.join(format!("file-{i:02}")), bytes).unwrap();
            }
        };
        write(b"old bytes");
        let workspace = NativeWorkspace::initialize(&root, "Held fixture").unwrap();
        let marker = workspace.create_marker("old", "").unwrap();
        write(b"new bytes");
        workspace.capture().unwrap();
        let contender = Contender {
            store: workspace.store_root(),
            taken: Default::default(),
        };
        workspace
            .restore_step_with_faults(marker.target_step_id(), None, &contender)
            .unwrap();
        let taken = contender.taken.take();
        assert!(taken.len() > count && taken.iter().all(|taken| *taken != held));
        assert_eq!(fs::read(root.join("file-00")).unwrap(), b"old bytes");
        assert!(!workspace.is_dirty().unwrap());
        drop(workspace);
        let _ = fs::remove_dir_all(&root);
    }
}
