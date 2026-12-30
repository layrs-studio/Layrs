//! Damaged and lost packs: an error or an exact answer, never a false absence.
use super::*;

#[test]
fn a_damaged_block_fails_only_its_records_and_fsck_names_them() {
    let root = TestRoot::new("block");
    create(&root.0, "block");
    // Two blocks: the first holds small records, the second a 20 KiB one.
    let small = file("small.txt", b"small record", Recipe::Fixed);
    let big = file("big.txt", &vec![b'q'; 20 * 1024], Recipe::Fixed);
    let (_lane, batch) = Lane::begin("block", &[small.clone(), big.clone()]);
    apply(&root.0, &batch);
    // Damage the stored bytes of the small record's block, wherever the
    // batch placed it (objects are written concurrently: the large one may
    // come first).
    flip_located(
        &root.0,
        &StoreObjectId::ChunkRaw(small.chunks[0].id().clone()),
    );
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let damaged = reader.get_chunk(small.chunks[0].id()).unwrap_err();
    assert!(
        matches!(damaged, StoreError::Corruption { .. }),
        "{damaged:?}"
    );
    // The other block still reads; metadata answers stay index answers.
    let big_read = reader.get_chunk(big.chunks[0].id());
    let small_present = reader.chunk_present_metadata(small.chunks[0].id()).unwrap();
    assert!(small_present);
    drop(reader);
    drop(store);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    let named: Vec<&str> = report
        .findings
        .iter()
        .filter(|finding| finding.code == FsckFindingCode::CasCorruption)
        .map(|finding| finding.message.as_str())
        .collect();
    assert!(
        named
            .iter()
            .any(|message| message.contains(&small.manifest.file_id().to_string()[7..])),
        "{named:?}"
    );
    // Records of the undamaged block are not reported.
    if big_read.is_ok() {
        assert!(
            !named
                .iter()
                .any(|message| message.contains(&big.chunks[0].id().to_string()))
        );
    }
}

#[test]
fn a_corrupt_file_record_fails_its_chunk_but_not_its_metadata() {
    let root = TestRoot::new("record");
    create(&root.0, "record");
    let files = vec![file("a.txt", b"file record bytes", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("record", &files);
    apply(&root.0, &batch);
    let pack = packs(&root.0).remove(0);
    flip(&pack, 12 + 5 + 1);
    let repository = NativeScmRepository::new(&root.0);
    let error = repository.get_chunk(files[0].chunks[0].id()).unwrap_err();
    assert!(matches!(error, StoreError::Corruption { .. }), "{error:?}");
    // The manifest is rebuilt from the index and verified against its id.
    assert_eq!(
        repository
            .get_file_manifest(files[0].manifest.id())
            .unwrap()
            .as_ref(),
        Some(&files[0].manifest)
    );
    assert!(
        repository
            .file_availability(files[0].manifest.file_id())
            .is_err()
    );
}

/// A batch carrying a Step whose stored copy is damaged stores a sound one:
/// the carried Step answers for it.
#[test]
fn a_carried_step_replaces_its_damaged_copy() {
    let root = TestRoot::new("damaged-step");
    create(&root.0, "damaged-step");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_alpha, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let step = Step::new(vec![], tree_of(&files).id().clone()).unwrap();
    flip_located(&root.0, &StoreObjectId::Step(step.id().clone()));
    // Another Space starts from the same content: the same Step.
    let (_beta, batch) = Lane::begin("beta", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    assert_eq!(repository.get_step(step.id()).unwrap(), Some(step));
}

#[test]
fn damaged_metadata_or_a_digest_mismatch_is_corruption_never_absence() {
    let root = TestRoot::new("digest");
    create(&root.0, "digest");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("digest", &files);
    apply(&root.0, &batch);
    // Registered digest differs from the pack's metadata digest.
    sql(&root.0)
        .execute("UPDATE cas_packs SET index_digest = zeroblob(32)", [])
        .unwrap();
    let repository = NativeScmRepository::new(&root.0);
    let absent = Chunk::new(b"absent".to_vec()).unwrap();
    for result in [
        repository.chunk_present_metadata(absent.id()),
        repository.chunk_present_metadata(files[0].chunks[0].id()),
        repository.object_admitted_metadata(
            &StoreObjectId::ChunkRaw(files[0].chunks[0].id().clone()),
            lane.space.id(),
        ),
    ] {
        let error = result.unwrap_err();
        assert!(matches!(error, StoreError::Corruption { .. }), "{error:?}");
    }
    // A damaged catalog proves no File closed from its bitmaps: the exact path,
    // which reports the damage, decides instead.
    {
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let closed =
            reader.files_durably_closed_metadata([files[0].manifest.file_id()], lane.space.id());
        assert!(closed.map_or(true, |closed| closed.is_empty()));
    }
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == FsckFindingCode::CasCorruption)
    );
    // The unreadable pack is reported once, before anything else about the
    // objects it holds; Tree, Step and View rows whose only copy it holds are
    // unknowable, not missing, and neither their edges nor Tree and admission
    // closure are judged on a catalog that cannot answer absence.
    let corruption: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.code == FsckFindingCode::CasCorruption)
        .collect();
    assert_eq!(corruption.len(), 1, "{:#?}", report.findings);
    assert_eq!(
        corruption[0].path.as_deref(),
        Some(packs(&root.0)[0].as_path())
    );
    assert!(
        !report.findings.iter().any(|finding| matches!(
            finding.code,
            FsckFindingCode::TreeClosureBroken | FsckFindingCode::AdmissionClosureBroken
        )),
        "{:#?}",
        report.findings
    );
}

