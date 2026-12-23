//! A checkout written by a newer Layrs is refused before any effect.
use super::*;

fn db(store: &ProjectionStore) -> PathBuf {
    store
        .marker
        .metadata_path(store.checkout_root())
        .join("projection.sqlite3")
}
fn set_version(store: &ProjectionStore, version: u32) {
    database::connect(&db(store), true)
        .unwrap()
        .execute_batch(&format!("PRAGMA user_version={version}"))
        .unwrap();
}
fn refused<T>(route: &str, result: Result<T>) {
    match result {
        Err(ProjectionStoreError::Invalid(message)) => {
            assert!(message.contains("projection schema"), "{route}: {message}")
        }
        Err(error) => panic!("{route}: {error}"),
        Ok(_) => panic!("{route} accepted a newer schema"),
    }
}

#[test]
fn open_and_recovery_handles_refuse_a_newer_schema_before_effects() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "fenced", false);
    let root = store.checkout_root();
    let binding = ProjectionStore::inspect_recovery(root).unwrap().binding;
    let handle = ProjectionStore::open_bound_recovery(root, &binding).unwrap();
    for version in [8, 9, 10, 99] {
        set_version(&store, version);
        let before = fs::read(db(&store)).unwrap();
        let mut writer_called = false;
        refused(
            "install",
            store.install_projection(0, &hydration().1, &mut |_, _| {
                writer_called = true;
                Ok(())
            }),
        );
        assert!(!writer_called);
        refused("state", store.state());
        refused("capture", store.capture_patch(0));
        refused("fsck", store.fsck());
        refused("open", ProjectionStore::open(root));
        refused("open recovery", ProjectionStore::open_for_recovery(root));
        refused("inspect", ProjectionStore::inspect_recovery(root));
        refused("resume install", handle.resume_installation());
        refused("resume namespace", handle.resume_namespace());
        refused("resume refresh", handle.resume_refresh());
        refused("resume restore", handle.resume_restore());
        refused("resume rebase", handle.resume_rebase());
        refused("cancel", handle.cancel_shared_reservation());
        refused("resume initialization", handle.resume_initialization());
        refused("recover databases", handle.recover_databases());
        assert_eq!(fs::read(db(&store)).unwrap(), before);
        assert!(!root.join("a.txt").exists());
        assert!(!root.join(".layrs/projection-staging").exists());
    }
}

#[test]
fn a_connection_that_became_newer_is_refused_by_the_operation_fence() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "fence", false);
    let access = format::access(&store, SessionMode::Exclusive).unwrap();
    access
        .connection
        .execute_batch("PRAGMA user_version=8")
        .unwrap();
    refused("verify", access.verify());
    refused(
        "scan",
        crate::projection::capture::scan::scan(&store, &access.connection, &hydration().0, false),
    );
}

#[test]
fn an_owner_with_a_newer_schema_prevents_all_family_reclamation() {
    let f = Fixture::new();
    let family = family(&f);
    let owner = member(&f, &family, "z-owner", false);
    let other = member(&f, &family, "a-valid", false);
    let req = request(&other, "a.txt");
    let prepared = other
        .prepare_offline(&req, &mut |_, _, out| out.write_all(b"alpha"))
        .unwrap();
    other.release_preparation(&prepared.id).unwrap();
    set_version(&owner, 99);
    let path = family.root().join("metadata/catalog.sqlite3");
    let catalog = fs::read(&path).unwrap();
    let before = family.usage().unwrap().content_bytes;
    assert!(before > 0);
    refused("reclamation", family.evict_unretained());
    assert_eq!(family.usage().unwrap().content_bytes, before);
    assert_eq!(fs::read(&path).unwrap(), catalog);
    set_version(&owner, 7);
    assert!(family.evict_unretained().unwrap() > 0);
}
