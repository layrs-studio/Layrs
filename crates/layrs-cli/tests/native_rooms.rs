//! `layrs room` (ADR 0025) across process boundaries: physical Rooms, so the
//! test runs on every platform. Virtual Rooms need a Windows CFAPI host.
mod command;

use command::*;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let root = TempDir::best_effort("cli-rooms");
        fs::create_dir(root.join("project")).unwrap();
        Self(root)
    }
    fn project(&self) -> PathBuf {
        self.0.join("project")
    }
    /// Rooms of the test live in the fixture, never in the user's profile.
    fn room_dir(&self, name: &str) -> String {
        self.0.join("rooms").join(name).to_str().unwrap().to_owned()
    }
}

fn init(fixture: &Fixture) -> PathBuf {
    let project = fixture.project();
    fs::create_dir(project.join("src")).unwrap();
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    fs::write(project.join("src/b.txt"), b"b\n").unwrap();
    fs::write(project.join("readme.txt"), b"readme\n").unwrap();
    run(&project, &["init", "Rooms"], true);
    project
}

#[test]
fn physical_room_new_step_merge_drop_and_recreate() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent-a");
    let created = run(
        &project,
        &["room", "new", "agent-a", "--physical", "--dir", &dir],
        true,
    );
    assert_eq!(created["room"]["kind"], "physical");
    assert_eq!(created["room"]["layerName"], "room/agent-a");
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    assert_eq!(fs::read(room.join("src/a.txt")).unwrap(), b"a\n");
    assert_eq!(
        run(&project, &["loom", "path", "agent-a"], true)["room"]["path"],
        created["room"]["path"]
    );

    // Work in the Room; the project is untouched until the merge.
    fs::write(room.join("src/a.txt"), b"a changed by the agent\n").unwrap();
    fs::write(room.join("src/new.txt"), b"new\n").unwrap();
    let step = run(&room, &["room", "step"], true);
    assert_eq!(step["step"]["changed"], true);
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"a\n");

    // Nothing merged yet: drop refuses and keeps everything.
    let refused = run(&project, &["room", "drop", "agent-a"], false);
    assert!(refused["message"].as_str().unwrap().contains("not merged"));
    assert!(room.join("src/new.txt").exists());

    let merged = run(&project, &["room", "merge", "agent-a"], true);
    assert_eq!(merged["merged"], true);
    assert_eq!(merged["fastForward"], true);
    assert_eq!(
        fs::read(project.join("src/a.txt")).unwrap(),
        b"a changed by the agent\n"
    );
    assert_eq!(fs::read(project.join("src/new.txt")).unwrap(), b"new\n");
    // A merge the record lost (interrupted before recording it): the
    // target holds the Room's Step, so the next merge records it. A preview
    // changes nothing.
    let record = project.join(".layrs/rooms/agent-a.json");
    let read = || serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap();
    let recorded = read();
    let mut stale = recorded.clone();
    for key in ["mergedStepId", "mergedLayerId"] {
        stale.as_object_mut().unwrap().remove(key).unwrap();
    }
    let lose = || fs::write(&record, serde_json::to_vec(&stale).unwrap()).unwrap();
    lose();
    run(&project, &["room", "merge", "agent-a", "--preview"], true);
    assert_eq!(read(), stale);
    assert_eq!(
        run(&project, &["room", "merge", "agent-a"], true)["merged"],
        false,
        "nothing new to merge"
    );
    assert_eq!(read(), recorded);

    // A drop asks the Layers, not the record, whether the work is merged.
    lose();
    run(&project, &["room", "drop", "agent-a"], true);
    assert!(!room.exists());
    assert_eq!(
        run(&project, &["room", "list"], true)["rooms"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    // The dropped Room's Worktree is retired: the same name and folder work again.
    let again = run(
        &project,
        &["room", "new", "agent-a", "--physical", "--dir", &dir],
        true,
    );
    assert_eq!(again["room"]["layerName"], "room/agent-a-2");
    // Dropped with work whose merge was undone: its Layer leads there still.
    fs::write(room.join("later.txt"), b"later\n").unwrap();
    run(&project, &["room", "merge", "agent-a", "--capture"], true);
    run(&project, &["undo"], true);
    let refused = run(&project, &["room", "drop", "agent-a"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("merged into main, which does not hold"),
        "{message}"
    );
    let dropped = run(&project, &["room", "drop", "agent-a", "--force"], true);
    assert_eq!(dropped["unmergedKept"], true);
    let woven = ["weave", "room/agent-a-2", "--into", "main"];
    run(&project, &woven, true);
    assert_eq!(fs::read(project.join("later.txt")).unwrap(), b"later\n");
}

/// The project may go back to before the Room, and the Room's folder may be
/// deleted by hand, or replaced: a drop still leaves its last Step on its Layer.
#[test]
fn a_room_without_its_layer_nor_its_folder_drops() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let room = fixture.room_dir("agent");
    let new = ["room", "new", "agent", "--physical", "--dir", &room];
    run(&project, &new, true);
    let first = run(Path::new(&room), &["undo"], false);
    let message = first["message"].as_str().unwrap();
    assert!(message.contains("no earlier Operation"), "{message}");
    let later = Path::new(&room).join("later.txt");
    fs::write(&later, b"later\n").unwrap();
    run(Path::new(&room), &["undo"], true);
    assert!(!later.exists());
    run(Path::new(&room), &["redo"], true);
    let step = run(&project, &["room", "status", "agent"], true)["status"]["stepId"].clone();
    run(&project, &["undo"], true);
    fs::remove_dir_all(&room).unwrap();
    let other = Path::new(&room).join("other.txt");
    fs::create_dir(&room).unwrap();
    fs::write(&other, b"other\n").unwrap();

    let refused = run(&project, &["room", "drop", "agent"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("no longer in its folder"), "{message}");
    let dropped = run(&project, &["room", "drop", "agent", "--force"], true);
    assert_eq!(dropped["stepId"], step);
    assert!(
        other.exists(),
        "another folder took the place of the Room's"
    );
    let woven = ["weave", "room/agent", "--into", "main"];
    run(&project, &woven, true);
    assert_eq!(fs::read(project.join("later.txt")).unwrap(), b"later\n");
}

#[test]
fn second_room_merges_through_a_weave_after_the_first() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let b_dir = fixture.room_dir("agent-b");
    let c_dir = fixture.room_dir("agent-c");
    let b = PathBuf::from(
        run(
            &project,
            &["room", "new", "agent-b", "--physical", "--dir", &b_dir],
            true,
        )["room"]["path"]
            .as_str()
            .unwrap(),
    );
    let c = PathBuf::from(
        run(
            &project,
            &["room", "new", "agent-c", "--physical", "--dir", &c_dir],
            true,
        )["room"]["path"]
            .as_str()
            .unwrap(),
    );
    fs::write(b.join("src/a.txt"), b"a by b\n").unwrap();
    fs::write(c.join("src/b.txt"), b"b by c\n").unwrap();
    // Without --capture, a Room's uncaptured edits are not merged, and the
    // output says so.
    let skipped = run(&project, &["room", "merge", "agent-c"], true);
    assert_eq!(skipped["merged"], false, "{skipped}");
    assert_eq!(skipped["captured"], false);
    assert_eq!(fs::read(project.join("src/b.txt")).unwrap(), b"b\n");
    assert_eq!(fs::read(c.join("src/b.txt")).unwrap(), b"b by c\n");
    // --capture captures them first.
    let merged_b = run(&project, &["room", "merge", "agent-b", "--capture"], true);
    assert_eq!(merged_b["fastForward"], true, "{merged_b}");
    assert_eq!(merged_b["captured"], true);
    // A captured Step, then an uncaptured edit: the Step is merged (main
    // moved: a real Weave), the edit stays in the Room, and the Room is not
    // droppable without --force.
    fs::write(c.join("src/b.txt"), b"b by c, captured\n").unwrap();
    run(&c, &["room", "step"], true);
    fs::write(c.join("src/b.txt"), b"b by c, not captured\n").unwrap();
    let partial = run(&project, &["room", "merge", "agent-c"], true);
    assert_eq!(partial["merged"], true, "{partial}");
    assert_eq!(
        fs::read(project.join("src/b.txt")).unwrap(),
        b"b by c, captured\n"
    );
    assert_eq!(
        fs::read(c.join("src/b.txt")).unwrap(),
        b"b by c, not captured\n"
    );
    let refused = run(&project, &["room", "drop", "agent-c"], false);
    assert!(
        refused["message"].as_str().unwrap().contains("not merged"),
        "{refused}"
    );
    fs::write(c.join("src/b.txt"), b"b by c\n").unwrap();
    run(&c, &["room", "step"], true);
    // A later Step of the same Room: another conflict-free Weave.
    let merged = run(&project, &["room", "merge", "agent-c"], true);
    assert_eq!(merged["merged"], true);
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"a by b\n");
    assert_eq!(fs::read(project.join("src/b.txt")).unwrap(), b"b by c\n");
    run(&project, &["room", "drop", "agent-b"], true);
    run(&project, &["room", "drop", "agent-c"], true);
}

