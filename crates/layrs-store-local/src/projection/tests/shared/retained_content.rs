//! What a member keeps, for how long, and the bounds of its preparations.
use super::*;

#[test]
fn small_preparation_charges_actual_bytes_and_quota_failure_resumes() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    family.set_quota(SharedQuota { bytes: 128 * 1024 }).unwrap();
    store
        .prepare_offline_at_generation(0, &request(&store, "a.txt"), &mut |_, _, out| {
            out.write_all(b"alpha")
        })
        .unwrap();
    let mut observed = store.state().unwrap().snapshot;
    let large = vec![5u8; 192 * 1024];
    observed
        .entries
        .iter_mut()
        .find(|e| e.path.as_str() == "nested/b.txt")
        .unwrap()
        .target = Some(TreeEntryTarget::file(FileId::from_bytes(&large)));
    let version = store
        .record_version_observation_at_generation(0, &observed, &ProjectionSelection::All)
        .unwrap();
    let req = AvailabilityRequest {
        version,
        other: None,
        paths: vec![RepoPath::parse("nested/b.txt").unwrap()],
        operation: OfflineOperation::Read,
    };
    let prep = store.begin_preparation_at_generation(0, &req).unwrap();
    let before = family.usage().unwrap();
    assert!(
        store
            .resume_preparation_at_generation(0, &prep.id, &mut |_, _, out| out.write_all(&large))
            .unwrap_err()
            .to_string()
            .contains("partial_store_quota")
    );
    let after = family.usage().unwrap();
    assert_eq!(after.content_bytes, before.content_bytes);
    assert!(after.content_bytes + after.reserved_bytes <= after.limit_bytes);
    assert_eq!(
        store
            .preparations()
            .unwrap()
            .iter()
            .find(|p| p.id == prep.id)
            .unwrap()
            .status,
        "acquiring"
    );
    family
        .set_quota(SharedQuota { bytes: 1024 * 1024 })
        .unwrap();
    store
        .resume_preparation_at_generation(0, &prep.id, &mut |_, _, out| out.write_all(&large))
        .unwrap();
    assert!(store.availability(&req).unwrap().prepared);
}

#[test]
fn failed_multi_file_preparation_keeps_successful_progress_pinned() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let mut req = request(&store, "a.txt");
    req.paths.push(RepoPath::parse("nested/b.txt").unwrap());
    let p = store.begin_preparation_at_generation(0, &req).unwrap();
    assert!(
        store
            .resume_preparation_at_generation(0, &p.id, &mut |_, path, out| if path.as_str()
                == "a.txt"
            {
                out.write_all(b"alpha")
            } else {
                Err(io::Error::other("transport failed"))
            })
            .is_err()
    );
    family.evict_unretained().unwrap();
    store
        .resume_preparation_at_generation(0, &p.id, &mut |_, path, out| {
            assert_eq!(path.as_str(), "nested/b.txt");
            out.write_all(b"beta")
        })
        .unwrap();
    assert!(store.availability(&req).unwrap().prepared);
}

#[test]
fn more_than_1024_preparation_cycles_keep_history_bounded_and_exact_active_lookup_available() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let req = request(&store, "a.txt");
    let active = store.begin_preparation_at_generation(0, &req).unwrap();
    let first = store.begin_preparation_at_generation(0, &req).unwrap();
    store.release_preparation(&first.id).unwrap();
    for _ in 0..1025 {
        let p = store.begin_preparation_at_generation(0, &req).unwrap();
        store.release_preparation(&p.id).unwrap();
    }
    assert!(store.preparation(&first.id).unwrap().is_none());
    assert_eq!(store.preparation(&active.id).unwrap(), Some(active.clone()));
    let rows = store.preparations().unwrap();
    assert_eq!(rows.iter().filter(|p| p.status == "released").count(), 64);
    assert_eq!(rows.iter().filter(|p| p.status != "released").count(), 1);
    {
        let access = format::access(&store, SessionMode::Shared).unwrap();
        let count: u64 = access
            .connection
            .query_row("SELECT COUNT(*) FROM projection_preparations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 65);
    }
    store
        .resume_preparation_at_generation(0, &active.id, &mut |_, _, out| out.write_all(b"alpha"))
        .unwrap();
    store.release_preparation(&active.id).unwrap();
    assert_eq!(family.usage().unwrap().reserved_bytes, 0);
    family.evict_unretained().unwrap();
    store.fsck().unwrap();
}