/// Every registered pack has its keys row: beside an unreadable pack, a key its
/// row excludes is answered exactly (absent, or present elsewhere, a File
/// proven closed by its bits), a key it may hold is still an error, and a row
/// that does not check excludes nothing.
#[test]
fn keys_rows_answer_exactly_beside_a_lost_pack() {
    let root = TestRoot::new("keys");
    create(&root.0, "keys");
    let kept = vec![file("kept.txt", b"kept bytes", Recipe::Whole)];
    let (mut lane, batch) = Lane::begin("keys", &kept);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let lost = vec![file("lost.txt", b"lost bytes", Recipe::Fixed)];
    repository
        .apply_batch(&lane.capture(&lost, file_objects(&lost)))
        .unwrap();
    drop(repository);
    assert_eq!(
        count(&root.0, "SELECT count(*) FROM cas_pack_keys"),
        count(&root.0, "SELECT count(*) FROM cas_packs")
    );
    // The second registered pack (names are random: by registration).
    let second = registered_packs(&root.0).pop().unwrap();
    fs::remove_file(root.0.join("objects/packs").join(second)).unwrap();
    forget_loaded_packs();
    let absent = Chunk::new(b"never stored".to_vec()).unwrap();
    let repository = NativeScmRepository::new(&root.0);
    assert!(!repository.chunk_present_metadata(absent.id()).unwrap());
    assert!(
        repository
            .chunk_present_metadata(kept[0].chunks[0].id())
            .unwrap()
    );
    let error = repository
        .chunk_present_metadata(lost[0].chunks[0].id())
        .unwrap_err();
    assert!(matches!(error, StoreError::Corruption { .. }), "{error:?}");
    {
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let closed = reader
            .files_durably_closed_metadata(
                [kept[0].manifest.file_id(), lost[0].manifest.file_id()],
                lane.space.id(),
            )
            .unwrap();
        assert_eq!(
            closed.into_iter().collect::<Vec<_>>(),
            vec![kept[0].manifest.file_id().clone()]
        );
    }
    // A keys row that does not check excludes nothing, and fsck says so.
    sql(&root.0)
        .execute("UPDATE cas_pack_keys SET checksum = zeroblob(16)", [])
        .unwrap();
    forget_loaded_packs();
    let repository = NativeScmRepository::new(&root.0);
    let error = repository.chunk_present_metadata(absent.id()).unwrap_err();
    assert!(matches!(error, StoreError::Corruption { .. }), "{error:?}");
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::CasPackKeysMismatch
                && finding.message.contains("no usable keys row")
        }),
        "{:#?}",
        report.findings
    );
}

