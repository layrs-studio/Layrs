//! Files kept whole (one record named by the FileId) beside chunked ones of the
//! same bytes.
use super::*;

/// A small file kept whole is one record named by its FileId, without a
/// second digest: a smaller pack than its chunked form's, answered alike.
#[test]
fn small_files_kept_whole_make_smaller_packs() {
    let mut sizes = Vec::new();
    for recipe in [Recipe::Fixed, Recipe::Whole] {
        let whole = matches!(recipe, Recipe::Whole);
        let root = TestRoot::new("whole");
        create(&root.0, "whole");
        let mut files = many(200, recipe);
        // A file over 1 MiB is cut into chunks; a small one may still be chunked
        // (received, or captured from a VFS).
        let large: Vec<u8> = (0..(MIB + 300)).map(|i| (i * 7 % 253) as u8).collect();
        files.push(file("large.bin", &large, Recipe::Fixed));
        files.push(file("chunked.txt", b"a small chunked file", Recipe::Fixed));
        let (lane, batch) = Lane::begin("alpha", &files);
        apply(&root.0, &batch);
        let [pack] = packs(&root.0).try_into().unwrap();
        // Not the size of the pack: how its random ids compress varies.
        sizes.push(image::metadata(&fs::read(&pack).unwrap()).len());
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        for file in &files {
            let id = file.manifest.file_id();
            assert!(reader.file_present_metadata(id).unwrap(), "{}", file.name);
            assert_eq!(
                reader.file_manifest_ids_metadata(id).unwrap(),
                vec![file.manifest.id().clone()]
            );
            for chunk in &file.chunks {
                let read = reader.get_chunk(chunk.id()).unwrap().unwrap();
                assert_eq!(&read, chunk);
                assert_eq!(read.is_whole(), whole && file.name.starts_with('f'));
            }
            assert_eq!(
                reader.get_file_manifest(file.manifest.id()).unwrap(),
                Some(file.manifest.clone())
            );
        }
        // The chunked chunk of a whole file's bytes is not stored.
        if whole {
            let chunked = Chunk::new(files[0].chunks[0].bytes().to_vec()).unwrap();
            assert!(reader.get_chunk(chunked.id()).unwrap().is_none());
        }
        drop(reader);
        drop(store);
        assert_closure_matches(&root.0, &files, lane.space.id());
        assert_fsck_clean(&root.0);
        let store = open(&root.0).unwrap();
        assert!(NativeCas::open(&store).unwrap().scrub().unwrap().is_clean());
    }
    // 200 whole records, each without the 32 bytes of a second digest.
    assert!(sizes[1] + 200 * 32 <= sizes[0], "{sizes:?}");
}

