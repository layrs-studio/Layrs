//! What a user reads when a Store cannot be used as it is: which one it is,
//! and the way out.
mod command;

use command::*;
use std::{
    fs,
    path::{Path, PathBuf},
};

fn project_with_a_room(name: &str) -> (TempDir, PathBuf, PathBuf) {
    let root = TempDir::best_effort(name);
    let (project, room) = (root.join("project"), root.join("room"));
    fs::create_dir(&project).unwrap();
    fs::write(project.join("a.txt"), b"a\n").unwrap();
    run(&project, &["init", "Refusals"], true);
    let folder = room.to_str().unwrap();
    run(
        &project,
        &["room", "new", "side", "--physical", "--dir", folder],
        true,
    );
    (root, project, room)
}

fn said(folder: &Path, command: &[&str]) -> String {
    String::from_utf8(layrs(folder, command).output().unwrap().stdout).unwrap()
}

const COMMANDS: [&[&str]; 5] = [
    &["status"],
    &["doctor"],
    &["compact"],
    &["compact", "--resume"],
    &["maintenance"],
];

#[test]
fn a_store_of_another_format_says_so_from_its_rooms_too() {
    let (_root, project, room) = project_with_a_room("other-format");
    let marker = project.join(".layrs/FORMAT");
    let former = fs::read_to_string(&marker)
        .unwrap()
        .replace("Version\":8", "Version\":7");
    fs::write(&marker, former).unwrap();
    for folder in [&project, &room] {
        for command in COMMANDS {
            let said = said(folder, command);
            assert!(
                said.contains("format 7") && said.contains("`layrs git export`"),
                "{command:?}: {said}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_store_behind_a_link_says_what_to_do() {
    let (root, project, room) = project_with_a_room("linked");
    let (store, elsewhere) = (project.join(".layrs"), root.join("elsewhere"));
    fs::rename(&store, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &store).unwrap();
    for folder in [&project, &room] {
        for command in ["status", "doctor"] {
            let said = said(folder, &[command]);
            assert!(said.contains(".layrs is a link"), "{command}: {said}");
        }
    }
}

#[test]
fn partial_commands_say_that_a_project_is_complete() {
    let (_root, project, room) = project_with_a_room("not-partial");
    for folder in [&project, &room] {
        for command in ["status", "fsck", "resume-installation"] {
            let said = said(folder, &["partial", command]);
            assert!(
                said.contains("`layrs remote clone-partial`"),
                "{command}: {said}"
            );
        }
    }
}

#[test]
fn a_database_another_layrs_made_says_the_way_out() {
    let (_root, project, _) = project_with_a_room("other-database");
    rusqlite::Connection::open(project.join(".layrs/metadata/layrs.sqlite3"))
        .unwrap()
        .execute_batch("CREATE INDEX theirs ON spaces(space_id)")
        .unwrap();
    for command in [&["status"][..], &["doctor"], &["maintenance"]] {
        let said = said(&project, command);
        assert!(said.contains("`layrs git export`"), "{command:?}: {said}");
    }
}

#[test]
fn doctor_says_how_to_check_a_store_a_killed_command_left() {
    let (root, project, _) = project_with_a_room("killed-command");
    let database = project.join(".layrs/metadata/layrs.sqlite3");
    let log = project.join(".layrs/metadata/layrs.sqlite3-wal");
    let kept = [root.join("database"), root.join("log")];
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .execute_batch(
            "BEGIN; UPDATE history_clock SET next_sequence = next_sequence + 1;
             UPDATE history_clock SET next_sequence = next_sequence - 1; COMMIT",
        )
        .unwrap();
    fs::copy(&database, &kept[0]).unwrap();
    fs::copy(&log, &kept[1]).unwrap();
    drop(connection);
    fs::copy(&kept[0], &database).unwrap();
    fs::copy(&kept[1], &log).unwrap();

    let left = said(&project, &["doctor"]);
    assert!(left.contains("`layrs status`"), "{left}");
    run(&project, &["status"], true);
    assert_eq!(run(&project, &["doctor"], true)["clean"], true);
}
