use std::fs;
use std::path::Path;

use layrs_core::scm::StoreId;
use layrs_store_local::scm_v1::worktree_audit::audit_worktree_store;
use layrs_store_local::scm_v1::{
    FormatMarker, FormatState, FsckOptions, NativeRecovery, NativeStoreInspection,
    NativeStoreLayout, abandon_creation, fsck_existing, init, inspect, maintain_explicit, open,
    open_audit, open_exclusive, other_format_message,
};
use rusqlite::Connection;

mod common;
use common::{Snapshot, TestRoot, assert_snapshot_eq, cleanup, snapshot, unique_root};

#[test]
fn missing_inspection_and_open_are_strictly_read_only() {
    let root = unique_root("missing-read-only");
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::AbsentOrEmpty { .. }
    ));
    assert!(!root.exists());
    assert!(open(&root).is_err());
    assert!(!root.exists());
}

#[test]
fn fresh_bootstrap_publishes_canonical_ready_marker_and_layout() {
    let root = unique_root("fresh");
    let store_id = store_id("fresh");
    let opened = init(&root, store_id.clone()).unwrap();
    let layout = opened.layout();

    assert_eq!(opened.store_id(), &store_id);
    let connection = Connection::open(layout.sqlite_path()).unwrap();
    let stored_id: String = connection
        .query_row("SELECT store_id FROM meta", [], |row| row.get(0))
        .unwrap();
    assert_eq!(stored_id, store_id.as_str());
    drop(connection);
    assert!(layout.objects_dir().is_dir());
    assert!(layout.staging_dir().is_dir());
    assert!(layout.metadata_dir().is_dir());
    assert!(layout.repair_backups_dir().is_dir());
    let bytes = fs::read(layout.format_path()).unwrap();
    assert_eq!(
        bytes,
        FormatMarker::new(store_id.clone(), FormatState::Ready)
            .canonical_bytes()
            .unwrap()
    );

    let before_open = snapshot(&root);
    let reopened = open(&root).unwrap();
    assert_eq!(reopened.store_id(), &store_id);
    assert_snapshot_eq(&snapshot(&root), &before_open);
    let before = snapshot(&root);
    assert!(init(&root, store_id).is_err());
    assert_snapshot_eq(&snapshot(&root), &before);
    drop(reopened);
    drop(opened);
    cleanup(&root);
}

/// Everywhere but on Windows, a backslash is a letter of a name.
#[cfg(unix)]
#[test]
fn a_store_opens_below_a_folder_whose_name_holds_a_backslash() {
    let root = unique_root("back\\slash");
    drop(init(&root, store_id("backslash")).unwrap());
    open(&root).unwrap();
    cleanup(&root);
}

#[test]
fn a_database_of_another_store_is_refused_without_mutation() {
    let root = unique_root("identity");
    drop(init(&root, store_id("identity")).unwrap());
    let database = root.join("metadata/layrs.sqlite3");
    let set_store = |id: &str| {
        let connection = Connection::open(&database).unwrap();
        connection
            .execute("UPDATE meta SET store_id=?1", [id])
            .unwrap();
        checkpoint(&connection);
    };
    set_store("store:replacement");
    let before = snapshot(&root);
    assert!(open(&root).is_err());
    assert!(open_exclusive(&root).is_err());
    // It holds no Space, which says nothing of the marker's own Store.
    assert!(init(&root, store_id("next")).is_err());
    assert!(abandon_creation(&root, &store_id("identity")).is_err());
    assert_snapshot_eq(&snapshot(&root), &before);

    // Replaced under an open writer.
    set_store(store_id("identity").as_str());
    let mut exclusive = open_exclusive(&root).unwrap();
    set_store("store:replacement");
    assert!(NativeRecovery::new(&mut exclusive).is_err());
    drop(exclusive);
    cleanup(&root);
}

#[test]
fn open_handle_keeps_shared_lock_and_immutable_connection_alive() {
    let root = unique_root("open-handle-lock");
    let opened = init(&root, store_id("open-handle-lock")).unwrap();
    let before = snapshot(&root);

    assert_snapshot_eq(&snapshot(&root), &before);

    let contender = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(opened.layout().lock_path())
        .unwrap();
    assert!(fs2::FileExt::try_lock_exclusive(&contender).is_err());

    drop(opened);
    fs2::FileExt::try_lock_exclusive(&contender).unwrap();
    fs2::FileExt::unlock(&contender).unwrap();
    drop(contender);
    cleanup(&root);
}

