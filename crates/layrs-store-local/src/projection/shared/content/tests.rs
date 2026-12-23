use super::*;

#[test]
fn manifest_reads_are_exact_and_never_turn_corruption_into_absence() {
    let c = Connection::open_in_memory().unwrap();
    c.execute_batch(SQL).unwrap();
    let chunk = Chunk::new(b"abcdef".to_vec()).unwrap();
    let manifest = FileManifest::from_chunks(
        ChunkingDescriptor::deterministic_fixed(6).unwrap(),
        std::slice::from_ref(&chunk),
    )
    .unwrap();
    let (id, file) = (manifest.id(), manifest.file_id());
    c.execute(
        "INSERT INTO manifests VALUES(?1,?2,6,?3)",
        params![
            id.as_str(),
            file.as_str(),
            canonical_json(&manifest).unwrap()
        ],
    )
    .unwrap();
    c.execute("INSERT INTO chunks VALUES(?1,6)", [chunk.id().as_str()])
        .unwrap();
    c.execute(
        "INSERT INTO manifest_chunks VALUES(?1,0,?2)",
        [id.as_str(), chunk.id().as_str()],
    )
    .unwrap();
    assert_eq!(
        read_manifest_optional(&c, id).unwrap(),
        Some(manifest.clone())
    );
    assert_eq!(read_manifest_for(&c, file).unwrap(), Some(manifest.clone()));
    let missing = FileManifestId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
    assert_eq!(read_manifest_optional(&c, &missing).unwrap(), None);
    for (corrupt, repair) in [
        (
            "UPDATE manifests SET bytes=7",
            "UPDATE manifests SET bytes=6",
        ),
        ("UPDATE chunks SET bytes=7", "UPDATE chunks SET bytes=6"),
        ("DELETE FROM manifest_chunks", ""),
    ] {
        c.execute_batch(corrupt).unwrap();
        assert!(read_manifest_optional(&c, id).is_err(), "{corrupt}");
        assert!(read_manifest_for(&c, file).is_err(), "{corrupt}");
        c.execute_batch(repair).unwrap();
    }
}
