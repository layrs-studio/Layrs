//! What fsck reports of packs.
use super::*;

/// What a healthy Store holds never stops its inspection, however few findings
/// may be reported: here a Tree of 20,000 long names, 7 MB once decoded.
#[test]
fn a_healthy_store_is_checked_to_the_end() {
    let root = TestRoot::new("large-healthy");
    create(&root.0, "large-healthy");
    let (lane, batch) = Lane::begin("large-healthy", &[]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // Every entry names one File the batch carries too.
    let shared = file("shared.txt", b"shared", Recipe::Fixed);
    let prefix = "p".repeat(200);
    let entries = (0..20_000)
        .map(|n| {
            TreeEntry::new(
                RepoPathComponent::parse(format!("{prefix}{n:05}")).unwrap(),
                TreeEntryTarget::file(shared.manifest.file_id().clone()),
                false,
            )
        })
        .collect();
    let tree = Tree::new(entries).unwrap();
    let mut objects = file_objects(std::slice::from_ref(&shared));
    objects.push(CanonicalObject::Tree(tree));
    repository
        .apply_batch(&admitting("large-healthy-tree", lane.space.id(), objects))
        .unwrap();
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions { max_findings: 1 }).unwrap();
    assert!(report.is_clean(), "{:#?}", report.findings);
    // No Step holds the Tree, nor the manifest and chunk of its File.
    assert_eq!(report.gc_reachability.unreachable_count, 3);
}

/// A pack the system refuses to read may be sound: the check says that it is
/// incomplete, not that the pack is damaged. Here a folder has its name.
#[test]
fn a_pack_that_cannot_be_read_leaves_the_check_incomplete() {
    let root = TestRoot::new("unreadable");
    create(&root.0, "unreadable");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("unreadable", &files);
    apply(&root.0, &batch);
    lose_pack(&root.0, 0);
    let lost = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(!lost.is_truncated());

    let pack = registered_packs(&root.0).remove(0);
    fs::create_dir(root.0.join("objects/packs").join(pack)).unwrap();
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    let codes: Vec<_> = report.findings.iter().map(|finding| finding.code).collect();
    assert_eq!(
        codes,
        [FsckFindingCode::CasUnreadable],
        "{:#?}",
        report.findings
    );
    assert!(report.is_truncated());
}

/// Beside a lost pack, the audit's derived tables miss what it held: a Step
/// parent, admission bits, the current View it held are unknown, not missing.
/// Either pack lost, fsck names only the pack.
#[test]
fn beside_a_lost_pack_fsck_reports_only_the_pack() {
    for lost in [0, 1] {
        let root = TestRoot::new("lost-history");
        create(&root.0, "lost-history");
        let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
        let (mut lane, batch) = Lane::begin("lost-history", &files);
        let first = Step::new(vec![], tree_of(&files).id().clone()).unwrap();
        let mut repository = NativeScmRepository::new(&root.0);
        repository.apply_batch(&batch).unwrap();
        let more = vec![files[0].clone(), file("b.txt", b"beta", Recipe::Fixed)];
        let carried = file_objects(&more[1..]);
        repository
            .apply_batch(&lane.capture_on(&more, carried, vec![first.id().clone()]))
            .unwrap();
        drop(repository);
        assert_fsck_clean(&root.0);
        lose_pack(&root.0, lost);
        assert_only_one_damage(&root.0);
    }
}

/// A record whose pack is lost and that another Space carries again is
/// readable, but its admission bits to the first Space were in the lost pack:
/// unknown, not absent.
#[test]
fn a_record_carried_again_elsewhere_keeps_its_lost_admissions_unknown() {
    let root = TestRoot::new("lost-admission");
    create(&root.0, "lost-admission");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (mut lane, batch) = Lane::begin("first", &files);
    let first = Step::new(vec![], tree_of(&files).id().clone()).unwrap();
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // A child in the first Space, in its own pack: its parent's admission
    // to that Space stays in the first pack.
    let more = vec![files[0].clone(), file("b.txt", b"beta", Recipe::Fixed)];
    let carried = file_objects(&more[1..]);
    repository
        .apply_batch(&lane.capture_on(&more, carried, vec![first.id().clone()]))
        .unwrap();
    drop(repository);
    lose_pack(&root.0, 0);
    // Another Space carries the same Tree and Step again.
    let (_other, batch) = Lane::begin("second", &files);
    apply(&root.0, &batch);
    assert!(
        NativeScmReader::new(&open(&root.0).unwrap())
            .unwrap()
            .get_step(first.id())
            .unwrap()
            .is_some()
    );
    assert_only_one_damage(&root.0);
}