/// ADR 0025: a Room's captures trust its change index like git (on Windows an
/// edit that keeps the exact size and dates is not seen by `step`), and so does
/// a plain `drop`; `drop --full` reads every byte first, so that edit is
/// captured and the drop refused.
#[test]
fn room_step_trusts_the_index_but_drop_full_verifies_every_byte() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent-i");
    let created = run(
        &project,
        &["room", "new", "agent-i", "--physical", "--dir", &dir],
        true,
    );
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    // Let the files written at creation leave the racy window, then prove them.
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        run(&room, &["room", "step"], true)["step"]["changed"],
        false
    );

    // Same length, same modification time: invisible to a stat comparison.
    let file = room.join("src/a.txt");
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    {
        use std::io::Write;
        let mut handle = fs::OpenOptions::new().write(true).open(&file).unwrap();
        handle.write_all(b"Z\n").unwrap();
        handle.set_modified(modified).unwrap();
    }
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
    // Windows has no inode change time a write must bump, so the stat stays
    // the same there. On Unix the write moves ctime, which the index compares
    // as git's does, so the edit is already seen.
    assert_eq!(
        run(&room, &["room", "step"], true)["step"]["changed"],
        cfg!(not(windows)),
        "a git-like step trusts the unchanged stat"
    );

    // Dropping with --full verifies content: the edit is found, kept, and
    // the drop refused.
    let refused = run(&project, &["room", "drop", "agent-i", "--full"], false);
    assert!(refused["message"].as_str().unwrap().contains("not merged"));
    assert_eq!(fs::read(&file).unwrap(), b"Z\n");
    run(&project, &["room", "merge", "agent-i"], true);
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"Z\n");

    // A real edit (new size) is seen by a plain step.
    fs::write(room.join("src/b.txt"), b"b, edited by the agent\n").unwrap();
    assert_eq!(run(&room, &["room", "step"], true)["step"]["changed"], true);
    run(&project, &["room", "merge", "agent-i"], true);
    run(&project, &["room", "drop", "agent-i"], true);
    assert!(!room.exists());
}

