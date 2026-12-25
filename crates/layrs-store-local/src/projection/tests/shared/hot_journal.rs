//! A process killed in the middle of a transaction leaves a hot journal: what is
//! refused, what is discovered, and that no database byte changes.
use super::*;

// Executed only by the bounded subprocess tests below. Deliberately killed with
// an uncommitted cache-spilled SQLite transaction; no graceful rollback occurs.
#[test]
fn sqlite_spill_child() {
    let Some(path) = std::env::var_os("LAYRS_PARTIAL_SPILL_PATH") else {
        return;
    };
    let mode = std::env::var("LAYRS_PARTIAL_SPILL_MODE").unwrap();
    let ready = std::env::var_os("LAYRS_PARTIAL_SPILL_READY").unwrap();
    let c = rusqlite::Connection::open(PathBuf::from(path)).unwrap();
    c.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA cache_size=4; PRAGMA cache_spill=ON; BEGIN IMMEDIATE;").unwrap();
    if mode == "catalog" {
        c.execute("UPDATE quota SET bytes=1", []).unwrap();
        for i in 0..512 {
            c.execute(
                "INSERT INTO reservations VALUES(?1,'worktree:a',?2,1)",
                rusqlite::params![format!("spill-{i}"), "x".repeat(8192)],
            )
            .unwrap();
        }
    } else if mode == "alone" {
        // A checkout alone has neither claims nor observations.
        for i in 0..128 {
            let id = format!("blake3:{i:064x}");
            c.execute(
                "INSERT INTO projection_capture_chunks VALUES(?1,0,?1,?2)",
                rusqlite::params![id, vec![9u8; 65536]],
            )
            .unwrap();
        }
    } else {
        c.execute("DELETE FROM projection_claims", []).unwrap();
        for i in 0..128 {
            c.execute(
                "INSERT INTO projection_observations VALUES(?1,?2)",
                rusqlite::params![format!("spill-{i}"), vec![9u8; 65536]],
            )
            .unwrap();
        }
    }
    fs::write(ready, b"spilled").unwrap();
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

pub(super) fn kill_spilled_writer(path: &Path, mode: &str, ready: &Path) {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "projection::tests::shared::hot_journal::sqlite_spill_child",
            "--nocapture",
        ])
        .env("LAYRS_PARTIAL_SPILL_PATH", path)
        .env("LAYRS_PARTIAL_SPILL_MODE", mode)
        .env("LAYRS_PARTIAL_SPILL_READY", ready)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().unwrap();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !ready.exists() && std::time::Instant::now() < until {
        if child.try_wait().unwrap().is_some() {
            panic!("spill child exited before readiness");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let signaled = ready.exists();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(signaled, "spill child timed out");
    let journal = PathBuf::from(format!("{}-journal", path.display()));
    assert!(fs::metadata(journal).unwrap().len() > 512);
    let readonly =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let error = readonly
        .query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
        .unwrap_err();
    assert!(database::readonly_rollback(
        &ProjectionStoreError::Database(error)
    ));
}

#[test]
fn killed_catalog_spill_refuses_recovery_without_readable_admission() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    let path = family.root().join("metadata/catalog.sqlite3");
    kill_spilled_writer(&path, "catalog", &f.0.join("ready"));
    let spilled = fs::read(&path).unwrap();
    let journal = PathBuf::from(format!("{}-journal", path.display()));
    let spilled_journal = fs::read(&journal).unwrap();
    assert!(ProjectionStore::open_for_recovery(store.checkout_root()).is_err());
    let discovery = ProjectionStore::inspect_recovery(store.checkout_root()).unwrap();
    assert_eq!(
        discovery.recovery,
        vec![ProjectionRecoveryReason::FamilyRollback]
    );
    assert!(!discovery.conversion_eligible);
    assert_unchanged_database(&fs::read(&path).unwrap(), &spilled);
    assert!(
        ProjectionStore::open_bound_recovery(store.checkout_root(), &discovery.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert!(PartialStoreFamily::open(family.root()).is_err());
    assert!(family.usage().is_err());
    assert_unchanged_database(&fs::read(&path).unwrap(), &spilled);
    assert_unchanged_database(&fs::read(&journal).unwrap(), &spilled_journal);
}

#[test]
fn killed_owner_spill_refuses_recovery_without_losing_claims() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    fs::write(store.checkout_root().join("a.txt"), b"accepted").unwrap();
    store.capture_patch(1).unwrap();
    let path = family
        .member_metadata(&store.identity().worktree_id)
        .join("projection.sqlite3");
    kill_spilled_writer(&path, "owner", &f.0.join("ready"));
    let spilled = fs::read(&path).unwrap();
    let journal = PathBuf::from(format!("{}-journal", path.display()));
    let spilled_journal = fs::read(&journal).unwrap();
    let discovery = ProjectionStore::inspect_recovery(store.checkout_root()).unwrap();
    assert_eq!(
        discovery.recovery,
        vec![ProjectionRecoveryReason::WorktreeRollback]
    );
    assert_unchanged_database(&fs::read(&path).unwrap(), &spilled);
    assert!(
        ProjectionStore::open_bound_recovery(store.checkout_root(), &discovery.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert!(family.evict_unretained().is_err());
    assert_unchanged_database(&fs::read(&path).unwrap(), &spilled);
    assert_unchanged_database(&fs::read(&journal).unwrap(), &spilled_journal);
}

#[test]
fn initializing_hot_owner_is_discovered_but_recovery_refuses_private_rollback() {
    let f = Fixture::new();
    let family = family(&f);
    let root = f.0.join("a");
    fs::create_dir(&root).unwrap();
    let id = WorktreeId::parse("worktree:a").unwrap();
    assert!(
        family
            .create_worktree_with_faults(
                &root,
                id.clone(),
                hydration().0,
                ProjectionSelection::All,
                &StopAtMarker
            )
            .is_err()
    );
    let db = family.member_metadata(&id).join("projection.sqlite3");
    kill_spilled_writer(&db, "owner", &f.0.join("ready"));
    let spilled = fs::read(&db).unwrap();
    let journal = PathBuf::from(format!("{}-journal", db.display()));
    let spilled_journal = fs::read(&journal).unwrap();
    let inspection = ProjectionStore::inspect_recovery(&root).unwrap();
    assert_eq!(
        inspection.recovery,
        vec![
            ProjectionRecoveryReason::Initializing,
            ProjectionRecoveryReason::WorktreeRollback
        ]
    );
    assert!(
        ProjectionStore::open_bound_recovery(&root, &inspection.binding)
            .and_then(|recovery| recovery.resume_initialization())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &spilled);
    assert!(
        ProjectionStore::open_bound_recovery(&root, &inspection.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert!(
        ProjectionStore::open_bound_recovery(&root, &inspection.binding)
            .and_then(|recovery| recovery.resume_initialization())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &spilled);
    assert_unchanged_database(&fs::read(&journal).unwrap(), &spilled_journal);
    assert_eq!(
        ProjectionStore::inspect_recovery(&root).unwrap(),
        inspection
    );
}

#[test]
fn unready_conversion_hot_owner_refuses_recovery_and_preserves_source_and_files() {
    let f = Fixture::new();
    let family = family(&f);
    let source_root = f.0.join("source");
    let destination = f.0.join("destination");
    fs::create_dir(&source_root).unwrap();
    fs::create_dir(&destination).unwrap();
    let (before, after) = hydration();
    let source = ProjectionStore::create_selected(
        &source_root,
        identity(),
        before,
        ProjectionSelection::All,
    )
    .unwrap();
    source.install_projection(0, &after, &mut provide).unwrap();
    let source_db = source_root.join(".layrs/metadata/projection.sqlite3");
    let source_bytes = fs::read(&source_db).unwrap();
    let id = WorktreeId::parse("worktree:a").unwrap();
    assert!(
        source
            .convert_into_family_with_faults(
                &family,
                &destination,
                id.clone(),
                &ConversionStop(ConversionPoint::CheckoutCopied)
            )
            .is_err()
    );
    let db = family.member_metadata(&id).join("projection.sqlite3");
    kill_spilled_writer(&db, "owner", &f.0.join("ready"));
    let spilled = fs::read(&db).unwrap();
    let journal = PathBuf::from(format!("{}-journal", db.display()));
    let spilled_journal = fs::read(&journal).unwrap();
    let inspection = ProjectionStore::inspect_recovery(&destination).unwrap();
    assert!(
        inspection
            .recovery
            .contains(&ProjectionRecoveryReason::WorktreeRollback)
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &spilled);
    assert!(
        ProjectionStore::open_bound_recovery(&destination, &inspection.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert!(
        ProjectionStore::open_bound_recovery(&destination, &inspection.binding)
            .and_then(|recovery| recovery.resume_initialization())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &spilled);
    assert_unchanged_database(&fs::read(&journal).unwrap(), &spilled_journal);
    assert_eq!(
        ProjectionStore::inspect_recovery(&destination).unwrap(),
        inspection
    );
    assert_unchanged_database(&fs::read(&source_db).unwrap(), &source_bytes);
    assert_eq!(fs::read(source_root.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(destination.join("a.txt")).unwrap(), b"alpha");
}

#[test]
fn discovery_rejects_wrong_private_binding_before_classifying_family_rollback() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let binding = ProjectionStore::inspect_recovery(store.checkout_root())
        .unwrap()
        .binding;
    let catalog = family.root().join("metadata/catalog.sqlite3");
    kill_spilled_writer(&catalog, "catalog", &f.0.join("ready"));
    let spilled = fs::read(&catalog).unwrap();
    let db = family
        .member_metadata(&store.identity().worktree_id)
        .join("projection.sqlite3");
    let retained = db.with_extension("retained");
    fs::rename(&db, &retained).unwrap();
    fs::copy(&retained, &db).unwrap();
    assert!(ProjectionStore::inspect_recovery(store.checkout_root()).is_err());
    assert!(
        ProjectionStore::open_bound_recovery(store.checkout_root(), &binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&catalog).unwrap(), &spilled);
}

#[test]
fn a_checkout_alone_rolls_its_hot_journal_back_explicitly() {
    let f = Fixture::new();
    let store =
        ProjectionStore::create_selected(&f.0, identity(), snapshot(), ProjectionSelection::All)
            .unwrap();
    let db = f.0.join(".layrs/metadata/projection.sqlite3");
    kill_spilled_writer(&db, "alone", &f.0.join("ready"));
    let before = fs::read(&db).unwrap();
    let inspection = ProjectionStore::inspect_recovery(&f.0).unwrap();
    assert!(!inspection.shared);
    assert_eq!(
        inspection.recovery,
        vec![ProjectionRecoveryReason::WorktreeRollback]
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &before);
    let recovered = ProjectionStore::open_bound_recovery(&f.0, &inspection.binding)
        .and_then(|recovery| recovery.recover_databases())
        .unwrap();
    assert!(recovered.recovery.is_empty());
    store.fsck().unwrap();
}
