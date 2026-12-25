//! A member whose creation was interrupted is abandoned without losing a file.
use super::*;

struct StopCreation(CreationPoint);

impl CreationFaults for StopCreation {
    fn check(&self, point: CreationPoint) -> io::Result<()> {
        if point == self.0 {
            Err(io::Error::other("creation interrupted"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn missing_marker_bootstrap_abandon_preserves_data_and_unblocks_other_worktree_gc() {
    for deleted in [false, true] {
        let f = Fixture::new();
        let family = family(&f);
        let other = member(&f, &family, "other", false);
        let p = other
            .prepare_offline_at_generation(0, &request(&other, "a.txt"), &mut |_, _, out| {
                out.write_all(b"alpha")
            })
            .unwrap();
        other.release_preparation(&p.id).unwrap();
        let root = f.0.join("bootstrap");
        fs::create_dir(&root).unwrap();
        let id = WorktreeId::parse("worktree:bootstrap").unwrap();
        assert!(
            family
                .create_worktree_with_faults(
                    &root,
                    id.clone(),
                    hydration().0,
                    ProjectionSelection::All,
                    &StopCreation(CreationPoint::DatabaseDurable)
                )
                .is_err()
        );
        assert!(!root.join(".layrs/FORMAT").exists());
        let db = family.member_metadata(&id).join("projection.sqlite3");
        let original = fs::read(&db).unwrap();
        assert!(family.evict_unretained().is_err());
        if deleted {
            fs::remove_dir_all(&root).unwrap();
        } else {
            fs::write(root.join("user.txt"), b"keep physical data").unwrap();
        }
        family.abandon_initializing(&id).unwrap();
        assert_unchanged_database(&fs::read(&db).unwrap(), &original);
        if !deleted {
            assert_eq!(
                fs::read(root.join("user.txt")).unwrap(),
                b"keep physical data"
            );
        }
        assert!(family.evict_unretained().unwrap() > 0);
    }
}

#[test]
fn unreadable_initializing_private_identity_remains_registered() {
    let f = Fixture::new();
    let family = family(&f);
    let root = f.0.join("bootstrap");
    fs::create_dir(&root).unwrap();
    let id = WorktreeId::parse("worktree:bootstrap").unwrap();
    assert!(
        family
            .create_worktree_with_faults(
                &root,
                id.clone(),
                hydration().0,
                ProjectionSelection::All,
                &StopCreation(CreationPoint::DatabaseDurable)
            )
            .is_err()
    );
    let db = family.member_metadata(&id).join("projection.sqlite3");
    let backup = fs::read(&db).unwrap();
    fs::write(&db, b"damaged identity").unwrap();
    assert!(family.abandon_initializing(&id).is_err());
    assert!(family.evict_unretained().is_err());
    fs::write(&db, backup).unwrap();
    family.abandon_initializing(&id).unwrap();
}
