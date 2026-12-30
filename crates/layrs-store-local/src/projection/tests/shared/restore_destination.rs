//! A reviewed restore applies only to the checkout it was reviewed for.
use super::*;

fn reviewed_digest(preview: &mut RestorePreview) {
    preview.digest.clear();
    let mut h = blake3::Hasher::new();
    h.update(b"layrs-projection-restore-preview-v1\0");
    h.update(&layrs_core::scm::canonical_json(preview).unwrap());
    preview.digest = format!("blake3:{}", h.finalize());
}

#[test]
fn remote_restore_review_is_bound_to_destination_and_native_checkout_even_on_replay() {
    let f = Fixture::new();
    let family = family(&f);
    let a = member(&f, &family, "a", true);
    let b = member(&f, &family, "b", true);
    let state = a.state().unwrap();
    assert_eq!(state, b.state().unwrap());
    let remote = a
        .record_version_observation_at_generation(1, &state.snapshot, &ProjectionSelection::All)
        .unwrap();
    assert!(matches!(&remote, ProjectionVersion::Remote { .. }));
    assert_eq!(
        remote,
        b.record_version_observation_at_generation(1, &state.snapshot, &ProjectionSelection::All)
            .unwrap()
    );
    for store in [&a, &b] {
        fs::write(store.checkout_root().join("a.txt"), b"same current bytes").unwrap();
    }
    let preview = a
        .preview_restore(
            1,
            &RestoreSource::Version {
                version: remote,
                paths: vec![RepoPath::parse("a.txt").unwrap()],
            },
        )
        .unwrap();
    let usage = family.usage().unwrap();
    assert!(
        b.apply_restore(&preview)
            .unwrap_err()
            .to_string()
            .contains("destination")
    );
    let mut native_mismatch = preview.clone();
    native_mismatch.destination.identity = b.identity().clone();
    reviewed_digest(&mut native_mismatch);
    assert!(
        b.apply_restore(&native_mismatch)
            .unwrap_err()
            .to_string()
            .contains("destination")
    );
    assert_eq!(family.usage().unwrap(), usage);
    let receipt = a.apply_restore(&preview).unwrap();
    assert_eq!(a.apply_restore(&preview).unwrap(), receipt);
    assert!(
        b.apply_restore(&preview)
            .unwrap_err()
            .to_string()
            .contains("destination")
    );
    assert_eq!(
        fs::read(b.checkout_root().join("a.txt")).unwrap(),
        b"same current bytes"
    );
    assert!(b.captured_patch(1).is_err());
}

#[test]
fn imported_restore_history_keeps_source_binding_and_inverse_uses_new_destination() {
    let f = Fixture::new();
    let family = family(&f);
    let source_root = f.0.join("source");
    fs::create_dir(&source_root).unwrap();
    let (before, after) = hydration();
    let source = ProjectionStore::create_selected(
        &source_root,
        identity(),
        before,
        ProjectionSelection::All,
    )
    .unwrap();
    source.install_projection(0, &after, &mut provide).unwrap();
    fs::write(source_root.join("a.txt"), b"captured target").unwrap();
    let capture = source.capture_patch(1).unwrap();
    fs::write(source_root.join("a.txt"), b"retained preimage").unwrap();
    let preview = source
        .preview_restore(
            1,
            &RestoreSource::Capture {
                sequence: capture.sequence,
                paths: vec![RepoPath::parse("a.txt").unwrap()],
            },
        )
        .unwrap();
    let receipt = source.apply_restore(&preview).unwrap();
    let source_db = source_root.join(".layrs/metadata/projection.sqlite3");
    let source_bytes = fs::read(&source_db).unwrap();
    let destination = f.0.join("destination");
    fs::create_dir(&destination).unwrap();
    let (converted, _) = source
        .convert_into_family(
            &family,
            &destination,
            WorktreeId::parse("worktree:converted").unwrap(),
        )
        .unwrap();
    assert_eq!(converted.fsck().unwrap().restore_operations, 1);
    assert!(
        converted
            .apply_restore(&preview)
            .unwrap_err()
            .to_string()
            .contains("destination")
    );
    let inverse = converted
        .preview_restore(
            1,
            &RestoreSource::Inverse {
                operation_id: receipt.operation_id,
            },
        )
        .unwrap();
    assert_eq!(&inverse.destination.identity, converted.identity());
    converted.apply_restore(&inverse).unwrap();
    assert_eq!(
        fs::read(destination.join("a.txt")).unwrap(),
        b"retained preimage"
    );
    assert_unchanged_database(&fs::read(source_db).unwrap(), &source_bytes);
}

#[test]
fn an_interrupted_restore_of_a_member_resumes_and_its_inverse_returns_the_first_bytes() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "a", true);
    let file = store.checkout_root().join("a.txt");
    fs::write(&file, b"before the restore").unwrap();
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
            .apply_restore_with_faults(&preview, &StopRestore)
            .is_err()
    );
    let receipt = recovery(store.checkout_root())
        .and_then(|recovery| recovery.resume_restore())
        .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"alpha");
    let inverse = store
        .preview_restore(
            1,
            &RestoreSource::Inverse {
                operation_id: receipt.operation_id,
            },
        )
        .unwrap();
    store.apply_restore(&inverse).unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"before the restore");
    store.fsck().unwrap();
}