#[test]
fn a_preparation_beyond_the_active_limit_is_refused_before_any_reservation() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", false);
    let req = request(&store, "a.txt");
    {
        let mut access = format::access(&store, SessionMode::Exclusive).unwrap();
        let tx = access.connection.transaction().unwrap();
        for n in 0..1024 {
            let p = OfflinePreparation {
                id: format!("active-{n:04}"),
                request: req.clone(),
                status: "acquiring".into(),
            };
            tx.execute(
                "INSERT INTO projection_preparations VALUES(?1,?2,'acquiring',NULL,?3)",
                rusqlite::params![
                    p.id,
                    layrs_core::scm::canonical_json(&p).unwrap(),
                    format!("reservation-{n}")
                ],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }
    assert_eq!(store.preparations().unwrap().len(), 1024);
    assert_eq!(
        store.preparation("active-0000").unwrap().unwrap().id,
        "active-0000"
    );
    let usage = family.usage().unwrap();
    assert!(
        store
            .begin_preparation_at_generation(0, &req)
            .unwrap_err()
            .to_string()
            .contains("active preparation limit")
    );
    assert_eq!(family.usage().unwrap(), usage);
    store.release_preparation("active-0000").unwrap();
    store.begin_preparation_at_generation(0, &req).unwrap();
}

fn change_b(store: &ProjectionStore) {
    let mut next = store.state().unwrap().snapshot;
    let id = format!("blake3:{}", "8".repeat(64));
    next.base_step_id = StepId::parse(&id).unwrap();
    next.base_root_tree_id = TreeId::parse(&id).unwrap();
    next.entries
        .iter_mut()
        .find(|e| e.path.as_str() == "nested/b.txt")
        .unwrap()
        .target = Some(TreeEntryTarget::file(FileId::from_bytes(b"new beta")));
    store
        .refresh_projection(1, &next, &mut |path, out| {
            assert_eq!(path, "nested/b.txt");
            out.write_all(b"new beta")
        })
        .unwrap();
}

#[test]
fn retired_generation_releases_old_b_preserving_exact_active_subset_and_pin() {
    for pinned in [false, true] {
        let f = Fixture::new();
        let family = family(&f);
        let store = member(&f, &family, "a", true);
        let old = request(&store, "nested/b.txt");
        let pin = if pinned {
            Some(
                store
                    .prepare_offline_at_generation(1, &old, &mut |_, _, _| {
                        panic!("already retained")
                    })
                    .unwrap(),
            )
        } else {
            None
        };
        change_b(&store);
        assert!(store.release_generation_retention(1).unwrap() > 0);
        family.evict_unretained().unwrap();
        for (path, expected) in [
            ("a.txt", b"alpha".as_slice()),
            ("nested/b.txt", b"new beta".as_slice()),
        ] {
            let mut out = Vec::new();
            store
                .read_version_file(
                    &store.current_version().unwrap(),
                    &RepoPath::parse(path).unwrap(),
                    &mut out,
                )
                .unwrap();
            assert_eq!(out, expected);
        }
        assert_eq!(store.availability(&old).unwrap().available, pinned);
        if let Some(pin) = pin {
            store.release_preparation(&pin.id).unwrap();
            family.evict_unretained().unwrap();
            assert!(!store.availability(&old).unwrap().available);
        }
        store.fsck().unwrap();
    }
}

#[test]
fn ready_deleted_checkout_preserves_accepted_capture_without_blocking_family_gc() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    fs::write(
        store.checkout_root().join("a.txt"),
        b"accepted capture survives",
    )
    .unwrap();
    let capture = store.capture_patch(1).unwrap();
    let other = member(&f, &family, "other", false);
    let mut observed = other.state().unwrap().snapshot;
    observed.entries[0].target = Some(TreeEntryTarget::file(FileId::from_bytes(b"temporary")));
    let version = other
        .record_version_observation_at_generation(0, &observed, &ProjectionSelection::All)
        .unwrap();
    let mut req = request(&other, "a.txt");
    req.version = version;
    let p = other
        .prepare_offline_at_generation(0, &req, &mut |_, _, out| out.write_all(b"temporary"))
        .unwrap();
    other.release_preparation(&p.id).unwrap();
    fs::remove_dir_all(store.checkout_root()).unwrap();
    assert!(family.evict_unretained().unwrap() > 0);
    assert!(family.abandon_conversion(store.checkout_root()).is_err());
    let lease = family.lease(SessionMode::Shared).unwrap();
    let m = lease
        .manifest_for(&capture.changes[0].replacement.as_ref().unwrap().file_id)
        .unwrap()
        .unwrap();
    let mut out = Vec::new();
    lease.stream(&m, &mut out).unwrap();
    assert_eq!(out, b"accepted capture survives");
}

#[test]
fn a_captured_chunk_is_read_and_verified_without_the_others() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    let (first, second) = (
        vec![1u8; CAPTURE_CHUNK_BYTES],
        vec![2u8; CAPTURE_CHUNK_BYTES],
    );
    let path = RepoPath::parse("a.txt").unwrap();
    fs::write(
        store.checkout_root().join("a.txt"),
        [&first[..], &second].concat(),
    )
    .unwrap();
    let capture = store.capture_patch(1).unwrap();
    let verified = store.verify_captured_file(capture.sequence, &path).unwrap();
    let lost = verified.manifest().chunks()[1].chunk_id().as_str();
    let lost = lost.strip_prefix("blake3:").unwrap();
    fs::remove_file(family.root().join("objects/chunks").join(lost)).unwrap();
    let mut out = Vec::new();
    store
        .read_verified_captured_chunk(&verified, 0, &mut out)
        .unwrap();
    assert!(out == first);
    let missing = store.read_verified_captured_chunk(&verified, 1, &mut out);
    assert!(missing.is_err());
}