/// Fsck sizes and reads a binary Tree through its sound copy when the first one
/// is damaged, as reads do. A later Step names the Tree as its root: fsck
/// reports the damaged copy, never the Tree missing.
#[test]
fn fsck_reads_a_tree_through_its_sound_copy() {
    let root = TestRoot::new("tree-two-copies");
    create(&root.0, "tree-two-copies");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("tree-two-copies", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    // The empty Tree, alone in its pack (it names nothing, so no closure
    // reads the damaged block).
    let tree = Tree::new(vec![]).unwrap();
    repository
        .apply_batch(&carrying(
            "tree-two-copies-one",
            vec![CanonicalObject::Tree(tree.clone())],
        ))
        .unwrap();
    drop(repository);
    let damaged = flip_located(&root.0, &StoreObjectId::Tree(tree.id().clone()));
    forget_loaded_packs();
    // A damaged copy never blocks a write: the Tree is stored again, with
    // a new Step naming it as root.
    let mut repository = NativeScmRepository::new(&root.0);
    let step = Step::new(vec![], tree.id().clone()).unwrap();
    repository
        .apply_batch(&carrying(
            "tree-two-copies-again",
            vec![
                CanonicalObject::Tree(tree.clone()),
                CanonicalObject::Step(step),
            ],
        ))
        .unwrap();
    assert_eq!(repository.get_tree(tree.id()).unwrap(), Some(tree.clone()));
    drop(repository);
    forget_loaded_packs();
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    let damaged = damaged.file_name().unwrap().to_string_lossy().into_owned();
    let tree_id = tree.id().to_string();
    for finding in &report.findings {
        let names_tree = finding.object_id.as_deref() == Some(tree_id.as_str())
            || finding.message.contains(&tree_id[7..]);
        assert!(
            !names_tree
                || (finding.code == FsckFindingCode::CasCorruption
                    && finding
                        .path
                        .as_ref()
                        .is_some_and(|path| path.to_string_lossy().contains(&damaged))),
            "only the damaged copy is reported for the Tree: {finding:#?}"
        );
    }
}

#[test]
fn fsck_reports_a_damaged_copy_that_a_sound_duplicate_hides() {
    let root = TestRoot::new("duplicate");
    create(&root.0, "duplicate");
    let shared = file("shared.txt", b"bytes stored twice", Recipe::Fixed);
    let (_alpha, batch) = Lane::begin("alpha", std::slice::from_ref(&shared));
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let chunk = shared.chunks[0].clone();
    let chunk_object = StoreObjectId::ChunkRaw(chunk.id().clone());
    let damaged_pack = flip_located(&root.0, &chunk_object);
    // A later batch carrying the chunk finds its registered copy damaged
    // and writes a sound one into its own pack.
    let (beta, batch) = Lane::begin("beta", &[]);
    repository.apply_batch(&batch).unwrap();
    let alone = admitting(
        "beta-chunk",
        beta.space.id(),
        vec![CanonicalObject::ChunkRaw(chunk.clone())],
    );
    repository.apply_batch(&alone).unwrap();
    assert_eq!(
        repository.get_chunk(chunk.id()).unwrap().as_ref(),
        Some(&chunk)
    );
    drop(repository);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report.findings.iter().any(|finding| {
            finding.code == FsckFindingCode::CasCorruption
                && finding.object_id.as_deref() == Some(chunk_object.as_str())
                && finding.path.as_deref() == Some(damaged_pack.as_path())
        }),
        "{:#?}",
        report.findings
    );
}

#[test]
fn audits_reread_pack_metadata_damaged_after_this_process_cached_it() {
    let root = TestRoot::new("stale-cache");
    create(&root.0, "stale-cache");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("stale-cache", &files);
    apply(&root.0, &batch);
    // This process loads and caches the pack's metadata.
    let repository = NativeScmRepository::new(&root.0);
    assert!(
        repository
            .get_chunk(files[0].chunks[0].id())
            .unwrap()
            .is_some()
    );
    drop(repository);
    // Damage the metadata without changing the pack's length.
    let pack = packs(&root.0).remove(0);
    let length = fs::metadata(&pack).unwrap().len();
    flip(&pack, length - 8 - 3);
    assert_eq!(fs::metadata(&pack).unwrap().len(), length);
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == FsckFindingCode::CasCorruption),
        "{:#?}",
        report.findings
    );
}

