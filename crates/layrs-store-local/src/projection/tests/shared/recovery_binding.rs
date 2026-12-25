//! A recovery acts only on the exact checkout, database and family inspected.
use super::*;

fn reject_all(handle: &ProjectionRecovery) {
    assert!(handle.recover_databases().is_err());
    assert!(handle.resume_initialization().is_err());
    assert!(handle.resume_installation().is_err());
    assert!(handle.resume_namespace().is_err());
    assert!(handle.resume_refresh().is_err());
    assert!(handle.resume_restore().is_err());
    assert!(handle.resume_rebase().is_err());
    assert!(handle.cancel_shared_reservation().is_err());
}

#[test]
fn inspected_binding_refuses_independently_valid_replacement_even_with_same_logical_ids() {
    for same_ids in [false, true] {
        let f = Fixture::new();
        let a_family = family(&f);
        let a = member(&f, &a_family, "live", false);
        let root = a.checkout_root().to_owned();
        fs::write(root.join("user-data"), b"original user data").unwrap();
        let a_binding = ProjectionStore::inspect_recovery(&root).unwrap().binding;
        // Preserve A intact. B is independently created at the exact same path.
        let retained = f.0.join("retained-a");
        fs::rename(&root, &retained).unwrap();
        fs::create_dir(&root).unwrap();
        let family_root = f.0.join("family-b");
        fs::create_dir(&family_root).unwrap();
        let mut identity = a_family.identity().clone();
        if !same_ids {
            identity.store_id = StoreId::parse("store:replacement").unwrap();
        }
        let b_family = PartialStoreFamily::create(
            family_root,
            identity,
            SharedQuota {
                bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();
        let id = if same_ids {
            a.identity().worktree_id.clone()
        } else {
            WorktreeId::parse("worktree:replacement").unwrap()
        };
        assert!(
            b_family
                .create_worktree_with_faults(
                    &root,
                    id.clone(),
                    hydration().0,
                    ProjectionSelection::All,
                    &StopAtMarker
                )
                .is_err()
        );
        let b = ProjectionStore::inspect_recovery(&root).unwrap();
        assert_eq!(b.recovery, vec![ProjectionRecoveryReason::Initializing]);
        assert_eq!(a_binding.identity == b.binding.identity, same_ids);
        assert_ne!(a_binding.checkout_identity, b.binding.checkout_identity);
        let db = b_family.member_metadata(&id).join("projection.sqlite3");
        hot_journal::kill_spilled_writer(&db, "owner", &f.0.join("ready"));
        let before = fs::read(&db).unwrap();
        assert!(ProjectionStore::open_bound_recovery(&root, &a_binding).is_err());
        assert!(
            ProjectionStore::open_bound_recovery(&root, &a_binding)
                .and_then(|recovery| recovery.recover_databases())
                .is_err()
        );
        assert!(
            ProjectionStore::open_bound_recovery(&root, &a_binding)
                .and_then(|recovery| recovery.resume_initialization())
                .is_err()
        );
        assert_unchanged_database(&fs::read(&db).unwrap(), &before);
        // Even the correct identity cannot prove an ordinary backend through
        // a hot shared private database. Preserve the interrupted replacement.
        let journal = PathBuf::from(format!("{}-journal", db.display()));
        let journal_before = fs::read(&journal).unwrap();
        assert!(
            ProjectionStore::open_bound_recovery(&root, &b.binding)
                .and_then(|recovery| recovery.recover_databases())
                .is_err()
        );
        assert_unchanged_database(&fs::read(&db).unwrap(), &before);
        assert_eq!(fs::read(&journal).unwrap(), journal_before);
        assert_eq!(
            fs::read(retained.join("user-data")).unwrap(),
            b"original user data"
        );
    }
}

#[test]
fn retained_handle_refuses_a_replaced_database_with_identical_sql_bytes() {
    let f = Fixture::new();
    let store =
        ProjectionStore::create_selected(&f.0, identity(), snapshot(), ProjectionSelection::All)
            .unwrap();
    let inspected = ProjectionStore::inspect_recovery(&f.0).unwrap();
    let handle = ProjectionStore::open_bound_recovery(&f.0, &inspected.binding).unwrap();
    let db = f.0.join(".layrs/metadata/projection.sqlite3");
    let old = db.with_extension("retained");
    fs::rename(&db, &old).unwrap();
    fs::copy(&old, &db).unwrap();
    let replacement = ProjectionStore::inspect_recovery(&f.0).unwrap();
    assert_eq!(
        replacement.binding.marker_digest,
        inspected.binding.marker_digest
    );
    assert_ne!(
        replacement.binding.database_identity,
        inspected.binding.database_identity
    );
    let before = fs::read(&db).unwrap();
    reject_all(&handle);
    assert!(
        ProjectionStore::open_bound_recovery(store.checkout_root(), &inspected.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&db).unwrap(), &before);
}

#[test]
fn retained_handle_refuses_valid_family_marker_drift_before_hot_catalog_rollback() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let before = ProjectionStore::inspect_recovery(store.checkout_root()).unwrap();
    let handle =
        ProjectionStore::open_bound_recovery(store.checkout_root(), &before.binding).unwrap();
    let catalog = family.root().join("metadata/catalog.sqlite3");
    let retained = catalog.with_extension("retained");
    fs::rename(&catalog, &retained).unwrap();
    fs::copy(&retained, &catalog).unwrap();
    // Model an independently valid family catalog replacement. The locator
    // still has identical logical identity/incarnation/root/private bindings.
    let pin = crate::projection::file::DatabasePin::open(&catalog).unwrap();
    let marker_path = family.root().join("FORMAT");
    let mut marker: serde_json::Value =
        serde_json::from_slice(&fs::read(&marker_path).unwrap()).unwrap();
    marker["databaseIdentity"] = serde_json::Value::String(pin.identity().to_owned());
    drop(pin);
    let bytes = layrs_core::scm::canonical_json(&marker).unwrap();
    let c = database::connect(&catalog, true).unwrap();
    c.execute("UPDATE family SET marker=?1 WHERE singleton=1", [&bytes])
        .unwrap();
    drop(c);
    fs::write(&marker_path, bytes).unwrap();
    let replacement = ProjectionStore::inspect_recovery(store.checkout_root()).unwrap();
    assert_eq!(
        before.binding.marker_digest,
        replacement.binding.marker_digest
    );
    assert_eq!(
        before.binding.database_identity,
        replacement.binding.database_identity
    );
    assert_ne!(
        before.binding.family_marker_digest,
        replacement.binding.family_marker_digest
    );
    hot_journal::kill_spilled_writer(&catalog, "catalog", &f.0.join("ready"));
    let spilled = fs::read(&catalog).unwrap();
    reject_all(&handle);
    assert!(
        ProjectionStore::open_bound_recovery(store.checkout_root(), &before.binding)
            .and_then(|recovery| recovery.recover_databases())
            .is_err()
    );
    assert_unchanged_database(&fs::read(&catalog).unwrap(), &spilled);
    // No binding grants the rollback of a hot family catalog: an unreadable
    // catalog cannot establish its recovery contract.
    let error = ProjectionStore::open_bound_recovery(store.checkout_root(), &replacement.binding)
        .and_then(|recovery| recovery.recover_databases())
        .unwrap_err();
    assert!(database::readonly_rollback(&error), "{error}");
    assert_unchanged_database(&fs::read(&catalog).unwrap(), &spilled);
}

#[test]
fn matching_bound_handle_resumes_installation_using_the_accepted_private_journal() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    assert!(
        store
            .install_projection_with_faults(
                0,
                &hydration().1,
                &mut provide,
                &StopInstall(InstallPoint::JournalDurable)
            )
            .is_err()
    );
    let inspected = ProjectionStore::inspect_recovery(store.checkout_root()).unwrap();
    let handle =
        ProjectionStore::open_bound_recovery(store.checkout_root(), &inspected.binding).unwrap();
    assert_eq!(handle.resume_installation().unwrap().generation, 1);
    assert_eq!(
        fs::read(store.checkout_root().join("a.txt")).unwrap(),
        b"alpha"
    );
    store.fsck().unwrap();
}

