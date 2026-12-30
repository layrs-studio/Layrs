//! What each Space admits, and what proves a File admitted.
use super::*;

#[test]
fn spaces_sharing_bytes_keep_exact_admissions_and_bitmaps_only_grow() {
    let root = TestRoot::new("spaces");
    create(&root.0, "spaces");
    let shared = file("shared.txt", b"the same bytes", Recipe::Fixed);
    let other = file("other.txt", b"only in A", Recipe::Fixed);
    let (lane_a, batch) = Lane::begin("alpha", &[shared.clone(), other.clone()]);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let bitmap = |space: &str| -> Vec<u8> {
        sql(&root.0)
            .query_row(
                "SELECT bitmap FROM space_pack_admissions WHERE space_id=?1 ORDER BY pack_seq LIMIT 1",
                [space],
                |row| row.get(0),
            )
            .unwrap()
    };
    let before = bitmap(lane_a.space.id().as_str());

    // Space B is created empty, then admits only the shared chunk: the
    // bytes are not written again and the manifest is not admitted to B.
    let (lane_b, batch) = Lane::begin("beta", &[]);
    repository.apply_batch(&batch).unwrap();
    let chunk = shared.chunks[0].clone();
    let alone = admitting(
        "beta-chunk",
        lane_b.space.id(),
        vec![CanonicalObject::ChunkRaw(chunk.clone())],
    );
    repository.apply_batch(&alone).unwrap();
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
    assert!(
        repository
            .object_admitted_to_space(&chunk_object, lane_b.space.id())
            .unwrap()
    );
    assert!(
        repository
            .object_admitted_metadata(&chunk_object, lane_a.space.id())
            .unwrap()
    );
    assert!(
        repository
            .object_admitted_metadata(&manifest_object, lane_a.space.id())
            .unwrap()
    );
    let other_object = StoreObjectId::FileManifest(other.manifest.id().clone());
    assert!(
        !repository
            .object_admitted_metadata(&other_object, lane_b.space.id())
            .unwrap()
    );
    // A chunk admitted alone closes no File: only A's Files are closed.
    let both = [shared.clone(), other.clone()];
    assert_closure_matches(&root.0, &both, lane_b.space.id());
    assert_closure_matches(&root.0, &both, lane_a.space.id());
    {
        let store = open(&root.0).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let ids = [shared.manifest.file_id(), other.manifest.file_id()];
        assert!(
            reader
                .files_durably_closed_metadata(ids, lane_b.space.id())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            reader
                .files_durably_closed_metadata(ids, lane_a.space.id())
                .unwrap()
                .len(),
            2
        );
    }
    // B's admission lives in A's pack (bytes shared), A's bits unchanged.
    let first_pack: i64 = sql(&root.0)
        .query_row("SELECT min(pack_seq) FROM cas_packs", [], |row| row.get(0))
        .unwrap();
    let b_rows: Vec<i64> = {
        let connection = sql(&root.0);
        let mut statement = connection
            .prepare("SELECT pack_seq FROM space_pack_admissions WHERE space_id=?1")
            .unwrap();
        statement
            .query_map([lane_b.space.id().as_str()], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert!(b_rows.contains(&first_pack));
    assert_eq!(bitmap(lane_a.space.id().as_str()), before);

    // Later admissions to A only OR bits in.
    let mut lane_a = lane_a;
    let added = file("added.txt", b"new in A", Recipe::Fixed);
    let carried = file_objects(std::slice::from_ref(&added));
    let batch = lane_a.capture(&[shared.clone(), other.clone(), added], carried);
    repository.apply_batch(&batch).unwrap();
    let after = bitmap(lane_a.space.id().as_str());
    assert_eq!(after.len(), before.len());
    assert!(
        before
            .iter()
            .zip(&after)
            .all(|(old, new)| old & new == *old)
    );
    drop(repository);
    assert_fsck_clean(&root.0);
}

#[test]
fn a_step_with_new_content_proves_its_other_files_by_existence() {
    let root = TestRoot::new("existence-step");
    create(&root.0, "existence-step");
    let mut files = vec![
        file("a.txt", b"alpha", Recipe::Fixed),
        file("b.txt", b"beta", Recipe::Fixed),
    ];
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let added = file("c.txt", b"gamma", Recipe::Fixed);
    let carried = file_objects(std::slice::from_ref(&added));
    files.push(added);
    let before = existence_proofs_on_this_thread();
    repository
        .apply_batch(&lane.capture(&files, carried))
        .unwrap();
    assert_eq!(existence_proofs_on_this_thread() - before, 2);
    drop(repository);
    assert_closure_matches(&root.0, &files, lane.space.id());
}

/// In a folder of many files, the parent Step's Tree proves the files a
/// Step keeps; one it does not name is still asked for.
#[test]
fn a_step_in_a_large_folder_is_proven_by_its_parent_tree() {
    let root = TestRoot::new("parent-tree");
    create(&root.0, "parent-tree");
    let mut files = many(40, Recipe::Fixed);
    let (mut lane, batch) = Lane::begin("alpha", &files);
    let mut repository = NativeScmRepository::new(&root.0);
    repository.apply_batch(&batch).unwrap();
    let first = Step::new(vec![], tree_of(&files).id().clone()).unwrap();
    files[7] = file(&files[7].name, b"edited", Recipe::Fixed);
    let carried = file_objects(&files[7..8]);
    let batch = lane.capture_on(&files, carried, vec![first.id().clone()]);
    let before = existence_proofs_on_this_thread();
    repository.apply_batch(&batch).unwrap();
    assert_eq!(existence_proofs_on_this_thread() - before, 39);
    // A File no Store object holds, beside 39 its parent proves.
    let second = Step::new(vec![first.id().clone()], tree_of(&files).id().clone()).unwrap();
    files[9] = file(&files[9].name, b"never stored", Recipe::Fixed);
    let batch = lane.capture_on(&files, Vec::new(), vec![second.id().clone()]);
    assert!(matches!(
        repository.apply_batch(&batch),
        Err(StoreError::AdmissionRejected { .. })
    ));
}
