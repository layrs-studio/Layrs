use super::super::capture::CAPTURE_CHUNK_BYTES;
use super::*;
use std::io::Write;

struct RefuseCommit;
impl CaptureFaults for RefuseCommit {
    fn check(&self, point: CapturePoint) -> io::Result<()> {
        if point == CapturePoint::BeforeCommit {
            Err(io::Error::other("interrupted before commit"))
        } else {
            Ok(())
        }
    }
}

#[test]
fn large_capture_streams_immutable_chunks_and_rolls_back_atomically() {
    let (fixture, store) = super::capture::ready(false);
    let path = fixture.0.join("a.txt");
    let mut input = fs::File::create(&path).unwrap();
    let block = vec![0x5au8; CAPTURE_CHUNK_BYTES];
    for _ in 0..17 {
        input.write_all(&block).unwrap();
    }
    input.write_all(b"tail").unwrap();
    drop(input);
    let expected = FileId::from_bytes(&fs::read(&path).unwrap());
    assert!(store.capture_patch_with_faults(1, &RefuseCommit).is_err());
    assert!(store.latest_captured_patch().unwrap().is_none());
    let db =
        rusqlite::Connection::open(fixture.0.join(".layrs/metadata/projection.sqlite3")).unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM projection_capture_chunks", [], |r| {
            r.get::<_, u64>(0)
        })
        .unwrap(),
        0
    );
    drop(db);
    let captured = store.capture_patch(1).unwrap();
    assert_eq!(
        captured.changes[0].replacement.as_ref().unwrap().file_id,
        expected
    );
    let repo_path = RepoPath::parse("a.txt").unwrap();
    let manifest = store
        .captured_file_manifest(captured.sequence, &repo_path)
        .unwrap();
    assert_eq!(manifest.file_id(), &expected);
    assert_eq!(manifest.byte_length(), 17 * CAPTURE_CHUNK_BYTES as u64 + 4);
    assert_eq!(manifest.chunks().len(), 18);
    let mut chunk = Vec::new();
    let verified = store
        .verify_captured_file(captured.sequence, &repo_path)
        .unwrap();
    store
        .read_verified_captured_chunk(&verified, 17, &mut chunk)
        .unwrap();
    assert_eq!(chunk, b"tail");
    fs::write(&path, b"subsequent edit").unwrap();
    let reopened = ProjectionStore::open(&fixture.0).unwrap();
    let mut restored = Vec::new();
    reopened
        .write_captured_file(captured.sequence, &repo_path, &mut restored)
        .unwrap();
    assert_eq!(FileId::from_bytes(&restored), expected);
    assert_eq!(restored.len() as u64, manifest.byte_length());
    let db =
        rusqlite::Connection::open(fixture.0.join(".layrs/metadata/projection.sqlite3")).unwrap();
    db.execute(
        "UPDATE projection_capture_chunks SET bytes=X'00' WHERE file_id=?1 AND ordinal=0",
        [expected.as_str()],
    )
    .unwrap();
    drop(db);
    assert!(reopened.captured_patch(captured.sequence).is_err());
    assert!(
        reopened
            .verify_captured_file(captured.sequence, &repo_path)
            .is_err()
    );
}

#[test]
fn an_empty_file_is_captured_and_missed_when_its_row_is_gone() {
    let (fixture, store) = super::capture::ready(false);
    fs::write(fixture.0.join("a.txt"), b"").unwrap();
    let captured = store.capture_patch(1).unwrap();
    let path = RepoPath::parse("a.txt").unwrap();
    let mut out = Vec::new();
    store
        .write_captured_file(captured.sequence, &path, &mut out)
        .unwrap();
    assert!(out.is_empty());
    let check = store.fsck().unwrap();
    assert_eq!((check.captured_files, check.captured_bytes), (1, 0));
    let db =
        rusqlite::Connection::open(fixture.0.join(".layrs/metadata/projection.sqlite3")).unwrap();
    db.execute("DELETE FROM projection_capture_chunks", [])
        .unwrap();
    drop(db);
    assert!(store.captured_patch(captured.sequence).is_err());
}