#[test]
fn recovery_binding_has_strict_canonical_digest_and_native_identity_bounds() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let expected = ProjectionStore::inspect_recovery(store.checkout_root())
        .unwrap()
        .binding;
    for mutate in 0..4 {
        let mut bad = expected.clone();
        match mutate {
            0 => bad.marker_digest = "A".repeat(64),
            1 => bad.family_marker_digest = Some(format!("blake3:{}", "A".repeat(64))),
            2 => bad.database_identity = "x".repeat(513),
            _ => bad.checkout_identity.clear(),
        }
        assert!(ProjectionStore::open_bound_recovery(store.checkout_root(), &bad).is_err());
        assert!(
            ProjectionStore::open_bound_recovery(store.checkout_root(), &bad)
                .and_then(|recovery| recovery.recover_databases())
                .is_err()
        );
    }
    let mut json = serde_json::to_value(&expected).unwrap();
    json["unexpected"] = serde_json::Value::Bool(true);
    assert!(serde_json::from_value::<RecoveryBinding>(json).is_err());
}

#[test]
fn conversion_eligibility_reports_pending_filesystem_and_publication_without_mutation() {
    let (f, store) = super::super::capture::ready(false);
    let clean = ProjectionStore::inspect_recovery(&f.0).unwrap();
    assert!(clean.conversion_eligible);
    fs::write(f.0.join("a.txt"), b"accepted").unwrap();
    let capture = store.capture_patch(1).unwrap();
    store
        .begin_publication(capture.sequence, 1, br#"{"request":"pending"}"#)
        .unwrap();
    let db = f.0.join(".layrs/metadata/projection.sqlite3");
    let before = fs::read(&db).unwrap();
    let inspection = ProjectionStore::inspect_recovery(&f.0).unwrap();
    assert_eq!(
        inspection.recovery,
        vec![ProjectionRecoveryReason::Publication]
    );
    assert_eq!(
        inspection.conversion_blocker.as_deref(),
        Some("pending_publication")
    );
    assert!(!inspection.conversion_eligible);
    assert_unchanged_database(&fs::read(&db).unwrap(), &before);

    let (g, second) = super::super::capture::ready(false);
    fs::write(g.0.join("a.txt"), b"capture").unwrap();
    let capture = second.capture_patch(1).unwrap();
    fs::write(g.0.join("a.txt"), b"preimage").unwrap();
    let preview = second
        .preview_restore(
            1,
            &RestoreSource::Capture {
                sequence: capture.sequence,
                paths: vec![RepoPath::parse("a.txt").unwrap()],
            },
        )
        .unwrap();
    assert!(
        second
            .apply_restore_with_faults(&preview, &StopRestore)
            .is_err()
    );
    let db = g.0.join(".layrs/metadata/projection.sqlite3");
    let before = fs::read(&db).unwrap();
    let inspection = ProjectionStore::inspect_recovery(&g.0).unwrap();
    assert_eq!(
        inspection.recovery,
        vec![ProjectionRecoveryReason::FilesystemOperation]
    );
    assert_eq!(
        inspection.conversion_blocker.as_deref(),
        Some("pending_filesystem_operation")
    );
    assert!(!inspection.conversion_eligible);
    assert_unchanged_database(&fs::read(&db).unwrap(), &before);
}

#[cfg(windows)]
#[test]
fn discovery_accepts_case_alias_only_for_the_same_pinned_checkout() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "case-root", false);
    let alias = store.checkout_root().to_string_lossy().to_uppercase();
    assert_eq!(
        ProjectionStore::inspect_recovery(&alias).unwrap(),
        ProjectionStore::inspect_recovery(store.checkout_root()).unwrap()
    );
}
