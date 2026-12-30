//! A `room merge` killed between the Weave it accepted and the Room's record.
mod command;

use command::*;
use serde_json::Value;
use std::{fs, path::Path};

#[test]
fn a_weave_the_room_never_recorded_is_found_below_the_target_head() {
    let root = TempDir::best_effort("interrupted-merge");
    let project = root.join("project");
    fs::create_dir(&project).unwrap();
    fs::write(project.join("ours.txt"), b"a\n").unwrap();
    fs::write(project.join("theirs.txt"), b"b\n").unwrap();
    run(&project, &["init", "Rooms"], true);
    let room = root.join("room");
    let folder = room.to_str().unwrap();
    run(
        &project,
        &["room", "new", "side", "--physical", "--dir", folder],
        true,
    );
    fs::write(room.join("theirs.txt"), b"the Room's\n").unwrap();
    run(&room, &["room", "step"], true);
    fs::write(project.join("ours.txt"), b"the project's\n").unwrap();
    run(&project, &["step"], true);
    let merged = run(&project, &["room", "merge", "side"], true);
    assert!(merged["weave"].is_object(), "both sides moved: {merged}");

    // The state the kill leaves: the Weave in the Store, the old record.
    let record = project.join(".layrs/rooms/side.json");
    let mut stale: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    stale.as_object_mut().unwrap().remove("mergedStepId");
    fs::write(&record, serde_json::to_vec(&stale).unwrap()).unwrap();

    let again = run(&project, &["room", "merge", "side"], true);
    assert_eq!(again["merged"], false, "nothing new to merge: {again}");
    run(&project, &["room", "drop", "side"], true);
}

/// A fast-forward that fails part way leaves each path it writes as it was or
/// already merged, and says so. Run again, it finishes, and still refuses to
/// write over anything else.
#[cfg(unix)]
#[test]
fn a_fast_forward_that_fails_part_way_is_finished_by_the_next_one() {
    use std::os::unix::fs::PermissionsExt;
    let root = TempDir::best_effort("interrupted-fast-forward");
    let project = root.directory("project");
    for (path, content) in [
        ("untouched.txt", "base\n"),
        ("moved-aside.txt", "base\n"),
        ("removed/file.txt", "base\n"),
        ("becomes-a-file/file.txt", "base\n"),
        ("becomes-a-folder", "base\n"),
        ("locked/file.txt", "base\n"),
    ] {
        write(&project, path, content);
    }
    run(&project, &["init", "Rooms"], true);
    let room = root.join("room");
    run(
        &project,
        &["room", "new", "side", "--physical", "--dir", text(&room)],
        true,
    );
    for folder in ["removed", "becomes-a-file"] {
        fs::remove_dir_all(room.join(folder)).unwrap();
    }
    fs::remove_file(room.join("becomes-a-folder")).unwrap();
    let merged = [
        ("untouched.txt", "merged\n"),
        ("moved-aside.txt", "merged\n"),
        ("added/file.txt", "merged\n"),
        ("becomes-a-file", "merged\n"),
        ("becomes-a-folder/file.txt", "merged\n"),
        ("locked/added.txt", "merged\n"),
    ];
    for (path, content) in merged {
        write(&room, path, content);
    }
    run(&room, &["room", "step"], true);

    // It stops at the file it cannot create, the originals moved and the files
    // before that one installed.
    let lock = |mode| {
        let locked = fs::Permissions::from_mode(mode);
        fs::set_permissions(project.join("locked"), locked).unwrap();
    };
    lock(0o555);
    let failed = run(&project, &["room", "merge", "side"], false);
    lock(0o755);
    let message = failed["message"].as_str().unwrap();
    assert!(
        message.contains("partly updated: run the operation again"),
        "{message}"
    );
    assert_eq!(read(&project, "becomes-a-file"), "merged\n");
    assert_eq!(read(&project, "moved-aside.txt"), "base\n");
    assert_eq!(attempts(&project), 0);

    write(&project, "untouched.txt", "the user's\n");
    let refused = run(&project, &["room", "merge", "side"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("overwritten: untouched.txt.") && message.contains("`layrs step`"),
        "{message}"
    );
    assert_eq!(read(&project, "untouched.txt"), "the user's\n");

    write(&project, "untouched.txt", "base\n");
    run(&project, &["room", "merge", "side"], true);
    for (path, content) in merged {
        assert_eq!(read(&project, path), content, "{path}");
    }
    assert!(!project.join("removed").exists());
    assert_eq!(run(&project, &["status"], true)["dirty"], false);
    assert_eq!(attempts(&project), 0);
}

#[cfg(unix)]
fn attempts(project: &Path) -> usize {
    let backups = project.join(".layrs/metadata/repair-backups");
    fs::read_dir(backups).unwrap().count()
}

/// A tracked file that is missing with no trace of an interrupted fast-forward
/// was removed by the user: nothing brings it back.
#[test]
fn a_fast_forward_refuses_to_bring_back_a_removed_file() {
    let root = TempDir::best_effort("fast-forward-over-a-removal");
    let project = root.directory("project");
    write(&project, "removed.txt", "base\n");
    write(&project, "other.txt", "base\n");
    run(&project, &["init", "Rooms"], true);
    let room = root.join("room");
    run(
        &project,
        &["room", "new", "side", "--physical", "--dir", text(&room)],
        true,
    );
    write(&room, "removed.txt", "the Room's\n");
    write(&room, "other.txt", "the Room's\n");
    run(&room, &["room", "step"], true);

    fs::remove_file(project.join("removed.txt")).unwrap();
    let refused = run(&project, &["room", "merge", "side"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("overwritten: removed.txt."), "{message}");
    assert!(!project.join("removed.txt").exists());
    assert_eq!(read(&project, "other.txt"), "base\n");
}

fn write(root: &Path, path: &str, content: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, content).unwrap();
}

fn read(root: &Path, path: &str) -> String {
    fs::read_to_string(root.join(path)).unwrap()
}
