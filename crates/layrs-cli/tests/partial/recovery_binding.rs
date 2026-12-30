//! Recovery refuses the partial checkout of an earlier Layrs, and says what to do.
use super::*;
use std::collections::BTreeMap;

fn earlier_schema() -> Fixture {
    let (fixture, store) = Fixture::new();
    drop(store);
    rusqlite::Connection::open(fixture.root.join(".layrs/metadata/projection.sqlite3"))
        .unwrap()
        .execute_batch("PRAGMA user_version=6;")
        .unwrap();
    fixture
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut result = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            assert!(
                !kind.is_symlink(),
                "fixture must not traverse external content"
            );
            if kind.is_dir() {
                pending.push(entry.path());
            } else {
                assert!(kind.is_file());
                result.insert(
                    entry.path().strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    result
}

fn assert_refused_unchanged(
    fixture: &Fixture,
    result: &Value,
    before: &BTreeMap<PathBuf, Vec<u8>>,
) {
    let message = result["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("earlier Layrs") && message.contains("publish the work"),
        "{message}"
    );
    // Every byte of the database and of the marker, and no new file beside them.
    assert_eq!(&files(&fixture.root), before);
}

#[test]
fn cancel_reservation_refuses_an_earlier_schema_unchanged() {
    let fixture = earlier_schema();
    let nested = fixture.root.join("nested");
    fs::create_dir(&nested).unwrap();
    let before = files(&fixture.root);
    // Exercise cancellation's ancestor discovery: it must not open normally.
    let result = fixture.run(
        &[
            "--space",
            text(&nested),
            "partial",
            "offline",
            "cancel-reservation",
        ],
        false,
    );
    assert_refused_unchanged(&fixture, &result, &before);
}

#[test]
fn every_resume_refuses_an_earlier_schema_unchanged() {
    for command in [
        "resume-installation",
        "resume-namespace",
        "resume-refresh",
        "resume-restore",
        "resume-rebase",
    ] {
        let fixture = earlier_schema();
        let before = files(&fixture.root);
        let result = fixture.run(&["partial", command], false);
        assert_refused_unchanged(&fixture, &result, &before);
    }
}