/// As git\'s merge: `room merge` does not capture the project folder. A working
/// change on a path the merge does not write is carried, unrecorded, and the
/// fast-forward stays one; a working change on a path it writes refuses the
/// merge before anything is written.
#[test]
fn room_merge_carries_untouched_working_changes_and_refuses_touched_ones() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent-g");
    let created = run(&project, &["room", "new", "agent-g", "--dir", &dir], true);
    assert_eq!(created["room"]["kind"], "physical", "physical by default");
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(room.join("src/a.txt"), b"a, edited by the agent\n").unwrap();
    run(&room, &["room", "step"], true);
    // Untouched by the merge: carried, never recorded.
    fs::write(project.join("readme.txt"), b"readme, being edited\n").unwrap();
    let merged = run(&project, &["room", "merge", "agent-g"], true);
    assert_eq!(merged["fastForward"], true, "{merged}");
    assert_eq!(
        fs::read(project.join("src/a.txt")).unwrap(),
        b"a, edited by the agent\n"
    );
    assert_eq!(
        fs::read(project.join("readme.txt")).unwrap(),
        b"readme, being edited\n"
    );
    // Not captured: still a working change against the merged base.
    assert_eq!(run(&project, &["status"], true)["dirty"], true);
    // Touched by the merge: refused, nothing written.
    fs::write(room.join("src/b.txt"), b"b, edited by the agent\n").unwrap();
    run(&room, &["room", "step"], true);
    fs::write(project.join("src/b.txt"), b"b, edited in the project\n").unwrap();
    run(&project, &["room", "merge", "agent-g"], false);
    assert_eq!(
        fs::read(project.join("src/b.txt")).unwrap(),
        b"b, edited in the project\n"
    );
    assert_eq!(
        fs::read(project.join("readme.txt")).unwrap(),
        b"readme, being edited\n"
    );
}

/// A directory the merge replaces by a file may hold untracked entries now that
/// the project folder is not captured first: the merge refuses before any
/// journal or write, as git refuses.
#[test]
fn room_merge_refuses_to_remove_untracked_files_under_a_replaced_folder() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent-u");
    let created = run(&project, &["room", "new", "agent-u", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    // The Room replaces folder `src` (tracked a.txt, b.txt) by a file.
    fs::remove_dir_all(room.join("src")).unwrap();
    fs::write(room.join("src"), b"now a file\n").unwrap();
    run(&room, &["room", "step"], true);
    fs::write(project.join("src/notes.txt"), b"untracked notes\n").unwrap();
    let refused = run(&project, &["room", "merge", "agent-u"], false);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("untracked files in src"),
        "{refused}"
    );
    assert_eq!(
        fs::read(project.join("src/notes.txt")).unwrap(),
        b"untracked notes\n"
    );
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"a\n");
    assert_eq!(run(&project, &["status"], true)["needsRepair"], false);
    // An empty untracked folder there is refused the same way.
    fs::remove_file(project.join("src/notes.txt")).unwrap();
    fs::create_dir(project.join("src/build")).unwrap();
    let refused = run(&project, &["room", "merge", "agent-u"], false);
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("untracked files in src"),
        "{refused}"
    );
    assert!(project.join("src/build").is_dir());
    assert_eq!(run(&project, &["status"], true)["needsRepair"], false);
}

