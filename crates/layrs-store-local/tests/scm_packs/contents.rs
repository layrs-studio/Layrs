//! What a batch stores is read back exactly, from packs, file records and loose
//! objects, and a stopped batch leaves nothing.
use super::*;

#[test]
fn content_round_trips_through_packs_file_records_and_loose_objects() {
    let root = TestRoot::new("round");
    create(&root.0, "round");
    let files = sizes_files();
    let (lane, batch) = Lane::begin("round", &files);
    apply(&root.0, &batch);
    // One registered pack; loose records over 1 MiB.
    assert_eq!(registered_packs(&root.0).len(), 1);
    assert_eq!(packs(&root.0).len(), 1);
    // Single-chunk Files of a carried recipe up to 1 MiB are file records:
    // one, small, block, mib, single. The empty File, the two-chunk one, the
    // 512 KiB recipe and the loose chunk's manifest stay explicit.
    assert_eq!(file_records(&packs(&root.0)[0]), 5);
    // The 1 MiB + 300 `single` chunk is the only record over 1 MiB.
    assert_eq!(count(&root.0, "SELECT count(*) FROM loose_objects"), 1);
    assert!(
        count(&root.0, "SELECT count(*) FROM space_pack_admissions") == 1,
        "one bitmap for (Space, pack)"
    );

    let repository = NativeScmRepository::new(&root.0);
    for file in &files {
        let id = file.manifest.file_id();
        assert_eq!(
            repository.get_file_manifest(file.manifest.id()).unwrap(),
            Some(file.manifest.clone()),
            "{}",
            file.name
        );
        for chunk in &file.chunks {
            assert_eq!(
                repository.get_chunk(chunk.id()).unwrap().as_ref(),
                Some(chunk)
            );
            assert!(repository.chunk_present_metadata(chunk.id()).unwrap());
        }
        assert_eq!(
            repository.file_manifest_ids_metadata(id).unwrap(),
            vec![file.manifest.id().clone()]
        );
        match repository.file_availability(id).unwrap() {
            FileAvailability::Present(present) => assert_eq!(
                present.verified_manifest_ids(),
                &[file.manifest.id().clone()]
            ),
            FileAvailability::Absent => panic!("{} absent", file.name),
        }
        assert!(
            repository
                .object_admitted_metadata(
                    &StoreObjectId::FileManifest(file.manifest.id().clone()),
                    lane.space.id()
                )
                .unwrap()
        );
    }
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    for file in &files {
        assert_eq!(
            reader
                .file_length_metadata(file.manifest.file_id())
                .unwrap(),
            Some(file.manifest.byte_length())
        );
    }
    let absent = Chunk::new(b"never stored".to_vec()).unwrap();
    assert!(!reader.chunk_present_metadata(absent.id()).unwrap());
    assert_eq!(reader.get_chunk(absent.id()).unwrap(), None);
    assert_eq!(
        reader
            .file_length_metadata(&FileId::from_bytes(b"never stored"))
            .unwrap(),
        None
    );
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

fn sizes_files() -> Vec<File> {
    let one_mib: Vec<u8> = (0..MIB).map(|i| (i % 251) as u8).collect();
    let mut over: Vec<u8> = one_mib.clone();
    over.push(7);
    let large_single: Vec<u8> = (0..(MIB + 300)).map(|i| (i * 7 % 253) as u8).collect();
    vec![
        file("empty", b"", Recipe::Fixed),
        file("one", b"x", Recipe::Fixed),
        file("small", b"line 1\n\n\n", Recipe::Fixed),
        file("block", &vec![b'a'; 20 * 1024], Recipe::Fixed),
        file("mib", &one_mib, Recipe::Fixed),
        file("over", &over, Recipe::Fixed),
        file("single", b"single recipe", Recipe::Single),
        file("bigsingle", &large_single, Recipe::Single),
        file("half", b"half recipe stays explicit", Recipe::Half),
    ]
}

#[test]
fn a_later_batch_reusing_content_keeps_every_answer() {
    let files = sizes_files();
    let more = vec![
        file("added", b"added later", Recipe::Fixed),
        files[2].clone(),
        file("alt", b"x", Recipe::Single),
    ];
    let root = TestRoot::new("differential");
    create(&root.0, "differential");
    let (mut lane, batch) = Lane::begin("differential", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let carried = file_objects(&more);
    let batch = lane.capture(&more, carried);
    repository.apply_batch(&batch).unwrap();
    let all: Vec<File> = files.iter().chain(&more).cloned().collect();
    assert_answers(&root.0, &all, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// Tree records are binary (codec 1). A Tree put again is the copy already
/// stored (compared in its binary form), not a second record.
#[test]
fn trees_are_stored_binary_and_reused() {
    let root = TestRoot::new("tree-codec");
    create(&root.0, "tree-codec");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("tree-codec", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let codecs = tree_codecs_of(&root.0);
    assert!(!codecs.is_empty());
    assert!(codecs.iter().all(|found| *found == 1), "{codecs:?}");
    let tree = batch
        .canonical_objects()
        .iter()
        .find_map(|object| match object {
            CanonicalObject::Tree(tree) => Some(tree.clone()),
            _ => None,
        })
        .unwrap();
    repository
        .apply_batch(&carrying(
            "tree-codec-again",
            vec![CanonicalObject::Tree(tree.clone())],
        ))
        .unwrap();
    assert_eq!(tree_codecs_of(&root.0).len(), codecs.len());
    assert_eq!(repository.get_tree(tree.id()).unwrap(), Some(tree));
    drop(repository);
    assert_fsck_clean(&root.0);
}

/// How many file records a pack file holds.
fn file_records(pack: &Path) -> usize {
    let (_, records) = read_pack(&fs::read(pack).unwrap());
    records.iter().filter(|record| record.kind == 10).count()
}

/// The codec byte of every Tree record in the registered packs.
fn tree_codecs_of(root: &Path) -> Vec<u8> {
    let mut codecs = Vec::new();
    for name in registered_packs(root) {
        let image = fs::read(root.join("objects/packs").join(name)).unwrap();
        let (blocks, records) = read_pack(&image);
        let blocks: Vec<_> = blocks.iter().map(|block| block.raw(&image)).collect();
        for record in records.iter().filter(|record| record.kind == 3) {
            let bytes = &blocks[record.block][record.offset..];
            assert_eq!(bytes[0], 3);
            codecs.push(bytes[1]);
        }
    }
    codecs
}

/// A Tree larger than a record of 1 MiB (a folder of about 8,000 entries)
/// stays in its pack, compressed.
#[test]
fn a_large_tree_stays_in_its_pack() {
    let root = TestRoot::new("large-tree");
    create(&root.0, "large-tree");
    let files: Vec<File> = (0..8_000)
        .map(|n| {
            file(
                &format!("f{n:05}.txt"),
                format!("small file {n}").as_bytes(),
                Recipe::Whole,
            )
        })
        .collect();
    let tree = tree_of(&files);
    assert!(tree.canonical_payload().unwrap().len() > MIB);
    let (_lane, batch) = Lane::begin("large-tree", &files);
    apply(&root.0, &batch);
    assert_eq!(count(&root.0, "SELECT count(*) FROM loose_objects"), 0);
    forget_loaded_packs();
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(reader.get_tree(tree.id()).unwrap().as_ref(), Some(&tree));
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

#[test]
fn streamed_chunks_become_file_records_and_stay_atomic() {
    let root = TestRoot::new("streamed");
    create(&root.0, "streamed");
    let small = file("small.txt", b"streamed small file", Recipe::Fixed);
    let large = file("large.bin", &vec![9_u8; MIB + 5], Recipe::Single);
    let files = vec![small.clone(), large.clone()];
    let (lane, batch) = Lane::begin("streamed", &files);
    // The chunks are supplied by the callback, not carried by the batch.
    let objects: Vec<CanonicalObject> = batch
        .canonical_objects()
        .iter()
        .filter(|object| !matches!(object, CanonicalObject::ChunkRaw(_)))
        .cloned()
        .collect();
    let batch = WriteBatch::new(
        batch.transaction_id().clone(),
        objects,
        batch.entity_records().to_vec(),
        batch.admissions().to_vec(),
        batch.mutations().to_vec(),
    )
    .unwrap();
    let chunks: Vec<Chunk> = files.iter().flat_map(|file| file.chunks.clone()).collect();
    let descriptors: Vec<_> = chunks
        .iter()
        .map(|chunk| (chunk.id().clone(), chunk.byte_length()))
        .collect();
    let read = |id: &layrs_core::scm::ChunkId| {
        Ok(chunks
            .iter()
            .find(|chunk| chunk.id() == id)
            .unwrap()
            .bytes()
            .to_vec())
    };
    let mut faulty = NativeScmRepository::with_fault_injector(
        &root.0,
        Arc::new(FailAt::always(RepositoryFaultPoint::AfterValidation)),
    );
    assert!(
        faulty
            .apply_batch_with_chunks(&batch, &descriptors, read)
            .is_err()
    );
    drop(faulty);
    assert!(registered_packs(&root.0).is_empty());
    assert_eq!(count(&root.0, "SELECT count(*) FROM loose_objects"), 0);
    let mut repository = NativeScmRepository::new(&root.0);
    repository
        .apply_batch_with_chunks(&batch, &descriptors, read)
        .unwrap();
    // The small File is one file record; the large chunk is loose.
    assert_eq!(count(&root.0, "SELECT count(*) FROM loose_objects"), 1);
    let registered = registered_packs(&root.0);
    assert_eq!(
        file_records(&root.0.join("objects/packs").join(&registered[0])),
        1
    );
    for chunk in &chunks {
        assert_eq!(
            repository.get_chunk(chunk.id()).unwrap().as_ref(),
            Some(chunk)
        );
        assert!(
            repository
                .object_admitted_metadata(
                    &StoreObjectId::ChunkRaw(chunk.id().clone()),
                    lane.space.id()
                )
                .unwrap()
        );
    }
    for file in &files {
        assert_eq!(
            repository
                .get_file_manifest(file.manifest.id())
                .unwrap()
                .as_ref(),
            Some(&file.manifest)
        );
    }
    drop(repository);
    assert_fsck_clean(&root.0);
}

#[test]
fn a_replayed_batch_registers_nothing_new() {
    let root = TestRoot::new("replay");
    create(&root.0, "replay");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("replay", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    assert!(!repository.apply_batch(&batch).unwrap().was_replay());
    // Every object is found registered and reused: no second pack, not even
    // an orphan one.
    assert!(repository.apply_batch(&batch).unwrap().was_replay());
    assert_eq!(registered_packs(&root.0).len(), 1);
    assert_eq!(packs(&root.0).len(), 1);
    drop(repository);
    assert_fsck_clean(&root.0);
}

#[test]
fn crash_points_leave_the_old_state_and_orphan_packs_are_never_present() {
    let files = vec![
        file("a.txt", b"alpha", Recipe::Fixed),
        file("b.txt", b"beta", Recipe::Fixed),
    ];
    let cas_points = [
        CasFaultPoint::BeforePackPublication,
        CasFaultPoint::AfterPackPublication,
    ];
    let repository_points = [
        RepositoryFaultPoint::AfterAllCas,
        RepositoryFaultPoint::AfterValidation,
        RepositoryFaultPoint::AfterAdmissions,
        RepositoryFaultPoint::AfterReceiptBeforeCommit,
    ];
    for index in 0..cas_points.len() + repository_points.len() {
        let root = TestRoot::new("crash");
        create(&root.0, "crash");
        let (lane, batch) = Lane::begin("crash", &files);
        let mut faulty = if index < cas_points.len() {
            NativeScmRepository::with_cas_fault_injector(
                &root.0,
                Arc::new(FailAt::always(cas_points[index])),
            )
        } else {
            NativeScmRepository::with_fault_injector(
                &root.0,
                Arc::new(FailAt::always(repository_points[index - cas_points.len()])),
            )
        };
        assert!(faulty.apply_batch(&batch).is_err(), "fault {index}");
        drop(faulty);
        // Old state: nothing registered, nothing present, whatever files
        // a published orphan pack left.
        assert!(registered_packs(&root.0).is_empty(), "fault {index}");
        let repository = NativeScmRepository::new(&root.0);
        for file in &files {
            assert_eq!(repository.get_chunk(file.chunks[0].id()).unwrap(), None);
            assert!(
                !repository
                    .chunk_present_metadata(file.chunks[0].id())
                    .unwrap()
            );
            assert_eq!(
                repository.get_file_manifest(file.manifest.id()).unwrap(),
                None
            );
            assert_eq!(
                repository
                    .file_manifest_ids_metadata(file.manifest.file_id())
                    .unwrap(),
                Vec::new()
            );
        }
        assert_eq!(
            repository.current_repository_view(lane.space.id()).unwrap(),
            None
        );
        drop(repository);
        // A pack published before the failure stays an unregistered orphan;
        // the next exclusive session removes it, and the retry applies the
        // batch with a new pack.
        let orphans = packs(&root.0).len();
        if index >= 1 {
            assert_eq!(orphans, 1, "fault {index} leaves its published pack");
        }
        apply(&root.0, &batch);
        let registered = registered_packs(&root.0);
        assert_eq!(registered.len(), 1);
        assert_eq!(
            packs(&root.0),
            vec![root.0.join("objects/packs").join(&registered[0])],
            "fault {index}: orphans are collected"
        );
        let repository = NativeScmRepository::new(&root.0);
        for file in &files {
            assert_eq!(
                repository.get_chunk(file.chunks[0].id()).unwrap().as_ref(),
                Some(&file.chunks[0])
            );
        }
        drop(repository);
        assert_fsck_clean(&root.0);
    }
}

/// A recent object is read from the most recent packs without loading the
/// others, an old one through the whole catalog; a damaged recent copy is
/// corruption either way, never absence.
#[test]
fn recent_objects_read_from_recent_packs_and_damage_stays_corruption() {
    let root = TestRoot::new("recent-read");
    create(&root.0, "recent-read");
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    let first_step = {
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let view = reader.get_repository_view(&lane.view).unwrap().unwrap();
        view.layer_heads()[0].step_ids()[0].clone()
    };
    for step in 0..5 {
        let added = numbered(step);
        apply(&root.0, &lane.add(&mut files, added));
    }
    // Each read in a fresh session: the first read loads no catalog.
    let read_view = || {
        let store = open(&root.0).unwrap();
        NativeScmReader::new(&store)
            .unwrap()
            .get_repository_view(&lane.view)
    };
    let view = read_view().unwrap().unwrap();
    assert_eq!(view.id(), &lane.view);
    let store = open(&root.0).unwrap();
    // An old Step, in the oldest pack: through the whole catalog.
    assert!(
        NativeScmReader::new(&store)
            .unwrap()
            .get_step(&first_step)
            .unwrap()
            .is_some()
    );
    drop(store);
    // The newest View's block damaged: an error, not an absence.
    flip_located(&root.0, &StoreObjectId::RepositoryView(lane.view.clone()));
    assert!(read_view().is_err());
}

/// A whole read of a batch pack of more than 64 blocks of 16 KiB, in random
/// order (a rewrite's checkout of an unconsolidated pack), decompresses each
/// block once: the recent blocks keep up to 1,024 of them within their bytes.
#[test]
fn a_whole_read_of_a_batch_pack_decompresses_each_block_once() {
    let root = TestRoot::new("many-blocks");
    create(&root.0, "many-blocks");
    let files: Vec<File> = (0..3000)
        .map(|n| {
            file(
                &format!("f{n:04}.txt"),
                format!("{n:04} {}", "x".repeat(600)).as_bytes(),
                Recipe::Whole,
            )
        })
        .collect();
    let (_lane, batch) = Lane::begin("many-blocks", &files);
    apply(&root.0, &batch);
    let mut holding = BTreeSet::new();
    for name in registered_packs(&root.0) {
        let image = fs::read(root.0.join("objects/packs").join(&name)).unwrap();
        for block in record_blocks(&image, 10, None) {
            holding.insert((name.clone(), block));
        }
    }
    assert!(holding.len() > 64, "{}", holding.len());
    forget_loaded_packs();
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    // A fixed shuffle of the files.
    let mut order: Vec<usize> = (0..files.len()).collect();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    for at in (1..order.len()).rev() {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        order.swap(at, (state >> 33) as usize % (at + 1));
    }
    let before = blocks_read_on_this_thread();
    for at in order {
        let chunk = reader.get_chunk(files[at].chunks[0].id()).unwrap().unwrap();
        assert_eq!(chunk.bytes(), files[at].chunks[0].bytes());
    }
    let read = blocks_read_on_this_thread() - before;
    assert_eq!(
        read,
        holding.len(),
        "{read} blocks read for {} holding",
        holding.len()
    );
}

/// A pack file stays open only while a bulk read holds its catalog: never after
/// a read without a hold, and no longer once the last hold is dropped.
#[test]
fn pack_files_stay_open_only_while_held() {
    let root = TestRoot::new("pack-holds");
    create(&root.0, "pack-holds");
    let files = vec![
        file("a.txt", b"alpha bytes", Recipe::Fixed),
        file("b.txt", b"beta bytes", Recipe::Fixed),
    ];
    let (_lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    assert_eq!(packs(&root.0).len(), 1);
    let chunk = |index: usize| StoreObjectId::ChunkRaw(files[index].chunks[0].id().clone());
    // Each phase on a view of its own: a fresh catalog, an empty block cache.
    let view = || NativeCas::open(&open(&root.0).unwrap()).unwrap();
    // Without a hold, a read keeps nothing open.
    let cas = view();
    cas.read(&chunk(0)).unwrap();
    assert_eq!(held_pack_files(&cas), 0);
    // While held (twice), the pack read stays open; until the last hold ends.
    let cas = view();
    let first = cas.hold_pack_files().unwrap();
    let second = cas.hold_pack_files().unwrap();
    assert!(first.holds(&cas));
    cas.read(&chunk(0)).unwrap();
    assert_eq!(held_pack_files(&cas), 1);
    drop(first);
    assert_eq!(held_pack_files(&cas), 1);
    drop(second);
    assert_eq!(held_pack_files(&cas), 0);
    // A read after the last hold keeps nothing open again.
    let cas = view();
    drop(cas.hold_pack_files());
    cas.read(&chunk(1)).unwrap();
    assert_eq!(held_pack_files(&cas), 0);
}
