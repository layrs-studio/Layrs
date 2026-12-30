//! A refused or interrupted operation gives its reservation back, and leaves the
//! checkout usable.
use super::*;

#[test]
fn namespace_limit_fails_before_reserving_and_changed_capture_remains_possible() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    let state = store.state().unwrap();
    // As many changes as one capture carries.
    let paths: Vec<_> = (0..1024)
        .map(|n| RepoPath::parse(format!("new-{n:04}")).unwrap())
        .collect();
    let state = store
        .observe_absent_paths(state.generation, &state.digest, &paths)
        .unwrap();
    let destination = RepoPath::parse("new.txt").unwrap();
    let state = store
        .observe_absent_paths(
            state.generation,
            &state.digest,
            std::slice::from_ref(&destination),
        )
        .unwrap();
    let root = store.checkout_root();
    for path in &paths {
        fs::write(root.join(path.as_str()), b"new").unwrap();
    }
    let preview = store
        .preview_namespace(state.generation, &NamespaceMutation::Create { destination })
        .unwrap();
    let error = store.apply_namespace(&preview, Some(b"")).unwrap_err();
    assert!(error.to_string().contains("capture budget"), "{error}");
    assert_eq!(family.usage().unwrap().reserved_bytes, 0);
    assert!(!root.join("new.txt").exists());
    for path in &paths {
        assert_eq!(fs::read(root.join(path.as_str())).unwrap(), b"new");
        fs::remove_file(root.join(path.as_str())).unwrap();
    }
    fs::write(root.join("a.txt"), b"changed after refusal").unwrap();
    store.capture_patch(state.generation).unwrap();
    store.fsck().unwrap();
}

struct EditDuringRestore(PathBuf);

impl RestoreFaults for EditDuringRestore {
    fn check(&self, point: RestorePoint) -> io::Result<()> {
        if point == RestorePoint::Staged {
            fs::write(&self.0, b"new edit during staging")?;
        }
        Ok(())
    }
}

#[test]
fn stale_restore_can_cancel_exact_staging_then_capture_changed_checkout() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    let path = store.checkout_root().join("a.txt");
    fs::write(&path, b"restore preimage").unwrap();
    let preview = store
        .preview_restore(
            1,
            &RestoreSource::Version {
                version: store.current_version().unwrap(),
                paths: vec![RepoPath::parse("a.txt").unwrap()],
            },
        )
        .unwrap();
    assert!(
        store
            .apply_restore_with_faults(&preview, &EditDuringRestore(path.clone()))
            .unwrap_err()
            .to_string()
            .contains("checkout changed")
    );
    assert!(family.usage().unwrap().reserved_bytes > 0);
    recovery(store.checkout_root())
        .and_then(|recovery| recovery.cancel_shared_reservation())
        .unwrap();
    assert_eq!(family.usage().unwrap().reserved_bytes, 0);
    assert_eq!(fs::read(&path).unwrap(), b"new edit during staging");
    assert_eq!(
        fs::read_dir(store.checkout_root().join(".layrs/projection-quarantine"))
            .unwrap()
            .count(),
        0
    );
    store.capture_patch(1).unwrap();
    store.fsck().unwrap();
}

#[test]
fn recovery_opener_keeps_pending_journal_and_cancel_cannot_drop_accepted_install() {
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
    assert!(ProjectionStore::open(store.checkout_root()).is_err());
    let db = family
        .member_metadata(&store.identity().worktree_id)
        .join("projection.sqlite3");
    let before = fs::read(&db).unwrap();
    let recovered = ProjectionStore::open_for_recovery(store.checkout_root()).unwrap();
    assert_eq!(recovered.identity(), store.identity());
    assert_unchanged_database(&fs::read(&db).unwrap(), &before);
    assert!(recovered.state().is_err());
    assert!(
        recovery(recovered.checkout_root())
            .and_then(|recovery| recovery.cancel_shared_reservation())
            .is_err()
    );
    recovery(store.checkout_root())
        .and_then(|recovery| recovery.resume_installation())
        .unwrap();
    assert_eq!(
        fs::read(store.checkout_root().join("a.txt")).unwrap(),
        b"alpha"
    );
}

#[test]
fn capture_availability_matches_changed_only_write_eligibility() {
    let f = Fixture::new();
    let family = family(&f);
    let root = f.0.join("a");
    fs::create_dir(&root).unwrap();
    let (mut before, mut after) = hydration();
    for snapshot in [&mut before, &mut after] {
        snapshot
            .entries
            .iter_mut()
            .find(|e| e.path.as_str() == "nested/b.txt")
            .unwrap()
            .writable = false;
    }
    let store = family
        .create_worktree(
            &root,
            WorktreeId::parse("worktree:a").unwrap(),
            before,
            ProjectionSelection::All,
        )
        .unwrap();
    store.install_projection(0, &after, &mut provide).unwrap();
    fs::write(root.join("a.txt"), b"edited writable").unwrap();
    let mut req = request(&store, "a.txt");
    req.operation = OfflineOperation::Capture;
    assert!(store.availability(&req).unwrap().available);
    store.capture_patch(1).unwrap();
    for replacement in [Some(b"edited read only".as_slice()), None] {
        if let Some(bytes) = replacement {
            fs::write(root.join("nested/b.txt"), bytes).unwrap();
        } else {
            fs::remove_file(root.join("nested/b.txt")).unwrap();
        }
        assert!(!store.availability(&req).unwrap().available);
        assert!(store.capture_patch(1).is_err());
        assert_eq!(
            fs::read(root.join("nested/b.txt")).ok(),
            replacement.map(|b| b.to_vec())
        );
    }
}