/// A fast-forward writes the folder directly, under git's contract: no
/// recovery journal, no backups, nothing left in the Store's attempt folders;
/// the folder holds the target and no repair is pending.
#[test]
fn a_fast_forward_writes_directly_without_a_journal() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent-h");
    let created = run(&project, &["room", "new", "agent-h", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(room.join("src/a.txt"), b"a, fast-forwarded\n").unwrap();
    fs::write(room.join("src/new.txt"), b"a new file\n").unwrap();
    fs::remove_file(room.join("src/b.txt")).unwrap();
    run(&room, &["room", "step"], true);
    let perf = fixture.0.join("merge.perf");
    let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&project)
        .env("LAYRS_PERF", "1")
        .env("LAYRS_PERF_OUT", &perf)
        .args(["--json", "room", "merge", "agent-h"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let report = fs::read_to_string(&perf).unwrap();
    assert!(report.contains("\"materialize.direct\""), "{report}");
    assert!(
        !report.contains("\"materialize.session_journal\""),
        "{report}"
    );
    assert_eq!(
        fs::read(project.join("src/a.txt")).unwrap(),
        b"a, fast-forwarded\n"
    );
    assert_eq!(
        fs::read(project.join("src/new.txt")).unwrap(),
        b"a new file\n"
    );
    assert!(!project.join("src/b.txt").exists());
    // Decided by the status view, bound to the fast-forward's Step.
    let perf = fixture.0.join("status.perf");
    let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&project)
        .env("LAYRS_PERF", "1")
        .env("LAYRS_PERF_OUT", &perf)
        .args(["--json", "status"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    let status = &envelope["data"];
    assert_eq!(status["needsRepair"], false, "{status}");
    assert_eq!(status["dirty"], false, "{status}");
    let report = fs::read_to_string(&perf).unwrap();
    assert!(report.contains("\"status_view.decided\""), "{report}");
    let backups = project.join(".layrs/metadata/repair-backups");
    let left = fs::read_dir(&backups)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(left, 0, "attempt folders left in {}", backups.display());
}

/// A step in an unchanged folder is decided by the status view, without a
/// scan; a changed one is scanned.
#[test]
fn an_unchanged_step_is_decided_by_the_status_view() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    // Past the trust margin, a step proves the files `init` read too soon.
    std::thread::sleep(std::time::Duration::from_millis(2_100));
    run(&project, &["step"], true);
    let step = |name: &str| {
        let perf = fixture.0.join(name);
        let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&project)
            .env("LAYRS_PERF", "1")
            .env("LAYRS_PERF_OUT", &perf)
            .args(["--json", "step"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report = fs::read_to_string(&perf).unwrap();
        (
            report.contains("\"status_view.decided\""),
            report.contains("\"capture.indexed\""),
        )
    };
    assert_eq!(step("unchanged.perf"), (true, false));
    fs::write(project.join("src/a.txt"), b"A\n").unwrap();
    assert_eq!(step("changed.perf"), (false, true));
}

/// A write removes the folders it empties, as git does, so the next `status` is
/// still decided by the status view.
#[test]
fn a_write_removes_the_folders_it_empties() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    fs::create_dir_all(project.join("deep/er")).unwrap();
    fs::write(project.join("deep/er/c.txt"), b"c\n").unwrap();
    run(&project, &["step"], true);
    let dir = fixture.room_dir("agent-e");
    let created = run(&project, &["room", "new", "agent-e", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::remove_dir_all(room.join("deep")).unwrap();
    fs::write(room.join("src/a.txt"), b"a, again\n").unwrap();
    run(&room, &["room", "step"], true);
    run(&project, &["room", "merge", "agent-e"], true);
    assert!(!project.join("deep").exists());
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"a, again\n");
    run(&project, &["undo"], true);
    assert!(project.join("deep/er/c.txt").exists());
    run(&project, &["redo"], true);
    assert!(!project.join("deep").exists());
    let perf = fixture.0.join("emptied.perf");
    let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
        .current_dir(&project)
        .env("LAYRS_PERF", "1")
        .env("LAYRS_PERF_OUT", &perf)
        .args(["--json", "status"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["data"]["dirty"], false, "{envelope}");
    let report = fs::read_to_string(&perf).unwrap();
    assert!(report.contains("\"status_view.decided\""), "{report}");
}

/// A Room is bound to its folder, not to its path: once it is moved away
/// and another project, with the same first files, is created at its path,
/// no Room command reads, captures or deletes that project.
#[test]
fn room_commands_refuse_another_project_at_the_rooms_path() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    let created = run(&project, &["room", "new", "agent", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    let moved = fixture.0.join("moved");
    fs::rename(&room, &moved).unwrap();
    let gone = || run(&project, &["room", "list"], true)["rooms"][0]["gone"].clone();
    // A copy of the Room is not its folder.
    fs::create_dir_all(room.join("src")).unwrap();
    fs::copy(moved.join(".layrs"), room.join(".layrs")).unwrap();
    assert_eq!(gone(), true);
    // Nor is a folder with a `.layrs` that names none.
    fs::write(room.join(".layrs"), b"").unwrap();
    assert_eq!(gone(), true);
    // Nor is another Room, moved there.
    fs::remove_dir_all(&room).unwrap();
    let other = fixture.room_dir("other");
    run(&project, &["room", "new", "other", "--dir", &other], true);
    fs::rename(&other, &room).unwrap();
    assert_eq!(gone(), true);
    run(&project, &["room", "drop", "other", "--force"], true);
    fs::remove_file(room.join(".layrs")).unwrap();
    for file in ["src/a.txt", "src/b.txt", "readme.txt"] {
        fs::copy(project.join(file), room.join(file)).unwrap();
    }
    run(&room, &["init", "Rooms"], true);
    let refused = run(&project, &["room", "drop", "agent", "--full"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("no longer in its folder"), "{message}");
    fs::write(room.join("src/a.txt"), b"the other project's work\n").unwrap();
    run(&project, &["room", "step", "agent"], false);
    // The other project, its history, the moved Room and its record are intact.
    assert_eq!(run(&room, &["status"], true)["dirty"], true);
    assert_eq!(fs::read(moved.join("src/a.txt")).unwrap(), b"a\n");
    assert_eq!(gone(), true);
    // Told to, a drop lets the Room go and touches neither.
    run(&project, &["room", "drop", "agent", "--force"], true);
    assert_eq!(run(&room, &["status"], true)["dirty"], true);
    assert_eq!(fs::read(moved.join("src/a.txt")).unwrap(), b"a\n");
}

/// A fast-forward needs the target's head as an ancestor: a Room that went back
/// from the Step it merged holds one of another line, and its merge is a Weave
/// that keeps the target's own work.
#[test]
fn room_merge_weaves_a_step_that_does_not_descend_from_the_target() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    let created = run(&project, &["room", "new", "agent", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(room.join("first.txt"), b"first\n").unwrap();
    run(&room, &["step"], true);
    let merged = run(&project, &["room", "merge", "agent"], true);
    assert_eq!(merged["fastForward"], true, "{merged}");
    run(&room, &["undo"], true);
    fs::write(room.join("second.txt"), b"second\n").unwrap();
    run(&room, &["step"], true);
    let merged = run(&project, &["room", "merge", "agent"], true);
    assert_eq!(merged["merged"], true, "{merged}");
    assert!(merged["fastForward"].is_null(), "{merged}");
    assert_eq!(fs::read(project.join("first.txt")).unwrap(), b"first\n");
    assert_eq!(fs::read(project.join("second.txt")).unwrap(), b"second\n");
}

/// Each destination is decided by its own head: a merge into one Layer
/// does not count as a merge into another, and an unknown one refuses.
#[test]
fn room_merge_reaches_each_destination_and_refuses_an_unknown_one() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let odd = "l'accueil";
    run(&project, &["layer", "create", "side"], true);
    run(&project, &["layer", "create", odd], true);
    let dir = fixture.room_dir("agent");
    let created = run(&project, &["room", "new", "agent", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(room.join("new.txt"), b"new\n").unwrap();
    run(&room, &["room", "step"], true);
    let side = run(
        &project,
        &["room", "merge", "agent", "--into", "side"],
        true,
    );
    assert_eq!(side["merged"], true, "{side}");
    run(
        &project,
        &["room", "merge", "agent", "--into", "missing"],
        false,
    );
    let main = run(
        &project,
        &["room", "merge", "agent", "--into", "main"],
        true,
    );
    assert_eq!(main["merged"], true, "{main}");
    assert_eq!(fs::read(project.join("new.txt")).unwrap(), b"new\n");
    let named = run(&project, &["room", "merge", "agent", "--into", odd], true);
    assert_eq!(
        (&named["merged"], &named["target"]),
        (&true.into(), &odd.into())
    );
    for target in ["main", "side", odd] {
        let again = run(
            &project,
            &["room", "merge", "agent", "--into", target],
            true,
        );
        assert_eq!(again["merged"], false, "{again}");
    }
}

/// A conflict is kept in the folder that merges, where the message says to see
/// it. A preview keeps none, and the command it gives does.
#[test]
fn a_room_that_conflicts_is_resolved_in_the_folder_that_merges_it() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("demo");
    let created = run(&project, &["room", "new", "demo", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(room.join("src/a.txt"), b"a by the Room\n").unwrap();
    run(&room, &["room", "step"], true);
    fs::write(project.join("src/a.txt"), b"a by the project\n").unwrap();
    run(&project, &["step"], true);
    // The command that the last one gives.
    let next = |args: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .current_dir(&project)
            .args(args.split(' '))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let human = String::from_utf8(output.stdout).unwrap();
        let mut commands = human.split('`').skip(1).step_by(2);
        let hint = commands
            .next()
            .unwrap_or_else(|| panic!("no hint in {human}"));
        hint.strip_prefix("layrs ").unwrap().to_owned()
    };
    let merge = next("room merge demo --preview");
    assert_eq!(run(&project, &["status"], true)["conflicted"], false);
    let see = next(&merge);
    let args: Vec<_> = see.split(' ').collect();
    let seen = run(&project, &args, true);
    let conflicts = seen["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "{see}: {seen}");
    assert_eq!(
        fs::read(project.join("src/a.txt")).unwrap(),
        b"a by the project\n"
    );
}

/// An interrupted drop finishes when run again: stopped with the folder set
/// aside, or with only the record left, it completes.
#[test]
fn an_interrupted_room_drop_finishes_again() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    let new = || {
        let created = run(&project, &["room", "new", "agent", "--dir", &dir], true);
        PathBuf::from(created["room"]["path"].as_str().unwrap())
    };
    let listed = || {
        run(&project, &["room", "list"], true)["rooms"]
            .as_array()
            .unwrap()
            .len()
    };
    let room = new();
    let registry = project.join(".layrs/metadata/retired-worktrees.json");
    // Named after the time of the drop: a file written since is kept.
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    let later = later.duration_since(std::time::UNIX_EPOCH).unwrap();
    let mark = format!("dropped-{}", later.as_millis());
    let aside = room.with_file_name(format!(".agent.{mark}"));
    fs::rename(&room, &aside).unwrap();
    // The detached deletion acts only on the folder of the identity it is
    // given: without one, or under another, it deletes nothing.
    for identity in [None, Some("another-folder")] {
        let status = Command::new(env!("CARGO_BIN_EXE_layrs"))
            .arg("__layrs-purge-dropped-room")
            .arg(&aside)
            .args(identity)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(2));
        assert_eq!(fs::read(aside.join("src/a.txt")).unwrap(), b"a\n");
    }
    run(&project, &["room", "drop", "agent"], true);
    assert!(!aside.exists() && !room.exists());
    assert_eq!(listed(), 0);

    // Stopped once the Worktree was retired, its folder still set aside, its
    // work merged: that very folder is deleted, then the record.
    let room = new();
    fs::write(room.join("merged.txt"), b"merged").unwrap();
    run(&project, &["room", "merge", "agent", "--capture"], true);
    let child = fixture.room_dir("child");
    run(&room, &["room", "new", "child", "--dir", &child], true);
    let worktree = run(&project, &["room", "list"], true)["rooms"][0]["worktreeId"]
        .as_str()
        .unwrap()
        .to_owned();
    let aside = room.with_file_name(format!(".agent.{mark}"));
    fs::rename(&room, &aside).unwrap();
    let mut retired: Vec<String> = serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    retired.push(worktree);
    fs::write(&registry, serde_json::to_vec(&retired).unwrap()).unwrap();
    // A program at work in the folder goes on there: what it wrote is kept.
    fs::write(aside.join("late.txt"), b"late").unwrap();
    let refused = run(&project, &["room", "drop", "agent"], false).to_string();
    assert!(
        refused.contains("late.txt") && refused.contains(&mark),
        "{refused}"
    );
    assert_eq!(fs::read(aside.join("late.txt")).unwrap(), b"late");
    fs::remove_file(aside.join("late.txt")).unwrap();
    let resumed = run(&project, &["room", "drop", "agent"], true);
    assert_eq!(resumed["resumed"], true, "{resumed}");
    assert_eq!(resumed["children"][0]["name"], "child");
    assert_eq!(run(Path::new(&child), &["weave"], true)["target"], "main");
    run(&project, &["room", "drop", "child"], true);
    assert_eq!(listed(), 0);
    for _ in 0..200 {
        if !aside.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(!aside.exists());

    new();
    let record = project.join(".layrs/rooms/agent.json");
    let bytes = fs::read(&record).unwrap();
    run(&project, &["room", "drop", "agent"], true);
    fs::write(&record, bytes).unwrap();
    assert_eq!(listed(), 1);
    assert_eq!(
        run(&project, &["room", "drop", "agent"], true)["resumed"],
        true
    );
    assert_eq!(listed(), 0);
}

/// Scripts make and drop Rooms by the thousand: however many Worktrees were
/// retired, the project opens and drops the next one.
#[test]
fn any_number_of_retired_worktrees_leaves_rooms_usable() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    run(&project, &["room", "new", "agent", "--dir", &dir], true);
    let metadata = project.join(".layrs/metadata");
    rusqlite::Connection::open(metadata.join("layrs.sqlite3"))
        .unwrap()
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<16384)
             INSERT INTO worktrees SELECT printf('worktree:gone-%d', i), space_id,
                 active_operation_id, filesystem_identity, payload_json
             FROM n, (SELECT * FROM worktrees LIMIT 1);",
        )
        .unwrap();
    let gone: Vec<String> = (1..=16_384).map(|n| format!("worktree:gone-{n}")).collect();
    let registry = metadata.join("retired-worktrees.json");
    fs::write(registry, serde_json::to_vec(&gone).unwrap()).unwrap();
    run(&project, &["room", "drop", "agent"], true);
    assert!(!Path::new(&dir).exists());
}

/// A drop deletes the whole folder, but its capture keeps out what
/// `.layrsignore` ignores: an ignored file or folder refuses the drop,
/// `--force` included, until it is moved out or `--discard-ignored` says to
/// delete it. A tracked path that is now ignored is still captured.
#[test]
fn room_drop_refuses_to_delete_ignored_files_unless_told_to() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    let created = run(&project, &["room", "new", "agent", "--dir", &dir], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::write(
        room.join(".layrsignore"),
        b"readme.txt\nlocal-only/\n*.log\n",
    )
    .unwrap();
    fs::create_dir(room.join("local-only")).unwrap();
    fs::write(room.join("local-only/work.txt"), b"the only copy\n").unwrap();
    fs::write(room.join("src/debug.log"), b"log\n").unwrap();
    fs::write(room.join("readme.txt"), b"readme, now ignored\n").unwrap();
    run(&room, &["room", "step"], true);
    run(&project, &["room", "merge", "agent"], true);
    assert_eq!(
        fs::read(project.join("readme.txt")).unwrap(),
        b"readme, now ignored\n"
    );
    for flag in ["--full", "--force"] {
        let refused = run(&project, &["room", "drop", "agent", flag], false);
        let message = refused["message"].as_str().unwrap();
        assert!(
            message.contains("local-only") && message.contains("src/debug.log"),
            "{message}"
        );
        assert!(!message.contains("readme.txt"), "{message}");
    }
    // On a case-sensitive volume, a `.LAYRS` beside the Room's `.layrs`
    // marker is an ordinary entry the capture keeps out.
    if fs::create_dir(room.join(".LAYRS")).is_ok() {
        fs::write(room.join(".LAYRS/only.txt"), b"only\n").unwrap();
        let refused = run(&project, &["room", "drop", "agent"], false);
        assert!(
            refused["message"].as_str().unwrap().contains(".LAYRS"),
            "{refused}"
        );
        fs::remove_dir_all(room.join(".LAYRS")).unwrap();
    }
    assert_eq!(
        fs::read(room.join("local-only/work.txt")).unwrap(),
        b"the only copy\n"
    );
    fs::remove_dir_all(room.join("local-only")).unwrap();
    run(
        &project,
        &["room", "drop", "agent", "--discard-ignored"],
        true,
    );
    assert!(!room.exists());
}

#[test]
fn room_names_and_folders_are_validated() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    run(&project, &["room", "new", "../escape", "--physical"], false);
    let occupied = fixture.room_dir("occupied");
    fs::create_dir_all(&occupied).unwrap();
    fs::write(Path::new(&occupied).join("keep.txt"), b"keep").unwrap();
    run(
        &project,
        &["room", "new", "occupied", "--physical", "--dir", &occupied],
        false,
    );
    assert_eq!(
        fs::read(Path::new(&occupied).join("keep.txt")).unwrap(),
        b"keep"
    );
    run(&project, &["room", "drop", "missing"], false);

    // A refused folder leaves neither a Step nor a Layer behind.
    let dir = fixture.room_dir("a");
    let new = |name, dir| ["room", "new", name, "--physical", "--dir", dir];
    run(&project, &new("a", &dir), true);
    let layers = run(&project, &["layers"], true);
    fs::remove_dir_all(&dir).unwrap();
    fs::write(project.join("readme.txt"), b"edited\n").unwrap();
    let refused = run(&project, &new("b", &dir), false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("layrs room drop a"), "{message}");
    run(&project, &new("b", "src/b"), false);
    assert!(!project.join("src/b").exists());
    assert_eq!(run(&project, &["layers"], true), layers);
    assert_eq!(run(&project, &["status"], true)["dirty"], true);
}

/// Agents open, step, merge and drop their Rooms at once: a merge waits for the
/// one before, and what another command overtook is prepared again.
#[test]
fn agents_at_work_at_once_all_finish() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let all_at_once = |commands: &[Vec<&str>]| {
        let started: Vec<_> = commands
            .iter()
            .map(|args| {
                let mut command = layrs(&project, args);
                command.stdout(std::process::Stdio::piped());
                (args, command.spawn().unwrap())
            })
            .collect();
        for (args, command) in started {
            let output = command.wait_with_output().unwrap();
            let answer = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{args:?}: {answer}");
        }
    };
    let names = ["one", "two", "three", "four", "five", "six"];
    let folders = names.map(|name| fixture.room_dir(name));
    let new: Vec<_> = names
        .iter()
        .zip(&folders)
        .map(|(name, folder)| vec!["room", "new", *name, "--dir", folder.as_str()])
        .collect();
    let (first, late) = new.split_at(4);
    all_at_once(first);
    let edit = |names: &[&str], text: &str| {
        for name in names {
            let folder = PathBuf::from(fixture.room_dir(name));
            fs::write(folder.join(format!("{name}.txt")), text).unwrap();
        }
    };
    edit(&names[..4], "step");
    let steps = names[..4].iter().map(|name| vec!["room", "step", *name]);
    all_at_once(&steps.chain(late.to_vec()).collect::<Vec<_>>());
    edit(&names, "merged");
    all_at_once(&names.map(|name| vec!["room", "merge", name, "--capture"]));
    for name in names {
        let file = project.join(format!("{name}.txt"));
        assert_eq!(fs::read_to_string(file).unwrap(), "merged");
    }
    all_at_once(&names.map(|name| vec!["room", "drop", name]));
    assert!(folders.iter().all(|folder| !Path::new(folder).exists()));
    assert_eq!(run(&project, &["status"], true)["dirty"], false);
}

/// Two agents that ask for the same Room at once: one gets it, and the other
/// leaves no folder and no Layer behind.
#[test]
fn a_room_asked_for_twice_at_once_is_created_once() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let layers = |project: &Path| {
        let data = run(project, &["layers"], true);
        data["layers"].as_array().unwrap().len()
    };
    let before = layers(&project);
    let dirs = ["one", "two"].map(|folder| fixture.room_dir(folder));
    let asked = dirs.each_ref().map(|dir| {
        let args = ["room", "new", "agent", "--physical", "--dir", dir];
        let mut command = layrs(&project, &args);
        command.stdout(std::process::Stdio::null());
        command.spawn().unwrap()
    });
    let created = asked.map(|mut room| room.wait().unwrap().success());
    assert_ne!(created[0], created[1], "one Room of that name");
    assert_eq!(layers(&project), before + 1);
    let folders = dirs.map(|dir| Path::new(&dir).exists());
    assert_eq!(folders, created);
}

/// A command that gives up says to run it again: nothing that it left stops that.
#[test]
fn a_room_that_waited_too_long_can_be_asked_for_again() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let dir = fixture.room_dir("agent");
    let mut new = layrs(
        &project,
        &["room", "new", "agent", "--physical", "--dir", &dir],
    );
    new.env("LAYRS_TEST_ACQUISITION_MS", "100");
    // The first creation makes the file.
    run(
        &project,
        &["room", "new", "other", "--dir", &fixture.room_dir("other")],
        true,
    );
    let gate = project.join(".layrs/metadata/worktree-creation-v1/namespace.lease");
    let gate = fs::File::open(gate).unwrap();
    fs2::FileExt::lock_exclusive(&gate).unwrap();
    let refused = outcome(&mut new, false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.ends_with("run this one again"), "{message}");
    assert!(!Path::new(&dir).exists());
    drop(gate);
    outcome(&mut new, true);
    // Nor does a folder that cannot be made leave the ones above it.
    let above = fixture.0.join("above");
    let dir = above.join("x".repeat(300));
    let new = ["room", "new", "last", "--dir", dir.to_str().unwrap()];
    run(&project, &new, false);
    assert!(!above.exists());
}

/// A shell lets a program open few files at once, unless it asks for more.
#[cfg(target_os = "linux")]
#[test]
fn a_room_has_more_folders_than_the_soft_limit_on_open_files() {
    let hard = Command::new("sh").args(["-c", "ulimit -Hn"]).output();
    let hard = String::from_utf8(hard.unwrap().stdout).unwrap();
    if hard.trim().parse().is_ok_and(|limit: u64| limit < 1024) {
        eprintln!("skipped: no more than {} files may be open", hard.trim());
        return;
    }
    let fixture = Fixture::new();
    let folders = 400;
    for folder in 0..folders {
        let folder = fixture.project().join(format!("many/{folder}"));
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("file"), folder.to_str().unwrap()).unwrap();
    }
    let project = init(&fixture);
    let room = fixture.room_dir("many");
    let mut limited = Command::new("sh");
    let program = env!("CARGO_BIN_EXE_layrs");
    limited.args(["-c", "ulimit -Sn 256 && exec \"$@\"", "sh", program]);
    limited.args(["--json", "room", "new", "many", "--physical", "--dir"]);
    outcome(limited.arg(&room).current_dir(&project), true);
    let room = Path::new(&room);
    assert_eq!(fs::read_dir(room.join("many")).unwrap().count(), folders);
    assert_eq!(run(room, &["status"], true)["dirty"], false);
}