#[test]
fn exclusive_handle_is_noop_at_open_and_blocks_other_capabilities() {
    let root = unique_root("exclusive-handle-lock");
    let shared = init(&root, store_id("exclusive-handle-lock")).unwrap();
    assert!(open_exclusive(&root).is_err());
    drop(shared);

    let before = snapshot(&root);
    let exclusive = open_exclusive(&root).unwrap();
    assert!(!root.join("metadata/layrs.sqlite3-wal").exists());
    assert!(!root.join("metadata/layrs.sqlite3-shm").exists());
    assert!(open(&root).is_err());
    assert!(open_audit(&root).is_err());
    drop(exclusive);
    assert_snapshot_eq(&snapshot(&root), &before);
    cleanup(&root);
}

#[test]
fn audit_handle_does_not_open_or_repair_a_corrupt_schema() {
    let root = unique_root("audit-corrupt-schema");
    let opened = init(&root, store_id("audit-corrupt-schema")).unwrap();
    let database = opened.layout().sqlite_path().to_path_buf();
    drop(opened);
    fs::write(&database, b"not sqlite").unwrap();
    let before = snapshot(&root);

    let audit = open_audit(&root).unwrap();
    assert_eq!(audit.store_id(), &store_id("audit-corrupt-schema"));
    assert_snapshot_eq(&snapshot(&root), &before);
    drop(audit);
    assert!(open(&root).is_err());
    assert_snapshot_eq(&snapshot(&root), &before);
    cleanup(&root);
}

#[test]
fn native_initializing_marker_resumes_after_a_bootstrap_boundary_failure() {
    let root = unique_root("resume");
    fs::create_dir_all(&root).unwrap();
    let store_id = store_id("resume");
    let marker = FormatMarker::new(store_id.clone(), FormatState::Initializing);
    fs::write(root.join("FORMAT"), marker.canonical_bytes().unwrap()).unwrap();
    fs::write(root.join("objects"), b"bootstrap blocker").unwrap();

    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::NativeInitializing { .. }
    ));
    assert!(init(&root, store_id.clone()).is_err());
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::NativeInitializing { .. }
    ));

    fs::remove_file(root.join("objects")).unwrap();
    init(&root, store_id.clone()).unwrap();
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::NativeReady { .. }
    ));
    assert_eq!(open(&root).unwrap().store_id(), &store_id);
    cleanup(&root);
}

#[test]
fn initializing_resume_reclaims_only_its_exact_sqlite_stage() {
    let root = unique_root("resume-sqlite-stage");
    fs::create_dir_all(root.join("metadata")).unwrap();
    let store_id = store_id("resume-sqlite-stage");
    let marker = FormatMarker::new(store_id.clone(), FormatState::Initializing);
    fs::write(root.join("FORMAT"), marker.canonical_bytes().unwrap()).unwrap();
    let database = root.join("metadata").join("layrs.sqlite3");
    let stage = database.with_file_name(".layrs.sqlite3.initializing");
    let unrelated = root.join("metadata").join("layrs.sqlite3.not-ours");
    fs::write(&stage, b"abandoned authenticated bootstrap stage").unwrap();
    fs::write(&unrelated, b"must survive").unwrap();

    let opened = init(&root, store_id).unwrap();
    assert!(!stage.exists());
    assert_eq!(fs::read(&unrelated).unwrap(), b"must survive");
    assert!(opened.layout().sqlite_path().is_file());
    drop(opened);
    cleanup(&root);
}

#[test]
fn initializing_resume_never_replaces_a_partial_final_database() {
    let root = unique_root("resume-partial-final");
    fs::create_dir_all(root.join("metadata")).unwrap();
    let store_id = store_id("resume-partial-final");
    let marker = FormatMarker::new(store_id.clone(), FormatState::Initializing);
    let marker_bytes = marker.canonical_bytes().unwrap();
    fs::write(root.join("FORMAT"), &marker_bytes).unwrap();
    let database = root.join("metadata").join("layrs.sqlite3");
    fs::write(&database, b"partial final must not be replaced").unwrap();

    assert!(init(&root, store_id).is_err());
    assert_eq!(
        fs::read(&database).unwrap(),
        b"partial final must not be replaced"
    );
    assert_eq!(fs::read(root.join("FORMAT")).unwrap(), marker_bytes);
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::NativeInitializing { .. }
    ));
    cleanup(&root);
}

