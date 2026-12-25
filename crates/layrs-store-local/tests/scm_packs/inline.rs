//! Packs kept in the database.
use super::*;

fn inline_rows(root: &Path) -> i64 {
    count(root, "SELECT count(*) FROM cas_pack_inline")
}

/// One inline pack, its sequence number and its label, after one batch.
fn one_inline_pack(label: &str) -> (TestRoot, Vec<File>, Lane, i64, PathBuf) {
    let root = TestRoot::new(label);
    create(&root.0, label);
    set_inline_pack_limit(&root.0, None);
    let files = vec![file("a.txt", b"alpha bytes", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let (seq, name): (i64, String) = sql(&root.0)
        .query_row(
            "SELECT pack_seq, name FROM cas_packs WHERE stored_inline=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let label = root
        .0
        .join("metadata")
        .join(format!("layrs.sqlite3#{name}"));
    (root, files, lane, seq, label)
}

/// Small batches register their pack inline: no pack file, the image committed
/// with the registration; a batch past the limit spills to a pack file.
#[test]
fn small_batches_register_inline_packs_that_answer_like_files() {
    let big = file("big.bin", &noise(300 * 1024, 7), Recipe::Fixed);
    let root = TestRoot::new("inline");
    create(&root.0, "inline");
    set_inline_pack_limit(&root.0, None);
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    for step in 0..3 {
        let added = numbered(step);
        repository
            .apply_batch(&lane.add(&mut files, added))
            .unwrap();
    }
    // Four small batches: four inline packs, no file.
    assert_eq!(registered_packs(&root.0).len(), 4);
    assert_eq!(inline_rows(&root.0), 4);
    assert!(packs(&root.0).is_empty());
    // A batch past the limit is a pack file.
    let carried = file_objects(std::slice::from_ref(&big));
    files.push(big.clone());
    repository
        .apply_batch(&lane.capture(&files, carried))
        .unwrap();
    drop(repository);
    assert_eq!(registered_packs(&root.0).len(), 5);
    assert_eq!(inline_rows(&root.0), 4);
    assert_eq!(packs(&root.0).len(), 1);
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// A damaged block of an inline pack fails its records as corruption,
/// never absence, and fsck names the inline pack.
#[test]
fn a_damaged_inline_block_is_corruption_never_absence() {
    let root = TestRoot::new("inline-damage");
    create(&root.0, "inline-damage");
    set_inline_pack_limit(&root.0, None);
    let files = vec![file("a.txt", b"alpha bytes", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let chunk = StoreObjectId::ChunkRaw(files[0].chunks[0].id().clone());
    let store = open(&root.0).unwrap();
    let location = NativeCas::open(&store)
        .unwrap()
        .locate(&chunk)
        .unwrap()
        .unwrap();
    drop(store);
    assert!(
        matches!(location, CasLocation::Inline { .. }),
        "{location:?}"
    );
    location.flip_stored_byte().unwrap();
    let repository = NativeScmRepository::new(&root.0);
    assert!(repository.get_chunk(files[0].chunks[0].id()).is_err());
    // Metadata answers (the index is intact) still hold.
    assert!(
        repository
            .object_admitted_metadata(&chunk, lane.space.id())
            .unwrap()
    );
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::CasCorruption
                && finding.path.as_deref() == Some(location.path())
        }),
        "{:#?}",
        report.findings
    );
}

/// Inline packs consolidate into an inline pack (no file is ever written),
/// keep every admission, and a sequence number is never reused.
#[test]
fn inline_packs_consolidate_inline() {
    let root = TestRoot::new("inline-consolidation");
    create(&root.0, "inline-consolidation");
    set_inline_pack_limit(&root.0, None);
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let mut highest = 0_i64;
    for step in 0..10 {
        let added = numbered(step);
        repository
            .apply_batch(&lane.add(&mut files, added))
            .unwrap();
        let seq: i64 = count(&root.0, "SELECT max(pack_seq) FROM cas_packs");
        assert!(seq > highest, "pack_seq {seq} after {highest}");
        highest = seq;
    }
    drop(repository);
    assert!(registered_packs(&root.0).len() < 6);
    assert_eq!(inline_rows(&root.0), registered_packs(&root.0).len() as i64);
    assert!(packs(&root.0).is_empty());
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// Pack-level damage of an inline pack (its metadata, a missing image) is
/// corruption named at its database row, never a file.
#[test]
fn a_damaged_or_missing_inline_image_is_named_at_its_row() {
    for missing in [false, true] {
        let (root, files, lane, seq, label) = one_inline_pack(&format!("inline-row-{missing}"));
        let connection = sql(&root.0);
        if missing {
            connection
                .execute("DELETE FROM cas_pack_inline WHERE pack_seq=?1", [seq])
                .unwrap();
        } else {
            let mut image: Vec<u8> = connection
                .query_row(
                    "SELECT image FROM cas_pack_inline WHERE pack_seq=?1",
                    [seq],
                    |row| row.get(0),
                )
                .unwrap();
            // A byte of its metadata, before the footer.
            let at = image.len() - 72 - 3;
            image[at] ^= 0x5a;
            connection
                .execute(
                    "UPDATE cas_pack_inline SET image=?1 WHERE pack_seq=?2",
                    rusqlite::params![image, seq],
                )
                .unwrap();
        }
        drop(connection);
        let repository = NativeScmRepository::new(&root.0);
        let chunk = StoreObjectId::ChunkRaw(files[0].chunks[0].id().clone());
        assert!(repository.get_chunk(files[0].chunks[0].id()).is_err());
        assert!(
            repository
                .object_admitted_metadata(&chunk, lane.space.id())
                .is_err()
        );
        drop(repository);
        let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == FsckFindingCode::CasCorruption
                    && finding.path.as_deref() == Some(label.as_path())
            }),
            "{missing}: {:#?}",
            report.findings
        );
        assert!(
            report.findings.iter().all(|finding| finding
                .path
                .as_deref()
                .is_none_or(|path| !path.starts_with(root.0.join("objects")))),
            "{missing}: {:#?}",
            report.findings
        );
    }
}

/// A scrub reads inline images from the database now: damage done after a CAS
/// view loaded its catalog is reported.
#[test]
fn scrub_rereads_inline_images_damaged_after_the_view_loaded() {
    let (root, files, _lane, _seq, label) = one_inline_pack("inline-scrub");
    let store = open(&root.0).unwrap();
    let cas = NativeCas::open(&store).unwrap();
    assert!(cas.scrub().unwrap().is_clean());
    let location = cas
        .locate(&StoreObjectId::ChunkRaw(files[0].chunks[0].id().clone()))
        .unwrap()
        .unwrap();
    location.flip_stored_byte().unwrap();
    let report = cas.scrub().unwrap();
    assert!(!report.is_clean());
    assert!(report.issues.iter().any(|issue| issue.path == label));
}

/// Inline packs merge at eight; a merge whose image outgrows the inline
/// limit becomes a pack file.
#[test]
fn inline_packs_that_outgrow_the_limit_merge_into_a_file() {
    let root = TestRoot::new("inline-spill");
    create(&root.0, "inline-spill");
    // Each batch's pack fits, eight of them together do not.
    set_inline_pack_limit(&root.0, Some(2048));
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    for step in 0..9 {
        let added = file(&format!("f{step}.txt"), &noise(300, step), Recipe::Fixed);
        repository
            .apply_batch(&lane.add(&mut files, added))
            .unwrap();
    }
    drop(repository);
    assert_eq!(packs(&root.0).len(), 1);
    assert!(inline_rows(&root.0) < 8);
    assert_eq!(
        count(
            &root.0,
            "SELECT count(*) FROM cas_packs WHERE stored_inline=0"
        ),
        1
    );
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// Inline packs of up to 256 KiB merge once they hold 1 MiB, before eight of
/// them, and the merged pack, past 64 KiB, is a file.
#[test]
fn large_inline_packs_merge_by_size_into_a_file() {
    let root = TestRoot::new("inline-bytes");
    create(&root.0, "inline-bytes");
    set_inline_pack_limit(&root.0, None);
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    for step in 0..5 {
        let added = file(
            &format!("f{step}.bin"),
            &noise(200 * 1024, step),
            Recipe::Fixed,
        );
        repository
            .apply_batch(&lane.add(&mut files, added))
            .unwrap();
    }
    // Six inline packs, under 1 MiB together: no merge yet.
    assert_eq!(inline_rows(&root.0), 6);
    assert!(packs(&root.0).is_empty());
    let added = file("f5.bin", &noise(200 * 1024, 5), Recipe::Fixed);
    repository
        .apply_batch(&lane.add(&mut files, added))
        .unwrap();
    drop(repository);
    // Seven packs over 1 MiB: merged into one pack file.
    assert_eq!(packs(&root.0).len(), 1);
    assert_eq!(inline_rows(&root.0), 0);
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// A batch stopped after its commit, before its checked checkpoint: the
/// commit (inline image included) is recovered by the next open.
#[test]
fn an_inline_pack_committed_before_a_stop_is_recovered() {
    let root = TestRoot::new("inline-stop");
    create(&root.0, "inline-stop");
    set_inline_pack_limit(&root.0, None);
    let files = vec![file("a.txt", b"alpha bytes", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("alpha", &files);
    let mut faulty = NativeScmRepository::with_fault_injector(
        &root.0,
        Arc::new(FailAt::always(RepositoryFaultPoint::AfterCommit)),
    );
    assert!(faulty.apply_batch(&batch).is_err());
    drop(faulty);
    assert_answers(&root.0, &files, lane.space.id());
    assert_eq!(inline_rows(&root.0), 1);
    assert!(packs(&root.0).is_empty());
    assert_fsck_clean(&root.0);
}

/// An invalid declared form is an invalid registration, even when the pack file
/// it names is sound.
#[test]
fn an_invalid_declared_form_is_never_read_as_a_file() {
    let root = TestRoot::new("invalid-form");
    create(&root.0, "invalid-form");
    let files = vec![file("a.txt", b"alpha bytes", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let connection = sql(&root.0);
    connection
        .execute_batch("PRAGMA ignore_check_constraints=ON; UPDATE cas_packs SET stored_inline=2;")
        .unwrap();
    drop(connection);
    let repository = NativeScmRepository::new(&root.0);
    assert!(repository.get_chunk(files[0].chunks[0].id()).is_err());
    assert!(
        repository
            .object_admitted_metadata(
                &StoreObjectId::ChunkRaw(files[0].chunks[0].id().clone()),
                lane.space.id()
            )
            .is_err()
    );
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(!report.is_clean());
}

/// A pack file whose row is damaged to declare it inline keeps its file: orphan
/// collection keeps every registered name.
#[test]
fn a_file_pack_declared_inline_by_damage_keeps_its_file() {
    let root = TestRoot::new("form-flip");
    create(&root.0, "form-flip");
    let mut files = vec![file("a.txt", b"alpha bytes", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let pack = packs(&root.0).remove(0);
    sql(&root.0)
        .execute("UPDATE cas_packs SET stored_inline=1", [])
        .unwrap();
    // The next write opens the CAS writer (orphan collection runs), whether
    // or not the damaged pack lets the batch through.
    let added = file("b.txt", b"beta bytes", Recipe::Fixed);
    let carried = file_objects(std::slice::from_ref(&added));
    files.push(added);
    let _ = NativeScmRepository::new(&root.0).apply_batch(&lane.capture(&files, carried));
    assert!(pack.is_file(), "{pack:?} was removed");
    assert!(
        NativeScmRepository::new(&root.0)
            .get_chunk(files[0].chunks[0].id())
            .is_err()
    );
}

/// An inline image past the limit (its CHECK bypassed) is damage to its pack,
/// found from its length without reading it.
#[test]
fn an_oversized_inline_image_is_damage_without_being_read() {
    let (root, files, _lane, seq, label) = one_inline_pack("inline-oversized");
    sql(&root.0)
        .execute_batch(&format!(
            "PRAGMA ignore_check_constraints=ON; \
             UPDATE cas_pack_inline SET image=zeroblob(2097152) WHERE pack_seq={seq};"
        ))
        .unwrap();
    assert!(
        NativeScmRepository::new(&root.0)
            .get_chunk(files[0].chunks[0].id())
            .is_err()
    );
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::CasCorruption
                && finding.path.as_deref() == Some(label.as_path())
        }),
        "{:#?}",
        report.findings
    );
}