/// As `run`, with the user's configuration folder redirected to `config`.
fn run_in(root: &Path, config: &Path, args: &[&str], success: bool) -> Value {
    let mut command = layrs(root, args);
    command
        .env("APPDATA", config)
        .env("XDG_CONFIG_HOME", config);
    outcome(&mut command, success)
}

#[test]
fn a_folder_may_be_named_from_the_current_one() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let room = ["room", "new", "a", "--physical", "--dir", "../rooms/a"];
    let room = run(&project, &room, true);
    let dir = Path::new(room["room"]["path"].as_str().unwrap());
    assert_eq!(dir, Path::new(&fixture.room_dir("a")));
    let status = run(
        &project.join("src"),
        &["--space", "../../rooms/a", "status"],
        true,
    );
    assert_eq!(status["dirty"], false);
    fs::create_dir(fixture.0.join("other")).unwrap();
    let other = run(&project, &["init", "Other", "--path", "../other"], true);
    let other = Path::new(other["path"].as_str().unwrap());
    assert_eq!(other, fixture.0.join("other"));
    run(&project, &["git", "export", "../exported.git"], true);
    assert!(fixture.0.join("exported.git/HEAD").is_file());
    // As for the system, `..` after a link leaves what the link leads to.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("../project/src", fixture.0.join("rooms/link")).unwrap();
        let space = ["--space", "../rooms/link/..", "status"];
        let status = run(&project, &space, true);
        let root = status["state"]["worktree"]["checkoutRoot"].as_str();
        assert_eq!(root, project.to_str());
    }
}