/// Beside a lost pack, nothing answers for a record whose only copy was
/// there: a reader cannot tell it present (an error, never a guess) and a
/// writer does not count it.
#[test]
fn a_record_of_a_lost_pack_is_an_error_to_a_reader_and_absent_to_a_writer() {
    let root = TestRoot::new("lost-rows");
    create(&root.0, "lost-rows");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("lost-rows", &files);
    let first_tree = tree_of(&files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let more = vec![files[0].clone(), file("b.txt", b"beta", Recipe::Fixed)];
    let carried = file_objects(&more[1..]);
    repository
        .apply_batch(&lane.capture(&more, carried))
        .unwrap();
    drop(repository);
    lose_pack(&root.0, 0);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert!(reader.tree_present_metadata(first_tree.id()).is_err());
    let writer = NativeScmReader::new(&store)
        .unwrap()
        .with_positive_evidence();
    assert!(!writer.tree_present_metadata(first_tree.id()).unwrap());
    drop(writer);
    drop(reader);
    drop(store);
    // fsck names the lost pack, and reports nothing it only cannot know.
    assert_only_one_damage(&root.0);
}

/// Beside a lost pack, a writer's evidence must be readable: a File whose
/// explicit manifest is readable but one of whose chunks was only in the lost
/// pack is not proven closed, and an admitted Tree whose only copy was there is
/// neither present nor admitted to a writer (to a reader its rows still
/// answer). fsck names the lost pack once.
#[test]
fn beside_a_lost_pack_a_writer_needs_readable_evidence() {
    let root = TestRoot::new("evidence");
    create(&root.0, "evidence");
    let half = 512 * 1024;
    let shared = vec![0xa_u8; half];
    let first = file(
        "first.bin",
        &[shared.clone(), vec![0xb; half]].concat(),
        Recipe::Half,
    );
    let second = file(
        "second.bin",
        &[shared, vec![0xc; half]].concat(),
        Recipe::Half,
    );
    let (mut lane, batch) = Lane::begin("evidence", std::slice::from_ref(&first));
    let first_tree = tree_of(std::slice::from_ref(&first));
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // The second File's manifest goes to the second pack; their shared
    // chunk stays in the first.
    let both = vec![first.clone(), second.clone()];
    repository
        .apply_batch(&lane.capture(&both, file_objects(std::slice::from_ref(&second))))
        .unwrap();
    drop(repository);
    lose_pack(&root.0, 0);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert!(
        reader
            .files_durably_closed_metadata([second.manifest.file_id()], lane.space.id())
            .unwrap()
            .is_empty()
    );
    let tree = StoreObjectId::Tree(first_tree.id().clone());
    assert!(reader.tree_present_metadata(first_tree.id()).is_err());
    assert!(
        reader
            .object_admitted_metadata(&tree, lane.space.id())
            .is_err()
    );
    let writer = NativeScmReader::new(&store)
        .unwrap()
        .with_positive_evidence();
    assert!(!writer.tree_present_metadata(first_tree.id()).unwrap());
    assert!(
        !writer
            .object_admitted_metadata(&tree, lane.space.id())
            .unwrap()
    );
    assert!(!writer.durable_admission_proves_closure().unwrap());
    drop(writer);
    drop(reader);
    drop(store);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    let corruption = report
        .findings
        .iter()
        .filter(|finding| finding.code == FsckFindingCode::CasCorruption)
        .count();
    assert_eq!(corruption, 1, "{:#?}", report.findings);
    // A Tree naming the second File is refused while its shared chunk is
    // only in the lost pack, and accepted once the batch carries it.
    let tree = tree_of(std::slice::from_ref(&second));
    let admit =
        |objects, label: &str| admitting(&format!("evidence-{label}"), lane.space.id(), objects);
    let mut repository = NativeScmRepository::new(&root.0);
    let refused = repository
        .apply_batch(&admit(vec![CanonicalObject::Tree(tree.clone())], "tree"))
        .unwrap_err();
    assert!(
        refused.to_string().contains("admission rejected"),
        "{refused}"
    );
    repository
        .apply_batch(&admit(
            vec![
                CanonicalObject::ChunkRaw(second.chunks[0].clone()),
                CanonicalObject::Tree(tree),
            ],
            "tree-again",
        ))
        .unwrap();
}

/// Beside a lost content-only pack, a durably admitted Tree whose File was only
/// there no longer proves its closure: admitting a Tree that contains it is
/// refused, and accepted once the batch carries the File again.
#[test]
fn a_durable_tree_does_not_prove_content_lost_with_its_pack() {
    let root = TestRoot::new("induction");
    create(&root.0, "induction");
    let lost = file("lost.txt", b"content only in the lost pack", Recipe::Whole);
    let (lane, batch) = Lane::begin("induction", &[]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let admit =
        |objects, label: &str| admitting(&format!("induction-{label}"), lane.space.id(), objects);
    // The File alone (a content-only pack), then a Tree naming it.
    repository
        .apply_batch(&admit(file_objects(std::slice::from_ref(&lost)), "content"))
        .unwrap();
    let inner = tree_of(std::slice::from_ref(&lost));
    repository
        .apply_batch(&admit(vec![CanonicalObject::Tree(inner.clone())], "inner"))
        .unwrap();
    drop(repository);
    lose_pack(&root.0, 1);
    let outer = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("dir").unwrap(),
        TreeEntryTarget::tree(inner.id().clone()),
        false,
    )])
    .unwrap();
    let mut repository = NativeScmRepository::new(&root.0);
    let refused = repository
        .apply_batch(&admit(vec![CanonicalObject::Tree(outer.clone())], "outer"))
        .unwrap_err();
    assert!(
        refused.to_string().contains("admission rejected"),
        "{refused}"
    );
    let mut carried = file_objects(std::slice::from_ref(&lost));
    carried.push(CanonicalObject::Tree(outer));
    repository
        .apply_batch(&admit(carried, "outer-again"))
        .unwrap();
    assert_eq!(
        repository.get_chunk(lost.chunks[0].id()).unwrap().as_ref(),
        Some(&lost.chunks[0])
    );
}

