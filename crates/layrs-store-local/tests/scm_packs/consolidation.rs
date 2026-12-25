//! The consolidation a batch runs after its own commit.
use super::*;

/// Past six registered packs, the smallest are written into one; every object
/// stays readable and every Space admits exactly what it admitted (one of them
/// only a shared chunk); retired files are removed.
#[test]
fn small_packs_are_consolidated_and_every_admission_is_kept() {
    let shared = file("shared.txt", b"the same bytes", Recipe::Fixed);
    let root = TestRoot::new("consolidation");
    create(&root.0, "consolidation");
    let mut files = vec![shared.clone(), file("alt", b"x", Recipe::Single)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // Space B admits only the shared chunk (in A's first pack).
    let (lane_b, batch) = Lane::begin("beta", &[]);
    repository.apply_batch(&batch).unwrap();
    let chunk = shared.chunks[0].clone();
    repository
        .apply_batch(&admitting(
            "beta-chunk",
            lane_b.space.id(),
            vec![CanonicalObject::ChunkRaw(chunk.clone())],
        ))
        .unwrap();
    let b_rows = |root: &Path| -> Vec<i64> {
        let connection = sql(root);
        let mut statement = connection
            .prepare("SELECT pack_seq FROM space_pack_admissions WHERE space_id=?1")
            .unwrap();
        statement
            .query_map([lane_b.space.id().as_str()], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let b_before = b_rows(&root.0);
    let first_pack = count(&root.0, "SELECT min(pack_seq) FROM cas_packs");
    assert!(b_before.contains(&first_pack));
    let mut most = 0;
    for step in 0..12 {
        let added = numbered(step);
        let batch = lane.add(&mut files, added);
        repository.apply_batch(&batch).unwrap();
        most = most.max(registered_packs(&root.0).len());
    }
    let chunk_object = StoreObjectId::ChunkRaw(chunk.id().clone());
    let manifest_object = StoreObjectId::FileManifest(shared.manifest.id().clone());
    assert!(
        repository
            .object_admitted_metadata(&chunk_object, lane_b.space.id())
            .unwrap()
    );
    assert!(
        !repository
            .object_admitted_metadata(&manifest_object, lane_b.space.id())
            .unwrap()
    );
    drop(repository);
    assert!(most <= 6, "consolidated along the way: {most} packs");
    assert!(registered_packs(&root.0).len() < 6);
    // Retired files are removed: on disk exactly what is registered.
    assert_eq!(packs(&root.0).len(), registered_packs(&root.0).len());
    assert_eq!(
        count(
            &root.0,
            "SELECT count(*) FROM space_pack_admissions \
             WHERE pack_seq NOT IN (SELECT pack_seq FROM cas_packs)"
        ),
        0
    );
    // B's bits moved to the new pack: its first packs are gone, from its
    // admissions and from the catalog.
    let b_after = b_rows(&root.0);
    for seq in b_before {
        assert!(!b_after.contains(&seq));
        let left = format!("SELECT count(*) FROM cas_packs WHERE pack_seq={seq}");
        assert_eq!(count(&root.0, &left), 0);
    }
    // Closure from the remapped bitmaps matches the exact path.
    assert_closure_matches(&root.0, &files, lane.space.id());
    assert_closure_matches(&root.0, std::slice::from_ref(&shared), lane_b.space.id());
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// A consolidation keeps the order the records were written in, not
/// their ordinals' order: the versions of a folder stay in the order they were
/// made (they then compress against each other), and each batch's Step,
/// RepositoryView, Operation and StepObservation stay together. Trees share
/// blocks of up to 1 MiB raw, which hold nothing else. The same batches give the
/// same records (a batch's pack is written by parallel workers, so the order of
/// its own records, and so the layout and pack split after it, may differ
/// between runs).
#[test]
fn consolidation_keeps_versions_and_batches_in_the_order_written() {
    let first = consolidation_keeps_the_order_written();
    assert_eq!(consolidation_keeps_the_order_written(), first);
}

/// The versions of a file follow one another in the order they were written, so
/// that they compress against each other. The files stay in the order the first
/// batch wrote them, which is how a checkout reads them.
#[test]
fn consolidation_puts_the_versions_of_a_file_together() {
    let root = TestRoot::new("file-versions");
    create(&root.0, "file-versions");
    let versions: Vec<Vec<[u8; 32]>> = (0..3)
        .map(|version| {
            let files: Vec<File> = (0..40)
                .map(|n| {
                    let mut content = noise(8 * 1024, n);
                    content.extend(format!("version {version}").bytes());
                    file(&format!("f{n}"), &content, Recipe::Whole)
                })
                .collect();
            let label = format!("version-{version}");
            apply(&root.0, &carrying(&label, file_objects(&files)));
            files
                .iter()
                .map(|file| file.manifest.file_id().digest_bytes())
                .collect()
        })
        .collect();
    let first_batch = files_as_written(&root.0)
        .into_iter()
        .filter_map(|key| versions[0].iter().position(|first| *first == key));
    let expected: Vec<[u8; 32]> = first_batch
        .flat_map(|file| versions.iter().map(move |version| version[file]))
        .collect();
    assert_eq!(expected.len(), 120);

    assert_eq!(
        maintain_explicit(&root.0).unwrap(),
        MaintenanceOutcome::Consolidated { packs: 3 }
    );
    assert_eq!(files_as_written(&root.0), expected);
    assert_fsck_clean(&root.0);
}

/// The FileIds of the pack files, each pack's in the order it holds them.
fn files_as_written(root: &Path) -> Vec<[u8; 32]> {
    let mut keys = Vec::new();
    for path in packs(root) {
        let mut files = read_pack(&fs::read(path).unwrap()).1;
        files.retain(|record| record.kind == 10);
        files.sort_by_key(|record| (record.block, record.offset));
        keys.extend(files.into_iter().map(|record| record.key));
    }
    keys
}

/// A batch's pack and the first and last places of its Step and View.
type BatchSpan = (String, (usize, usize), (usize, usize));

/// The scenario; returns every (kind, key) the
/// registered packs hold, each once (a record written twice fails).
fn consolidation_keeps_the_order_written() -> Vec<(u8, [u8; 32])> {
    let root = TestRoot::new("written-order");
    create(&root.0, "written-order");
    let mut files: Vec<File> = (0..120)
        .map(|n| {
            file(
                &format!("f{n}.txt"),
                format!("line {n}\n").as_bytes(),
                Recipe::Fixed,
            )
        })
        .collect();
    let (mut lane, batch) = Lane::begin("written-order", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let (mut trees, mut steps, mut views) = (Vec::new(), Vec::new(), Vec::new());
    // The index keys of each batch's history records.
    let mut history_keys = Vec::new();
    for k in 1..=80 {
        let n = k % files.len();
        files[n] = file(
            &format!("f{n}.txt"),
            format!("line {n}\nedit {k}\n").as_bytes(),
            Recipe::Fixed,
        );
        let capture = lane.capture(&files, file_objects(&files[n..=n]));
        for object in capture.canonical_objects() {
            match object {
                CanonicalObject::Tree(tree) => trees.push(tree.id().digest_bytes()),
                CanonicalObject::Step(step) => steps.push(step.id().digest_bytes()),
                CanonicalObject::RepositoryView(view) => views.push(view.id().digest_bytes()),
                _ => {}
            }
        }
        // Each batch observes its Step.
        let id = format!("observation:written-order-{k}");
        history_keys.push((
            history_key(11, operation_of(&capture).id().as_str()),
            history_key(12, &id),
        ));
        let observation = observation(&id, &step_of(&capture), lane.space.id(), None);
        let capture = recording_too(&capture, observation);
        repository.apply_batch(&capture).unwrap();
    }
    drop(repository);
    // The batches' own consolidations or this one: every pack is checked.
    maintain(&root.0).unwrap();
    let mut places = std::collections::HashMap::new();
    let mut batch_kinds: std::collections::HashMap<String, Vec<(usize, usize)>> =
        Default::default();
    let mut large_tree_block = false;
    for name in registered_packs(&root.0) {
        let image = fs::read(root.0.join("objects/packs").join(&name)).unwrap();
        let (blocks, records) = read_pack(&image);
        let mut kinds_of: std::collections::HashMap<usize, BTreeSet<u8>> = Default::default();
        for PackRecord {
            kind,
            key,
            block,
            offset,
        } in records
        {
            places.insert((kind, key), (name.clone(), block, offset));
            kinds_of.entry(block).or_default().insert(kind);
            if matches!(kind, 6 | 7 | 11 | 12) {
                batch_kinds
                    .entry(name.clone())
                    .or_default()
                    .push((block, offset));
            }
        }
        for (block, kinds) in kinds_of {
            if kinds.contains(&3) {
                // A Tree block holds Trees only (no file record either);
                // past 256 KiB raw when there are that many.
                assert_eq!(kinds.len(), 1, "{name} block {block}: {kinds:?}");
                large_tree_block |= blocks[block].raw_len > 256 * 1024;
            }
        }
    }
    assert!(large_tree_block, "no Tree block past 256 KiB");
    let place = |kind: u8, key: &[u8; 32]| places.get(&(kind, *key)).unwrap().clone();
    // In each pack, each folder version after the one before it; most of
    // them in one consolidated pack.
    let mut per_pack: std::collections::HashMap<String, usize> = Default::default();
    for pair in trees.windows(2) {
        let (before, after) = (place(3, &pair[0]), place(3, &pair[1]));
        if before.0 == after.0 {
            assert!(
                (before.1, before.2) < (after.1, after.2),
                "{before:?} {after:?}"
            );
        }
        *per_pack.entry(after.0).or_default() += 1;
    }
    assert!(
        per_pack.values().any(|count| *count >= trees.len() / 2),
        "{per_pack:?}"
    );
    // Each batch's Step and View sit together (no record of the batch group
    // between them), then its own Operation, then its own Observation,
    // before the next batch's Step and View in the same pack.
    let batches: Vec<BatchSpan> = steps
        .iter()
        .zip(&views)
        .map(|(step, view)| {
            let (step, view) = (place(6, step), place(7, view));
            assert_eq!(step.0, view.0);
            let (first, second) = ((step.1, step.2), (view.1, view.2));
            (step.0, first.min(second), first.max(second))
        })
        .collect();
    let mut checked = 0;
    for (index, (pack, first, last)) in batches.iter().enumerate() {
        let inside = batch_kinds[pack]
            .iter()
            .filter(|place| *first < **place && **place < *last)
            .count();
        assert_eq!(inside, 0, "{first:?} {last:?}");
        let Some((next_pack, next, _)) = batches.get(index + 1) else {
            continue;
        };
        if pack != next_pack {
            continue;
        }
        let (operation, observation) = history_keys[index];
        let (operation, observation) = (place(11, &operation), place(12, &observation));
        assert_eq!((&operation.0, &observation.0), (pack, pack));
        let (operation, observation) = ((operation.1, operation.2), (observation.1, observation.2));
        assert!(
            *last < operation && operation < observation && observation < *next,
            "{last:?} {operation:?} {observation:?} {next:?}"
        );
        let between = batch_kinds[pack]
            .iter()
            .filter(|place| *last < **place && **place < *next)
            .count();
        assert_eq!(between, 2, "{last:?} {next:?}");
        checked += 1;
    }
    assert!(checked >= steps.len() / 2, "{checked}");
    let mut keys = Vec::new();
    for name in registered_packs(&root.0) {
        let image = fs::read(root.0.join("objects/packs").join(&name)).unwrap();
        keys.extend(
            read_pack(&image)
                .1
                .into_iter()
                .map(|record| (record.kind, record.key)),
        );
    }
    keys.sort_unstable();
    let written = keys.len();
    keys.dedup();
    assert_eq!(keys.len(), written, "a record is held twice");
    assert_fsck_clean(&root.0);
    keys
}

/// A record two candidates hold is written once, and explicit manifests (a
/// multi-chunk File) keep their FileId entry through consolidation: every
/// answer of both Spaces is unchanged.
#[test]
fn a_record_in_two_candidates_and_explicit_manifests_survive_consolidation() {
    let root = TestRoot::new("consolidation-dedup");
    create(&root.0, "consolidation-dedup");
    let big: Vec<u8> = (0..MIB + MIB / 4).map(|i| (i % 251) as u8).collect();
    let shared = vec![
        file("big.bin", &big, Recipe::Half),
        file("shared.txt", b"the same bytes", Recipe::Fixed),
    ];
    assert!(shared[0].chunks.len() > 1);
    let (mut alpha, batch) = Lane::begin("alpha", &shared);
    apply(&root.0, &batch);
    // The block holding the Tree is damaged; Space B's batch, carrying the
    // same Tree, writes a sound copy into its own pack; then the damage is
    // undone: two sound copies in two registered packs.
    let tree = StoreObjectId::Tree(tree_of(&shared).id().clone());
    let (pack, offset) = located(&root.0, &tree);
    flip(&pack, offset);
    let (beta, batch) = Lane::begin("beta", &shared);
    apply(&root.0, &batch);
    // The Tree reads while the first copy is damaged: the second exists.
    let tree_id = tree_of(&shared).id().clone();
    let store = open(&root.0).unwrap();
    assert!(
        NativeScmReader::new(&store)
            .unwrap()
            .get_tree(&tree_id)
            .unwrap()
            .is_some()
    );
    drop(store);
    flip(&pack, offset);
    let first: Vec<i64> = {
        let connection = sql(&root.0);
        let mut statement = connection
            .prepare("SELECT pack_seq FROM cas_packs ORDER BY pack_seq")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(first.len(), 2);
    assert_fsck_clean(&root.0);
    let mut files = shared.clone();
    for step in 0..5 {
        let added = numbered(step);
        let batch = alpha.add(&mut files, added);
        apply(&root.0, &batch);
    }
    let registered = registered_packs(&root.0);
    assert!(registered.len() < 6, "{registered:?}");
    assert_eq!(packs(&root.0).len(), registered.len());
    for seq in &first {
        assert_eq!(
            count(
                &root.0,
                &format!("SELECT count(*) FROM cas_packs WHERE pack_seq={seq}")
            ),
            0,
            "pack {seq} was not consolidated"
        );
    }
    for space in [alpha.space.id(), beta.space.id()] {
        assert_answers(&root.0, &shared, space);
    }
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    for space in [alpha.space.id(), beta.space.id()] {
        assert!(reader.object_admitted_metadata(&tree, space).unwrap());
    }
    drop(reader);
    drop(store);
    assert_fsck_clean(&root.0);
}

/// A candidate whose block is damaged is left out (named in the skip file,
/// still registered, its rows untouched); the sound packs consolidate around
/// it.
#[test]
fn a_damaged_candidate_is_left_out_and_the_others_consolidate() {
    let root = TestRoot::new("consolidation-damaged");
    create(&root.0, "consolidation-damaged");
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    for _ in 0..4 {
        let batch = lane.next(&mut files);
        apply(&root.0, &batch);
    }
    assert_eq!(registered_packs(&root.0).len(), 5);
    let damaged = files[2].clone();
    let damaged_pack = flip_located(
        &root.0,
        &StoreObjectId::ChunkRaw(damaged.chunks[0].id().clone()),
    );
    let damaged_name = damaged_pack
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let damaged_seq: i64 = sql(&root.0)
        .query_row(
            "SELECT pack_seq FROM cas_packs WHERE name=?1",
            [&damaged_name],
            |row| row.get(0),
        )
        .unwrap();
    let rows_before = count(
        &root.0,
        &format!("SELECT count(*) FROM space_pack_admissions WHERE pack_seq={damaged_seq}"),
    );
    // A link planted at the skip file is replaced, never written through.
    let victim = root.0.join("victim.txt");
    fs::write(&victim, b"victim bytes").unwrap();
    fs::hard_link(&victim, root.0.join("metadata/consolidation-skipped")).unwrap();
    for _ in 0..3 {
        let batch = lane.next(&mut files);
        apply(&root.0, &batch);
    }
    let registered = registered_packs(&root.0);
    assert!(registered.len() < 6, "{registered:?}");
    assert!(registered.contains(&damaged_name));
    assert_eq!(packs(&root.0).len(), registered.len());
    assert!(packs(&root.0).contains(&damaged_pack));
    assert_eq!(
        count(
            &root.0,
            &format!("SELECT count(*) FROM space_pack_admissions WHERE pack_seq={damaged_seq}"),
        ),
        rows_before
    );
    let skipped = fs::read_to_string(root.0.join("metadata/consolidation-skipped")).unwrap();
    assert_eq!(
        skipped.lines().collect::<Vec<_>>(),
        vec![damaged_name.as_str()]
    );
    assert_eq!(fs::read(&victim).unwrap(), b"victim bytes");
    // Every other file reads and stays admitted; the damaged chunk is
    // corruption, never absence.
    let sound: Vec<File> = files
        .iter()
        .filter(|file| file.name != damaged.name)
        .cloned()
        .collect();
    assert_answers(&root.0, &sound, lane.space.id());
    let store = open(&root.0).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert!(reader.get_chunk(damaged.chunks[0].id()).is_err());
}

/// A malformed admission bitmap of another Space is corruption: a consolidation
/// never rewrites it into a narrower answer.
#[test]
fn a_malformed_bitmap_of_another_space_is_never_consolidated_away() {
    let root = TestRoot::new("consolidation-malformed");
    create(&root.0, "consolidation-malformed");
    let shared = file("shared.txt", b"the same bytes", Recipe::Fixed);
    let mut files = vec![shared.clone()];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let (lane_b, batch) = Lane::begin("beta", &[]);
    repository.apply_batch(&batch).unwrap();
    let chunk = shared.chunks[0].clone();
    repository
        .apply_batch(&admitting(
            "beta-chunk",
            lane_b.space.id(),
            vec![CanonicalObject::ChunkRaw(chunk.clone())],
        ))
        .unwrap();
    drop(repository);
    // B's bitmap loses its last byte (written directly, as damage would).
    let (seq, bitmap): (i64, Vec<u8>) = sql(&root.0)
        .query_row(
            "SELECT pack_seq, bitmap FROM space_pack_admissions WHERE space_id=?1",
            [lane_b.space.id().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let damaged = if bitmap.len() > 1 {
        bitmap[..bitmap.len() - 1].to_vec()
    } else {
        vec![bitmap[0], 0, 0]
    };
    sql(&root.0)
        .execute(
            "UPDATE space_pack_admissions SET bitmap=?1 WHERE space_id=?2 AND pack_seq=?3",
            rusqlite::params![damaged, lane_b.space.id().as_str(), seq],
        )
        .unwrap();
    let mut repository = NativeScmRepository::new(&root.0);
    for step in 0..10 {
        let added = numbered(step);
        let batch = lane.add(&mut files, added);
        repository.apply_batch(&batch).unwrap();
    }
    // B's damaged row is still there, unchanged, and still answers as
    // corruption; A's files all read.
    let still: Vec<u8> = sql(&root.0)
        .query_row(
            "SELECT bitmap FROM space_pack_admissions WHERE space_id=?1 AND pack_seq=?2",
            rusqlite::params![lane_b.space.id().as_str(), seq],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(still, damaged);
    // The other packs still consolidated around it, and later sessions leave it
    // out without trying it again.
    assert!(registered_packs(&root.0).len() < 6);
    let skipped = fs::read_to_string(root.0.join("metadata/consolidation-skipped")).unwrap();
    let damaged_pack: String = sql(&root.0)
        .query_row(
            "SELECT name FROM cas_packs WHERE pack_seq=?1",
            [seq],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        skipped.lines().collect::<Vec<_>>(),
        vec![damaged_pack.as_str()]
    );
    assert_eq!(packs(&root.0).len(), registered_packs(&root.0).len());
    assert!(
        repository
            .object_admitted_metadata(
                &StoreObjectId::ChunkRaw(chunk.id().clone()),
                lane_b.space.id()
            )
            .is_err()
    );
    drop(repository);
    assert_answers(&root.0, &files, lane.space.id());
}

/// A general failure is retried by the next batch; after two in a row,
/// consolidation pauses (as git pauses its automatic gc after a failure), and
/// the batches themselves keep succeeding.
#[test]
fn repeated_general_failures_pause_consolidation() {
    let root = TestRoot::new("consolidation-pause");
    create(&root.0, "consolidation-pause");
    let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    apply(&root.0, &batch);
    for _ in 0..4 {
        let batch = lane.next(&mut files);
        apply(&root.0, &batch);
    }
    let note = root.0.join("metadata/consolidation-failed");
    // Each batch publishes its own pack, then its consolidation fails.
    let failing = || {
        NativeScmRepository::with_cas_fault_injector(
            &root.0,
            Arc::new(FailAt::passages(
                CasFaultPoint::AfterPackPublication,
                2..=u64::MAX,
            )),
        )
    };
    for failures in 1..=2 {
        let batch = lane.next(&mut files);
        failing().apply_batch(&batch).unwrap();
        let text = fs::read_to_string(&note).unwrap();
        assert!(text.starts_with(&format!("{failures} ")), "{text}");
    }
    let registered = registered_packs(&root.0).len();
    assert!(registered >= 6);
    // Paused: a sound batch does not consolidate.
    let batch = lane.next(&mut files);
    apply(&root.0, &batch);
    assert_eq!(registered_packs(&root.0).len(), registered + 1);
    // Once the pause is over (the note removed here), it consolidates and
    // forgets the failures.
    fs::remove_file(&note).unwrap();
    let batch = lane.next(&mut files);
    apply(&root.0, &batch);
    assert!(registered_packs(&root.0).len() < 6);
    assert!(!note.exists());
    assert_answers(&root.0, &files, lane.space.id());
    assert_fsck_clean(&root.0);
}

/// A consolidation stopped after publishing its pack, or after its
/// registration commit, leaves a consistent Store: everything reads, and
/// the next exclusive session removes the files nothing registers.
#[test]
fn a_stopped_consolidation_leaves_a_consistent_store() {
    for stop in ["after publication", "after commit"] {
        let root = TestRoot::new("consolidation-stop");
        create(&root.0, "consolidation-stop");
        let mut files = vec![file("first.txt", b"first", Recipe::Fixed)];
        let (mut lane, batch) = Lane::begin("alpha", &files);
        apply(&root.0, &batch);
        for _ in 0..4 {
            let batch = lane.next(&mut files);
            apply(&root.0, &batch);
        }
        assert_eq!(registered_packs(&root.0).len(), 5);
        // The sixth batch registers its pack, then consolidates and stops.
        let batch = lane.next(&mut files);
        let mut faulty = match stop {
            "after publication" => NativeScmRepository::with_cas_fault_injector(
                &root.0,
                Arc::new(FailAt::passages(CasFaultPoint::AfterPackPublication, 2..=2)),
            ),
            _ => NativeScmRepository::with_fault_injector(
                &root.0,
                Arc::new(FailAt::always(
                    RepositoryFaultPoint::AfterConsolidationCommit,
                )),
            ),
        };
        // Best effort: the batch itself succeeded.
        faulty.apply_batch(&batch).unwrap();
        drop(faulty);
        let registered = registered_packs(&root.0).len();
        let on_disk = packs(&root.0).len();
        match stop {
            // The consolidated pack is published but never registered.
            "after publication" => assert_eq!((registered, on_disk), (6, 7), "{stop}"),
            // Registered, the retired files not yet removed.
            _ => assert!(registered < 6 && on_disk > registered, "{stop}"),
        }
        assert_answers(&root.0, &files, lane.space.id());
        // The next session removes the unregistered files (and consolidates
        // if still due).
        let batch = lane.next(&mut files);
        apply(&root.0, &batch);
        assert!(registered_packs(&root.0).len() < 6, "{stop}");
        assert_eq!(
            packs(&root.0).len(),
            registered_packs(&root.0).len(),
            "{stop}"
        );
        assert_answers(&root.0, &files, lane.space.id());
        assert_fsck_clean(&root.0);
    }
}