#[test]
fn room_location_is_chosen_per_project_then_per_user_then_default() {
    let fixture = Fixture::new();
    let project = init(&fixture);
    let config = fixture.0.join("config");
    fs::create_dir(&config).unwrap();
    let source = |shown: &Value| shown["location"]["source"].as_str().unwrap().to_owned();
    let shown = run_in(&project, &config, &["room", "location"], true);
    assert_eq!(source(&shown), "default");
    assert!(shown["project"].is_null() && shown["user"].is_null());

    let mine = fixture.0.join("my-rooms");
    let set = run_in(
        &project,
        &config,
        &["room", "location", "set", "../my-rooms"],
        true,
    );
    assert_eq!(source(&set), "project");
    assert_eq!(Path::new(set["location"]["parent"].as_str().unwrap()), mine);
    let created = run_in(&project, &config, &["room", "new", "a", "--physical"], true);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    assert_eq!(room.parent().unwrap(), mine);
    assert_eq!(fs::read(room.join("src/a.txt")).unwrap(), b"a\n");

    // The user's choice applies to every project (one subfolder each) and
    // needs no project; the project's own choice still wins.
    let everywhere = fixture.0.join("all-rooms");
    let user = run_in(
        &fixture.0,
        &config,
        &[
            "room",
            "location",
            "set",
            everywhere.to_str().unwrap(),
            "--global",
        ],
        true,
    );
    assert_eq!(Path::new(user["user"].as_str().unwrap()), everywhere);
    assert_eq!(
        source(&run_in(&project, &config, &["room", "location"], true)),
        "project"
    );
    run_in(&project, &config, &["room", "location", "reset"], true);
    let shown = run_in(&project, &config, &["room", "location"], true);
    assert_eq!(source(&shown), "user");
    assert_eq!(
        Path::new(shown["location"]["parent"].as_str().unwrap()).parent(),
        Some(everywhere.as_path())
    );
    run_in(
        &fixture.0,
        &config,
        &["room", "location", "reset", "--global"],
        true,
    );
    assert_eq!(
        source(&run_in(&project, &config, &["room", "location"], true)),
        "default"
    );
    run_in(&project, &config, &["room", "drop", "a"], true);
    assert!(!room.exists());
}