/// A complete Store of another format, whole on disk, is refused by every
/// entry point before any change, with what it is and the way out.
#[test]
fn a_store_of_another_format_is_refused_everywhere_without_mutation() {
    let checkout = TestRoot::created("other-format");
    let root = checkout.0.join(".layrs");
    drop(init(&root, store_id("other-format")).unwrap());
    let marker = fs::read_to_string(root.join("FORMAT")).unwrap();
    for version in [2, 7, 9] {
        let other = marker
            .replace(
                "\"formatVersion\":8",
                &format!("\"formatVersion\":{version}"),
            )
            .replace(
                "\"minReaderVersion\":8",
                &format!("\"minReaderVersion\":{version}"),
            );
        fs::write(root.join("FORMAT"), other).unwrap();
        let before = snapshot(&root);
        assert!(matches!(
            inspect(&root).unwrap(),
            NativeStoreInspection::OtherFormat { found_version, .. } if found_version == version
        ));
        let fsck = fsck_existing(&root, FsckOptions::default()).unwrap();
        for (entry, refusal) in [
            (
                "init",
                init(&root, store_id("other-format"))
                    .unwrap_err()
                    .to_string(),
            ),
            ("open", open(&root).unwrap_err().to_string()),
            ("open_audit", open_audit(&root).unwrap_err().to_string()),
            (
                "open_exclusive",
                open_exclusive(&root).unwrap_err().to_string(),
            ),
            ("maintain", maintain_explicit(&root).unwrap_err()),
            (
                "worktree audit",
                audit_worktree_store(&checkout.0).err().unwrap().to_string(),
            ),
            ("fsck", fsck.findings[0].message.clone()),
        ] {
            assert!(
                refusal.contains(&other_format_message(version)),
                "{entry}: {refusal}"
            );
        }
        assert!(other_format_message(version).contains(&format!("format {version}")));
        assert_snapshot_eq(&snapshot(&root), &before);
    }
}

/// Files without a marker are never taken for a Store, whatever they are.
#[test]
fn a_folder_of_other_files_is_refused_without_mutation() {
    let root = unique_root("unrecognized");
    fs::create_dir_all(root.join("metadata")).unwrap();
    rusqlite::Connection::open(root.join("metadata/layrs.sqlite3"))
        .unwrap()
        .execute_batch("CREATE TABLE spaces (space_id TEXT PRIMARY KEY, name TEXT NOT NULL);")
        .unwrap();
    let before = snapshot(&root);
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::Unrecognized { .. }
    ));
    assert_refused_without_mutation(&root, &before);
    cleanup(&root);
}

#[test]
fn invalid_or_incomplete_ready_markers_never_create_missing_layout() {
    let root = unique_root("invalid-ready");
    fs::create_dir_all(&root).unwrap();
    let marker = FormatMarker::new(store_id("invalid-ready"), FormatState::Ready);
    fs::write(root.join("FORMAT"), marker.canonical_bytes().unwrap()).unwrap();
    let before = snapshot(&root);
    assert!(matches!(
        inspect(&root).unwrap(),
        NativeStoreInspection::InvalidNative { .. }
    ));
    assert!(open(&root).is_err());
    assert_snapshot_eq(&snapshot(&root), &before);
    cleanup(&root);
}

#[test]
fn oversized_format_is_classified_with_a_bounded_read_and_no_mutation() {
    let root = unique_root("oversized-format");
    fs::create_dir_all(&root).unwrap();
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(root.join("FORMAT"))
        .unwrap();
    file.set_len(128 * 1024).unwrap();
    drop(file);
    let before = snapshot(&root);
    let inspection = inspect(&root).unwrap();
    let NativeStoreInspection::InvalidNative { reason, .. } = inspection else {
        panic!("oversized FORMAT must be invalid native state");
    };
    assert!(reason.contains("65536-byte FORMAT limit"));
    assert_snapshot_eq(&snapshot(&root), &before);
    cleanup(&root);
}

#[test]
fn layout_rejects_empty_and_filesystem_root_targets() {
    assert!(NativeStoreLayout::new("").is_err());
    let filesystem_root = if cfg!(windows) {
        Path::new(r"C:\")
    } else {
        Path::new("/")
    };
    assert!(NativeStoreLayout::new(filesystem_root).is_err());
}

fn assert_refused_without_mutation(root: &Path, before: &Snapshot) {
    assert!(open(root).is_err());
    assert_snapshot_eq(&snapshot(root), before);
    assert!(init(root, store_id("must-not-install")).is_err());
    assert_snapshot_eq(&snapshot(root), before);
}

fn checkpoint(connection: &Connection) {
    let result: (u32, u32, u32) = connection
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(result.0, 0);
    assert_eq!(result.1, result.2);
}

fn store_id(label: &str) -> StoreId {
    StoreId::parse(format!("store:{label}")).unwrap()
}
