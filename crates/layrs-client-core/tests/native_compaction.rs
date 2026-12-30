mod temp_dir;

use layrs_client_core::native_scm::*;
use layrs_store_local::scm_v1::{self, NativeScmReader};
use std::fs;
use temp_dir::TempDir;
#[test]
fn compaction_retains_historical_targets_operations_views_dirty_state_and_observations() {
    let f = TempDir::new("native-compaction");
    fs::write(f.0.join("file"), b"original").unwrap();
    let w = NativeWorkspace::initialize(&f.0, "Compaction").unwrap();
    let marker = w.create_marker("initial", "").unwrap();
    fs::write(f.0.join("file"), b"release content").unwrap();
    let release = w.create_release("v1", "").unwrap();
    w.hide_marker(marker.id()).unwrap();
    fs::write(f.0.join("file"), b"newest").unwrap();
    w.capture().unwrap();
    fs::write(f.0.join("file"), b"dirty unrecorded").unwrap();
    let state = w.state().unwrap();
    let state_bytes = serde_jcs::to_vec(&state).unwrap();
    let marker_files = w.read_step_files(marker.target_step_id()).unwrap();
    let release_files = w.read_step_files(release.target_step_id()).unwrap();
    let reader = scm_v1::open(w.store_root()).unwrap();
    let before = NativeScmReader::new(&reader)
        .unwrap()
        .observation_projection(state.space.id(), None)
        .unwrap();
    drop(reader);
    let audit = NativeWorkspace::audit_worktree_store(&f.0).unwrap();
    let report = audit.compact_metadata().unwrap();
    assert!(!report.history_deleted);
    let reopened = NativeWorkspace::open(&f.0).unwrap();
    assert_eq!(
        serde_jcs::to_vec(&reopened.state().unwrap()).unwrap(),
        state_bytes
    );
    assert!(reopened.is_dirty().unwrap());
    assert_eq!(fs::read(f.0.join("file")).unwrap(), b"dirty unrecorded");
    assert_eq!(
        reopened.read_step_files(marker.target_step_id()).unwrap(),
        marker_files
    );
    assert_eq!(
        reopened.read_step_files(release.target_step_id()).unwrap(),
        release_files
    );
    assert_eq!(reopened.releases().unwrap()[0].id(), release.id());
    let reader = scm_v1::open(w.store_root()).unwrap();
    let typed = NativeScmReader::new(&reader).unwrap();
    let after = typed
        .observation_projection(state.space.id(), None)
        .unwrap();
    println!(
        "observation watermarks before/after VACUUM: {}/{}; count={}",
        before.snapshot.watermark, after.snapshot.watermark, after.snapshot.count
    );
    assert_eq!(
        serde_jcs::to_vec(&after.by_step).unwrap(),
        serde_jcs::to_vec(&before.by_step).unwrap()
    );
    // A cursor is a history sequence: it survives compaction.
    let resumed = typed
        .observation_projection(state.space.id(), Some(&before.snapshot))
        .unwrap();
    assert_eq!(resumed.snapshot, before.snapshot);
    assert_eq!(
        serde_jcs::to_vec(&resumed.by_step).unwrap(),
        serde_jcs::to_vec(&before.by_step).unwrap()
    );
    let mut invalid = before.snapshot.clone();
    invalid.digest = "0".repeat(64);
    assert!(typed
        .observation_projection(state.space.id(), Some(&invalid))
        .is_err());
    drop(reader);
    assert!(
        scm_v1::fsck_existing(w.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

#[test]
fn unfinished_recovery_in_store_refuses_compaction_without_changing_metadata() {
    let f = TempDir::new("compaction-recovery");
    let w = NativeWorkspace::initialize(&f.0, "Recovery").unwrap();
    let path = {
        let guard = scm_v1::open_exclusive(w.store_root()).unwrap();
        let path = guard.layout().sqlite_path().to_path_buf();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute(
            "INSERT INTO recovery_journals
             VALUES ('recovery:compaction',?1,'digest','operation:old',
                     '/checkout','identity',NULL,'pending',NULL,0,NULL,0)",
            [w.worktree_id().as_str()],
        )
        .unwrap();
        path
    };
    let before = fs::read(&path).unwrap();
    let audit = NativeWorkspace::audit_worktree_store(&f.0).unwrap();
    let error = audit.compact_metadata().unwrap_err();
    assert!(error.to_string().contains("recovery"));
    assert_eq!(fs::read(path).unwrap(), before);
    assert!(!w
        .store_root()
        .join("metadata/metadata-compaction.json")
        .exists());
}
