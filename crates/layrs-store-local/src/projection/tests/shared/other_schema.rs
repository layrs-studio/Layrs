//! A checkout of another Layrs, earlier or newer, is refused before any effect.
use super::*;

const EARLIER: u32 = database::SCHEMA_VERSION - 1;
const NEWER: u32 = database::SCHEMA_VERSION + 1;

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
fn refused<T>(route: &str, version: u32, result: Result<T>) {
    let expected = if version < database::SCHEMA_VERSION {
        "publish the work of this partial checkout with the Layrs that made it"
    } else {
        "projection schema is newer than this Layrs"
    };
    match result {
        Err(ProjectionStoreError::Invalid(message)) => {
            assert!(message.contains(expected), "{route}: {message}")
        }
        Err(error) => panic!("{route}: {error}"),
        Ok(_) => panic!("{route} accepted schema {version}"),
    }
}

#[test]
fn every_entry_refuses_another_schema_before_effects() {
    let f = Fixture::new();
    let family = family(&f);
    let member = member(&f, &family, "member", false);
    let alone_root = f.0.join("alone");
    fs::create_dir(&alone_root).unwrap();
    let alone = ProjectionStore::create_selected(
        &alone_root,
        identity(),
        hydration().0,
        ProjectionSelection::All,
    )
    .unwrap();
    for store in [&member, &alone] {
        let root = store.checkout_root();
        let binding = ProjectionStore::inspect_recovery(root).unwrap().binding;
        let handle = ProjectionStore::open_bound_recovery(root, &binding).unwrap();
        for version in [6, EARLIER, NEWER, 99] {
            set_version(store, version);
            let before = fs::read(db(store)).unwrap();
            let install = store.install_projection(0, &hydration().1, &mut |_, _| {
                panic!("a refused checkout asks for no content")
            });
            let refused_state =
                |route, result| refused::<VersionedProjection>(route, version, result);
            refused_state("install", install);
            refused_state("state", store.state());
            refused_state("resume install", handle.resume_installation());
            refused_state("resume refresh", handle.resume_refresh());
            refused("capture", version, store.capture_patch(0));
            refused("fsck", version, store.fsck());
            refused("open", version, ProjectionStore::open(root));
            let discovery = ProjectionStore::open_for_recovery(root);
            refused("open recovery", version, discovery);
            refused("inspect", version, ProjectionStore::inspect_recovery(root));
            let bound = ProjectionStore::open_bound_recovery(root, &binding);
            refused("open bound recovery", version, bound);
            refused("resume namespace", version, handle.resume_namespace());
            refused("resume restore", version, handle.resume_restore());
            refused("resume rebase", version, handle.resume_rebase());
            refused("recover databases", version, handle.recover_databases());
            if store.is_shared() {
                refused("cancel", version, handle.cancel_shared_reservation());
            } else {
                let source = ProjectionStore::open_conversion_source(root);
                refused("conversion source", version, source);
            }
            assert_unchanged_database(&fs::read(db(store)).unwrap(), &before);
            assert!(!root.join("a.txt").exists());
            assert!(!root.join(".layrs/projection-staging").exists());
        }
    }
}

#[test]
fn another_schema_with_a_hot_journal_is_refused_before_a_rollback() {
    let f = Fixture::new();
    let store =
        ProjectionStore::create_selected(&f.0, identity(), snapshot(), ProjectionSelection::All)
            .unwrap();
    let binding = ProjectionStore::inspect_recovery(&f.0).unwrap().binding;
    let handle = ProjectionStore::open_bound_recovery(&f.0, &binding).unwrap();
    set_version(&store, EARLIER);
    hot_journal::kill_spilled_writer(&db(&store), "alone", &f.0.join("ready"));
    let journal = PathBuf::from(format!("{}-journal", db(&store).display()));
    let bytes = || (fs::read(db(&store)).unwrap(), fs::read(&journal).unwrap());
    let before = bytes();
    refused("inspect", EARLIER, ProjectionStore::inspect_recovery(&f.0));
    refused("recover databases", EARLIER, handle.recover_databases());
    assert!(bytes() == before, "the refused database or journal changed");
}

#[test]
fn a_database_that_changed_its_schema_is_refused_by_the_operation_fence() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "fence", false);
    let access = format::access(&store, SessionMode::Exclusive).unwrap();
    access
        .connection
        .pragma_update(None, "user_version", NEWER)
        .unwrap();
    refused("verify", NEWER, access.held.validate(&access.connection));
    refused(
        "scan",
        NEWER,
        crate::projection::capture::scan::scan(&access.connection, &access.held, &hydration().0),
    );
}

#[test]
fn an_owner_with_another_schema_prevents_all_family_reclamation() {
    let f = Fixture::new();
    let family = family(&f);
    let owner = member(&f, &family, "z-owner", false);
    let other = member(&f, &family, "a-valid", false);
    let req = request(&other, "a.txt");
    let prepared = other
        .prepare_offline_at_generation(0, &req, &mut |_, _, out| out.write_all(b"alpha"))
        .unwrap();
    other.release_preparation(&prepared.id).unwrap();
    let path = family.root().join("metadata/catalog.sqlite3");
    let catalog = fs::read(&path).unwrap();
    let before = family.usage().unwrap().content_bytes;
    assert!(before > 0);
    for version in [EARLIER, NEWER] {
        set_version(&owner, version);
        refused("reclamation", version, family.evict_unretained());
        assert_eq!(family.usage().unwrap().content_bytes, before);
        assert_eq!(fs::read(&path).unwrap(), catalog);
    }
    set_version(&owner, database::SCHEMA_VERSION);
    assert!(family.evict_unretained().unwrap() > 0);
}