/// What a Space admits is closed: whichever admission is lost, fsck reports it.
/// The other Space that admits the same objects makes up for none.
#[test]
fn every_lost_admission_is_reported() {
    let root = TestRoot::new("lost-admission");
    create(&root.0, "lost-admission");
    let halves = noise(MIB, 3);
    let files = vec![
        file("a.txt", b"alpha", Recipe::Fixed),
        file("b.bin", &halves, Recipe::Half),
        file("c.txt", b"gamma", Recipe::Whole),
    ];
    for space in ["alpha", "beta"] {
        apply(&root.0, &Lane::begin(space, &files).1);
    }
    assert_fsck_clean(&root.0);
    let rows: Vec<(i64, Vec<u8>)> = sql(&root.0)
        .prepare("SELECT pack_seq, bitmap FROM space_pack_admissions WHERE space_id='space:beta'")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let admit = |pack: i64, bitmap: &[u8]| {
        sql(&root.0)
            .execute(
                "UPDATE space_pack_admissions SET bitmap=?1
                 WHERE space_id='space:beta' AND pack_seq=?2",
                rusqlite::params![bitmap, pack],
            )
            .unwrap();
    };
    let mut admitted = 0;
    for (pack, bitmap) in &rows {
        for bit in 0..bitmap.len() * 8 {
            let mut lost = bitmap.clone();
            lost[bit / 8] &= !(1 << (bit % 8));
            if lost != *bitmap {
                admitted += 1;
                admit(*pack, &lost);
                let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
                assert!(!report.is_clean(), "admission {bit} of pack {pack}");
            }
        }
        admit(*pack, bitmap);
    }
    // Four chunks, three manifests, a Tree, a Step and a View.
    assert_eq!(admitted, 10);
    assert_fsck_clean(&root.0);
}

/// History records are never admitted; fsck reports a bitmap that admits one.
#[test]
fn fsck_reports_an_admitted_history_record() {
    let root = TestRoot::new("history-bit");
    create(&root.0, "history-bit");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (_lane, batch) = Lane::begin("history-bit", &files);
    apply(&root.0, &batch);
    assert_fsck_clean(&root.0);
    {
        let connection = sql(&root.0);
        let (space, seq, bitmap): (String, i64, Vec<u8>) = connection
            .query_row(
                "SELECT space_id, pack_seq, bitmap FROM space_pack_admissions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        // A file record is two logical objects: its chunk and its manifest.
        let entries: usize = read_pack(&fs::read(&packs(&root.0)[0]).unwrap())
            .1
            .iter()
            .map(|record| if record.kind == 10 { 2 } else { 1 })
            .sum();
        // Every in-range bit: the pack's history records among them.
        let mut full = vec![0xff_u8; bitmap.len()];
        if entries % 8 != 0 {
            let last = full.len() - 1;
            full[last] = (1_u8 << (entries % 8)) - 1;
        }
        connection
            .execute(
                "UPDATE space_pack_admissions SET bitmap=?1 WHERE space_id=?2 AND pack_seq=?3",
                rusqlite::params![full, space, seq],
            )
            .unwrap();
    }
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.message.contains("admits a history record")),
        "{:#?}",
        report.findings
    );
}

/// fsck checks every reference those foreign keys guarded: a View naming a
/// Layer whose row is gone is reported.
#[test]
fn fsck_reports_a_view_naming_a_missing_layer() {
    let root = TestRoot::new("missing-layer");
    create(&root.0, "missing-layer");
    let files = vec![file("a.txt", b"alpha", Recipe::Fixed)];
    let (lane, batch) = Lane::begin("missing-layer", &files);
    apply(&root.0, &batch);
    assert_fsck_clean(&root.0);
    {
        let connection = sql(&root.0);
        connection.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        connection
            .execute(
                "DELETE FROM layers WHERE layer_id=?1",
                [lane.layer.id().as_str()],
            )
            .unwrap();
    }
    let report = fsck_existing(&root.0, FsckOptions::default()).unwrap();
    assert!(
        report
            .findings
            .iter()
            .any(|finding| finding.code == FsckFindingCode::ForeignKeyViolation),
        "{:#?}",
        report.findings
    );
}

/// fsck checks every readable pack's keys row against its index: a missing row,
/// or one that does not check, is reported.
#[test]
fn fsck_reports_a_missing_or_altered_keys_row() {
    let root = TestRoot::new("keys-fsck");
    create(&root.0, "keys-fsck");
    let files = vec![
        file("a.txt", b"alpha", Recipe::Whole),
        file("b.txt", b"beta beta", Recipe::Fixed),
    ];
    let (_lane, batch) = Lane::begin("keys-fsck", &files);
    apply(&root.0, &batch);
    assert_fsck_clean(&root.0);
    let keys_findings = |root: &Path| -> Vec<String> {
        fsck_existing(root, FsckOptions::default())
            .unwrap()
            .findings
            .into_iter()
            .filter(|finding| finding.code == FsckFindingCode::CasPackKeysMismatch)
            .map(|finding| finding.message)
            .collect()
    };
    sql(&root.0)
        .execute("UPDATE cas_pack_keys SET key_count = key_count + 1", [])
        .unwrap();
    assert_eq!(keys_findings(&root.0), vec!["keys row checksum differs"]);
    sql(&root.0)
        .execute("DELETE FROM cas_pack_keys", [])
        .unwrap();
    assert_eq!(
        keys_findings(&root.0),
        vec!["registered pack has no keys row"]
    );
}