/// Consolidation copies whole records as they are: every answer and
/// admission is kept.
#[test]
fn whole_records_survive_consolidation() {
    let root = TestRoot::new("whole-consolidation");
    create(&root.0, "whole-consolidation");
    let mut files = vec![file("first.txt", b"first", Recipe::Whole)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    for step in 0..7 {
        let recipe = if step % 2 == 0 {
            Recipe::Whole
        } else {
            Recipe::Fixed
        };
        let added = file(&format!("f{step}.txt"), &noise(300, step), recipe);
        repository
            .apply_batch(&lane.add(&mut files, added))
            .unwrap();
    }
    drop(repository);
    assert!(registered_packs(&root.0).len() < 8);
    assert_answers(&root.0, &files, lane.space.id());
    assert_closure_matches(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// A whole file and the chunked file of the same bytes in one batch: the whole
/// manifest takes the file record, the chunked manifest and chunk stay explicit;
/// both manifests answer.
#[test]
fn a_whole_and_a_chunked_manifest_of_one_file_share_a_batch() {
    let root = TestRoot::new("whole-and-chunked");
    create(&root.0, "whole-and-chunked");
    let whole = file("same.txt", b"the same bytes", Recipe::Whole);
    let chunked = file("same.txt", b"the same bytes", Recipe::Fixed);
    assert_eq!(whole.manifest.file_id(), chunked.manifest.file_id());
    let (lane, batch) = Lane::begin("alpha", std::slice::from_ref(&whole));
    let chunked_objects = file_objects(std::slice::from_ref(&chunked));
    let batch = carrying_too(&batch, lane.space.id(), chunked_objects);
    apply(&root.0, &batch);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let mut expected = vec![whole.manifest.id().clone(), chunked.manifest.id().clone()];
    expected.sort();
    assert_eq!(
        reader
            .file_manifest_ids_metadata(whole.manifest.file_id())
            .unwrap(),
        expected
    );
    assert_eq!(
        reader.get_chunk(chunked.chunks[0].id()).unwrap().as_ref(),
        Some(&chunked.chunks[0])
    );
    assert_eq!(
        reader.get_chunk(whole.chunks[0].id()).unwrap().as_ref(),
        Some(&whole.chunks[0])
    );
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

/// A File kept whole in one pack and as a chunked record in another (received
/// after, or captured before): consolidation keeps both
/// identities, in either order.
#[test]
fn a_whole_and_a_chunked_record_of_one_file_consolidate_in_either_order() {
    for whole_first in [true, false] {
        let label = format!("mixed-{whole_first}");
        let root = TestRoot::new(&label);
        create(&root.0, &label);
        let content = b"the same bytes, twice represented";
        let whole = file("whole.txt", content, Recipe::Whole);
        let chunked = file("chunked.txt", content, Recipe::Fixed);
        let (first, second) = if whole_first {
            (whole.clone(), chunked.clone())
        } else {
            (chunked.clone(), whole.clone())
        };
        let mut files = vec![first];
        let (mut lane, batch) = Lane::begin("alpha", &files);
        let mut repository = NativeScmRepository::new(&root.0);
        repository.apply_batch(&batch).unwrap();
        let carried = file_objects(std::slice::from_ref(&second));
        files.push(second);
        repository
            .apply_batch(&lane.capture(&files, carried))
            .unwrap();
        // The pack holding the whole record and the one holding the chunked record.
        let mixed = registered_packs(&root.0);
        assert_eq!(mixed.len(), 2, "{label}");
        for step in 0..6 {
            let added = file(&format!("f{step}.bin"), &noise(300, step), Recipe::Fixed);
            repository
                .apply_batch(&lane.add(&mut files, added))
                .unwrap();
        }
        drop(repository);
        // Both were consolidated, neither left out.
        let registered = registered_packs(&root.0);
        assert!(
            mixed.iter().all(|pack| !registered.contains(pack)),
            "{label}: {registered:?}"
        );
        assert!(
            !root.0.join("metadata/consolidation-skipped").exists(),
            "{label}"
        );
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let mut both = vec![whole.manifest.id().clone(), chunked.manifest.id().clone()];
        both.sort();
        assert_eq!(
            reader
                .file_manifest_ids_metadata(whole.manifest.file_id())
                .unwrap(),
            both
        );
        assert_eq!(
            reader.get_chunk(whole.chunks[0].id()).unwrap().as_ref(),
            Some(&whole.chunks[0])
        );
        assert_eq!(
            reader.get_chunk(chunked.chunks[0].id()).unwrap().as_ref(),
            Some(&chunked.chunks[0])
        );
        drop(reader);
        drop(store);
        assert_answers(&root.0, &files, lane.space.id());
        assert_closure_matches(&root.0, &files, lane.space.id());
        assert_fsck_clean(&root.0);
    }
}

/// A whole chunk is stored only as its file's record, even when the batch does
/// not plan one: a chunk carried without its manifest, or a sound copy of a
/// record whose block is damaged.
#[test]
fn a_whole_chunk_alone_or_replacing_a_damaged_record_gets_its_record() {
    let root = TestRoot::new("whole-alone");
    create(&root.0, "whole-alone");
    let damaged = file(
        "damaged.txt",
        b"bytes whose block is damaged",
        Recipe::Whole,
    );
    let files = vec![damaged.clone()];
    let (mut lane, batch) = Lane::begin("alpha", &[]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // In a pack of its own: the block damaged holds no history.
    let content = admitting("content", lane.space.id(), file_objects(&files));
    repository.apply_batch(&content).unwrap();
    drop(repository);
    flip_located(
        &root.0,
        &StoreObjectId::ChunkRaw(damaged.chunks[0].id().clone()),
    );
    // The sound bytes again: a new record, read before the damaged one.
    let mut repository = NativeScmRepository::new(&root.0);
    repository
        .apply_batch(&lane.capture(&files, file_objects(&files)))
        .unwrap();
    // A whole chunk without its manifest, admitted to another Space.
    let alone = Chunk::whole(b"a whole chunk carried alone".to_vec()).unwrap();
    let (lane_b, batch) = Lane::begin("beta", &[]);
    repository.apply_batch(&batch).unwrap();
    repository
        .apply_batch(&admitting(
            "whole-alone",
            lane_b.space.id(),
            vec![CanonicalObject::ChunkRaw(alone.clone())],
        ))
        .unwrap();
    drop(repository);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader.get_chunk(damaged.chunks[0].id()).unwrap().as_ref(),
        Some(&damaged.chunks[0])
    );
    assert_eq!(reader.get_chunk(alone.id()).unwrap().as_ref(), Some(&alone));
    let alone_file = FileId::from_bytes(alone.bytes());
    assert_eq!(
        reader.file_manifest_ids_metadata(&alone_file).unwrap(),
        vec![
            FileManifest::whole(alone_file.clone(), alone.byte_length())
                .unwrap()
                .id()
                .clone()
        ]
    );
}

/// A chunked manifest naming a whole chunk (the same bytes, its file-domain id) is
/// refused: a chunk is checked in the domain its manifest's recipe declares,
/// not in the one its stored copy has.
#[test]
fn a_chunked_manifest_naming_a_whole_chunk_is_refused() {
    let root = TestRoot::new("chunked-names-whole");
    create(&root.0, "chunked-names-whole");
    let whole = file("a.txt", b"alpha bytes", Recipe::Whole);
    let mut files = vec![whole.clone()];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let wrong = FileManifest::new(
        whole.manifest.file_id().clone(),
        whole.manifest.byte_length(),
        ChunkingDescriptor::single(),
        whole.manifest.chunks().to_vec(),
    )
    .unwrap();
    let forged = File {
        name: "b.txt".into(),
        chunks: whole.chunks.clone(),
        manifest: wrong.clone(),
    };
    files.push(forged.clone());
    let batch = lane.capture(&files, vec![CanonicalObject::FileManifest(wrong.clone())]);
    let refused = repository.apply_batch(&batch).unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("admission rejected for FileManifest"),
        "{refused}"
    );
    drop(repository);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert!(reader.get_file_manifest(wrong.id()).unwrap().is_none());
}

/// A batch carrying a whole chunk without its manifest and the chunked form of the
/// same bytes: the whole chunk keeps the file record, the chunked chunk and manifest
/// stay explicit.
#[test]
fn a_whole_chunk_alone_and_the_chunked_form_of_its_file_share_a_batch() {
    let root = TestRoot::new("whole-alone-chunked");
    create(&root.0, "whole-alone-chunked");
    let chunked = file("chunked.txt", b"bytes in two forms at once", Recipe::Fixed);
    let whole = Chunk::whole(b"bytes in two forms at once".to_vec()).unwrap();
    let (lane, batch) = Lane::begin("alpha", std::slice::from_ref(&chunked));
    let whole_chunk = vec![CanonicalObject::ChunkRaw(whole.clone())];
    let batch = carrying_too(&batch, lane.space.id(), whole_chunk);
    apply(&root.0, &batch);
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(reader.get_chunk(whole.id()).unwrap().as_ref(), Some(&whole));
    assert_eq!(
        reader.get_chunk(chunked.chunks[0].id()).unwrap().as_ref(),
        Some(&chunked.chunks[0])
    );
    assert_eq!(
        reader
            .get_file_manifest(chunked.manifest.id())
            .unwrap()
            .as_ref(),
        Some(&chunked.manifest)
    );
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

/// An external whole chunk no manifest of its batch names takes the domain of
/// its registered record, and its File's record with it: a sound copy of a
/// damaged whole record shares a batch with the chunked form of the same bytes.
#[test]
fn an_external_whole_chunk_and_the_chunked_form_of_its_file_share_a_batch() {
    let root = TestRoot::new("whole-external-chunked");
    create(&root.0, "whole-external-chunked");
    let bytes = b"bytes whose whole record is damaged";
    let whole = file("whole.txt", bytes, Recipe::Whole);
    let (_lane, batch) = Lane::begin("alpha", std::slice::from_ref(&whole));
    apply(&root.0, &batch);
    let sound = whole.chunks[0].clone();
    flip_located(&root.0, &StoreObjectId::ChunkRaw(sound.id().clone()));
    // Another Space receives the chunked form, and the whole chunk from outside
    // the batch.
    let chunked = file("chunked.txt", bytes, Recipe::Fixed);
    let (lane_b, batch) = Lane::begin("beta", std::slice::from_ref(&chunked));
    let mut admissions = batch.admissions().to_vec();
    admissions.push(SpaceObjectAdmission::new(
        lane_b.space.id().clone(),
        StoreObjectId::ChunkRaw(sound.id().clone()),
    ));
    let batch = WriteBatch::new(
        batch.transaction_id().clone(),
        batch.canonical_objects().to_vec(),
        batch.entity_records().to_vec(),
        admissions,
        batch.mutations().to_vec(),
    )
    .unwrap();
    let descriptors = vec![(sound.id().clone(), sound.byte_length())];
    NativeScmRepository::new(&root.0)
        .apply_batch_with_chunks(&batch, &descriptors, |id: &layrs_core::scm::ChunkId| {
            assert_eq!(id, sound.id());
            Ok(sound.bytes().to_vec())
        })
        .unwrap();
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(reader.get_chunk(sound.id()).unwrap().as_ref(), Some(&sound));
    assert_eq!(
        reader.get_chunk(chunked.chunks[0].id()).unwrap().as_ref(),
        Some(&chunked.chunks[0])
    );
    assert_eq!(
        reader
            .get_file_manifest(chunked.manifest.id())
            .unwrap()
            .as_ref(),
        Some(&chunked.manifest)
    );
}

#[test]
fn alternative_manifests_of_one_file_and_a_shared_chunk_resolve_exactly() {
    let root = TestRoot::new("alternatives");
    create(&root.0, "alternatives");
    let bytes = b"one file, two recipes".to_vec();
    let fixed = file("fixed", &bytes, Recipe::Fixed);
    let single = file("single", &bytes, Recipe::Single);
    assert_eq!(fixed.manifest.file_id(), single.manifest.file_id());
    assert_ne!(fixed.manifest.id(), single.manifest.id());
    // A 1 MiB small file whose bytes are the first chunk of a larger file.
    let first: Vec<u8> = (0..MIB).map(|i| (i % 241) as u8).collect();
    let mut larger = first.clone();
    larger.extend_from_slice(b"tail");
    let small = file("small", &first, Recipe::Fixed);
    let large = file("large", &larger, Recipe::Fixed);
    assert_eq!(small.chunks[0], large.chunks[0]);
    let (lane, batch) = Lane::begin(
        "alternatives",
        &[fixed.clone(), small.clone(), large.clone()],
    );
    // The Initialize batch carries the second recipe too.
    let second = vec![CanonicalObject::FileManifest(single.manifest.clone())];
    let batch = carrying_too(&batch, lane.space.id(), second);
    let repository = &mut NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let mut expected = vec![fixed.manifest.id().clone(), single.manifest.id().clone()];
    expected.sort();
    assert_eq!(
        repository
            .file_manifest_ids_metadata(fixed.manifest.file_id())
            .unwrap(),
        expected
    );
    for manifest in [
        &fixed.manifest,
        &single.manifest,
        &small.manifest,
        &large.manifest,
    ] {
        assert_eq!(
            repository
                .get_file_manifest(manifest.id())
                .unwrap()
                .as_ref(),
            Some(manifest)
        );
    }
    match repository
        .file_availability(large.manifest.file_id())
        .unwrap()
    {
        FileAvailability::Present(present) => {
            assert_eq!(
                present.verified_manifest_ids(),
                &[large.manifest.id().clone()]
            )
        }
        FileAvailability::Absent => panic!("large file absent"),
    }
    assert_eq!(
        repository.get_chunk(small.chunks[0].id()).unwrap().as_ref(),
        Some(&small.chunks[0])
    );
    // Several manifests of one File (records and explicit ones): closed
    // exactly where the exact path finds an admitted one.
    assert_closure_matches(
        &root.0,
        &[fixed.clone(), single.clone(), small.clone(), large.clone()],
        lane.space.id(),
    );
    drop(lane);
    assert_fsck_clean(&root.0);
}