/// Beside a lost content-only pack, a durable Step's history is not the batch's
/// to prove: a new Step whose parent names content only that pack held is
/// accepted when everything it carries is provable.
#[test]
fn a_lost_content_only_pack_does_not_block_an_unrelated_step() {
    let root = TestRoot::new("history");
    create(&root.0, "history");
    let old = file("old.txt", b"old content in a lost pack", Recipe::Whole);
    let (mut lane, batch) = Lane::begin("history", &[]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let space = lane.space.id().clone();
    let admit = |objects, label: &str| admitting(&format!("history-{label}"), &space, objects);
    // The old content alone (a content-only pack), then a Step naming it.
    repository
        .apply_batch(&admit(file_objects(std::slice::from_ref(&old)), "content"))
        .unwrap();
    let captured = lane.capture(std::slice::from_ref(&old), vec![]);
    let old_step = step_of(&captured);
    repository.apply_batch(&captured).unwrap();
    drop(repository);
    lose_pack(&root.0, 1);
    // A new Step after it, with other content, carried.
    let new = file("new.txt", b"new content", Recipe::Whole);
    let tree = tree_of(std::slice::from_ref(&new));
    let step = Step::new(vec![old_step], tree.id().clone()).unwrap();
    let mut objects = file_objects(std::slice::from_ref(&new));
    objects.push(CanonicalObject::Tree(tree));
    objects.push(CanonicalObject::Step(step));
    NativeScmRepository::new(&root.0)
        .apply_batch(&admit(objects, "new-step"))
        .unwrap();
}

/// Beside an unreadable pack, a write loads the whole history, within a bound:
/// past it, the refusal says what brings the Store back.
#[test]
fn a_history_too_long_to_check_beside_a_lost_pack_says_what_to_do() {
    let root = TestRoot::new("long-history");
    create(&root.0, "long");
    let kept = file("kept.txt", b"kept", Recipe::Fixed);
    let (lane, batch) = Lane::begin("long", std::slice::from_ref(&kept));
    apply(&root.0, &batch);
    lose_pack(&root.0, 0);
    let tree = tree_of(&[kept]);
    let mut parents = vec![];
    let mut steps = vec![];
    for _ in 0..=16_384 {
        let step = Step::new(parents, tree.id().clone()).unwrap();
        parents = vec![step.id().clone()];
        steps.push(CanonicalObject::Step(step));
    }
    let refused = NativeScmRepository::new(&root.0)
        .apply_batch(&admitting("long-steps", lane.space.id(), steps))
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("cannot be read") && refused.contains("`layrs doctor`"),
        "{refused}"
    );
}
