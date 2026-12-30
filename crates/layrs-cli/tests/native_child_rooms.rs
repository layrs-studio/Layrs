//! Rooms made from Rooms (ADR 0025), and the merges between their folders.
mod command;

use command::*;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

/// A project, and Rooms beside it.
struct Family {
    root: TempDir,
    project: PathBuf,
}

impl Family {
    fn new() -> Self {
        let root = TempDir::best_effort("cli-child-rooms");
        let project = root.directory("project");
        fs::write(project.join("a.txt"), "a\n").unwrap();
        fs::write(project.join("b.txt"), "b\n").unwrap();
        run(&project, &["init", "Family"], true);
        Self { root, project }
    }

    /// The folder of a new Room, made from the folder `parent`.
    fn room(&self, parent: &Path, name: &str) -> PathBuf {
        let folder = self.root.join(name);
        let new = ["room", "new", name, "--physical", "--dir", text(&folder)];
        run(parent, &new, true);
        folder
    }
}

fn write(folder: &Path, file: &str, text: &str) {
    fs::write(folder.join(file), text).unwrap();
}

/// Writes a file and captures it: the new Step.
fn step(folder: &Path, file: &str, text: &str) -> Value {
    write(folder, file, text);
    run(folder, &["step"], true)["stepId"].take()
}

fn read(folder: &Path, file: &str) -> Option<String> {
    fs::read_to_string(folder.join(file)).ok()
}

/// Resolves the conflict of `merge` in the Room tom: what its Step `kept` holds.
fn keep(tom: &Path, merge: &Value, kept: &Value) {
    let conflict = &merge["conflicts"][0];
    let mut sides = conflict["sides"].as_array().unwrap().iter();
    let side = sides.find(|side| side["provenance"]["stepId"] == *kept);
    let term = side.unwrap()["termId"].as_str().unwrap();
    let conflict = conflict["conflictId"].as_str().unwrap();
    let resolve = ["resolve-term", conflict, term, "--layer", "room/tom"];
    run(tom, &resolve, true);
}

fn parents(folder: &Path) -> Vec<(String, Option<String>)> {
    let listed = run(folder, &["room", "list"], true);
    let rooms = listed["rooms"].as_array().unwrap().iter();
    let text = |value: &Value| value.as_str().map(str::to_owned);
    rooms
        .map(|room| (text(&room["name"]).unwrap(), text(&room["parent"])))
        .collect()
}

#[test]
fn a_room_starts_from_its_parent_and_merges_into_it() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    step(&lea, "lea.txt", "captured\n");
    write(&lea, "edit.txt", "not captured yet\n");
    let tom = family.room(&lea, "tom");
    assert_eq!(read(&tom, "lea.txt").unwrap(), "captured\n");
    assert_eq!(read(&tom, "edit.txt").unwrap(), "not captured yet\n");
    let zoe = family.room(&tom, "zoe");
    let family_tree = [("lea", None), ("tom", Some("lea")), ("zoe", Some("tom"))];
    let family_tree = family_tree.map(|(name, of)| (name.to_owned(), of.map(str::to_owned)));
    assert_eq!(parents(&zoe), family_tree);

    // Each goes one level up, by the three ways to ask for it.
    step(&zoe, "zoe.txt", "zoe\n");
    assert_eq!(run(&zoe, &["weave"], true)["target"], "room/tom");
    assert_eq!(read(&tom, "zoe.txt").unwrap(), "zoe\n");
    assert_eq!(read(&lea, "zoe.txt"), None);
    let merged = run(&lea, &["merge", "tom"], true);
    assert_eq!(merged["fastForward"], true, "{merged}");
    assert_eq!(read(&lea, "zoe.txt").unwrap(), "zoe\n");
    assert_eq!(read(&family.project, "zoe.txt"), None);
    run(&family.project, &["room", "merge", "lea"], true);
    for file in ["lea.txt", "edit.txt", "zoe.txt"] {
        assert_eq!(read(&family.project, file), read(&zoe, file));
    }
    for folder in [&zoe, &tom, &lea] {
        let again = run(folder, &["weave"], true);
        assert_eq!(again["merged"], false, "{again}");
        assert_eq!(run(folder, &["status"], true)["dirty"], false);
    }
}

#[test]
fn a_merge_keeps_the_edits_of_the_parent_and_refuses_to_write_over_them() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let tom = family.room(&lea, "tom");
    step(&lea, "lea.txt", "lea\n");
    step(&tom, "a.txt", "tom\n");
    write(&lea, "a.txt", "an edit\n");
    let refused = run(&tom, &["weave"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("a.txt"), "{message}");
    assert_eq!(read(&lea, "a.txt").unwrap(), "an edit\n");

    write(&lea, "a.txt", "a\n");
    write(&lea, "b.txt", "an edit\n");
    let merged = run(&tom, &["weave"], true);
    assert_eq!(merged["weave"]["materialized"], true, "{merged}");
    assert_eq!(merged["folder"], text(&lea));
    assert_eq!(read(&lea, "a.txt").unwrap(), "tom\n");
    assert_eq!(read(&lea, "lea.txt").unwrap(), "lea\n");
    assert_eq!(read(&lea, "b.txt").unwrap(), "an edit\n");
    assert_eq!(run(&lea, &["status"], true)["dirty"], true);
}

/// Only the folder that runs the command keeps a conflict: the parent is told
/// nothing until its Room has resolved it.
#[test]
fn a_conflict_with_the_parent_is_resolved_in_the_room() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let tom = family.room(&lea, "tom");
    step(&lea, "a.txt", "lea\n");
    let own = step(&tom, "a.txt", "tom\n");
    let before = run(&lea, &["status"], true);
    for args in [&["weave"][..], &["weave", "--preview"], &["room", "merge"]] {
        let refused = conflicted(&mut layrs(&tom, args));
        assert_eq!(refused["merged"], false);
        assert!(refused["weave"].is_null());
    }
    assert_eq!(run(&lea, &["status"], true), before);
    assert_eq!(run(&tom, &["status"], true)["conflicted"], false);

    let brought = conflicted(&mut layrs(&tom, &["merge", "room/lea"]));
    keep(&tom, &brought, &own);
    assert_eq!(run(&tom, &["weave"], true)["merged"], true);
    assert_eq!(read(&lea, "a.txt").unwrap(), "tom\n");
    assert_eq!(run(&lea, &["status"], true)["conflicted"], false);
}

/// The project kept the conflict of a merge. The Room that brings it there and
/// resolves it is merged in its place.
#[test]
fn a_room_resolves_the_conflict_that_the_project_stands_on() {
    let family = Family::new();
    let tom = family.room(&family.project, "tom");
    step(&family.project, "a.txt", "main\n");
    let own = step(&tom, "a.txt", "tom\n");
    conflicted(&mut layrs(&family.project, &["merge", "tom"]));
    let brought = conflicted(&mut layrs(&tom, &["merge", "main"]));
    let refused = run(&tom, &["weave"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("on a conflict"), "{message}");
    keep(&tom, &brought, &own);
    let preview = run(&tom, &["weave", "--preview"], true);
    assert_eq!(preview["conflicts"], serde_json::json!([]));
    assert_eq!(run(&tom, &["weave"], true)["merged"], true);
    assert_eq!(read(&family.project, "a.txt").unwrap(), "tom\n");
    let on_a_conflict = || run(&family.project, &["status"], true)["conflicted"].take();
    assert_eq!(on_a_conflict(), false);
    run(&family.project, &["undo"], true);
    assert_eq!(on_a_conflict(), true);
    assert_eq!(read(&family.project, "a.txt").unwrap(), "main\n");
}

#[test]
fn a_room_brings_the_work_of_its_parent_and_of_the_project() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let tom = family.room(&lea, "tom");
    step(&tom, "tom.txt", "tom\n");
    step(&lea, "lea.txt", "lea\n");
    step(&family.project, "main.txt", "main\n");
    assert_eq!(run(&tom, &["merge", "main"], true)["target"], "room/tom");
    assert_eq!(read(&tom, "main.txt").unwrap(), "main\n");
    assert_eq!(read(&tom, "lea.txt"), None);
    run(&tom, &["merge", "lea"], true);
    assert_eq!(read(&tom, "lea.txt").unwrap(), "lea\n");
    assert_eq!(read(&lea, "tom.txt"), None);
    // Its own view of `main` is the older one: nothing to bring.
    assert_eq!(run(&tom, &["merge", "main"], true)["merged"], false);
}

#[test]
fn a_room_named_from_another_folder_goes_where_it_is_told() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let tom = family.room(&lea, "tom");
    step(&tom, "tom.txt", "tom\n");
    let refused = run(&family.project, &["merge", "tom"], false);
    let message = refused["message"].as_str().unwrap();
    for into in ["--into room/lea", "--into main"] {
        assert!(message.contains(into), "{message}");
    }
    let merge = ["merge", "tom", "--into"];
    let merge = |into| run(&family.project, &[&merge[..], &[into]].concat(), true);
    assert_eq!(merge("lea")["folder"], text(&lea));
    assert_eq!(read(&lea, "tom.txt").unwrap(), "tom\n");
    assert_eq!(read(&family.project, "tom.txt"), None);
    merge("main");
    assert_eq!(read(&family.project, "tom.txt").unwrap(), "tom\n");

    // A Layer of the same name: neither is guessed.
    run(&family.project, &["layer", "create", "tom"], true);
    let refused = run(&family.project, &["merge", "tom"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("Several Rooms or Layers"), "{message}");
    run(
        &family.project,
        &["merge", "room/tom", "--into", "main"],
        true,
    );
}

/// The files of a Layer are updated wherever a folder follows it, be it no Room.
#[test]
fn a_merge_updates_the_folder_that_follows_its_layer() {
    let family = Family::new();
    run(&family.project, &["layer", "create", "side"], true);
    let side = family.root.directory("side");
    let open = ["worktree", "create", text(&side), "--layer", "side"];
    let open = [&open[..], &["--step", "@layer:side"]].concat();
    run(&family.project, &open, true);
    let tom = family.room(&side, "tom");
    step(&tom, "tom.txt", "tom\n");
    assert_eq!(run(&tom, &["weave"], true)["folder"], text(&side));
    assert_eq!(read(&side, "tom.txt").unwrap(), "tom\n");
    assert_eq!(run(&side, &["status"], true)["dirty"], false);

    // The project alone sees a Layer that no folder is on.
    run(&side, &["layer", "use", "main"], true);
    step(&tom, "tom.txt", "again\n");
    let merged = run(&tom, &["weave"], true);
    assert_eq!(merged["materialized"], false, "{merged}");
    run(&family.project, &["layer", "use", "side"], true);
    assert_eq!(read(&family.project, "tom.txt").unwrap(), "again\n");
}

/// The Rooms of a dropped one keep the work they took from it: the drop says so,
/// and so does the merge that then brings it.
#[test]
fn the_rooms_of_a_dropped_parent_go_to_the_one_above() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let tom = family.room(&lea, "tom");
    let zoe = family.room(&lea, "zoe");
    step(&zoe, "zoe.txt", "zoe\n");
    run(&zoe, &["weave"], true);
    run(&lea, &["weave"], true);
    let refused = run(&lea, &["room", "drop"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("tom, zoe"), "{message}");

    step(&lea, "lea.txt", "not merged\n");
    run(&zoe, &["merge", "lea"], true);
    let dropped = run(&family.project, &["room", "drop", "lea", "--force"], true);
    let children = dropped["children"].as_array().unwrap();
    assert_eq!(children[0]["name"], "tom");
    assert!(children[0]["unmergedStepId"].is_null(), "{dropped}");
    assert_eq!(children[1]["name"], "zoe");
    assert_eq!(children[1]["unmergedStepId"], dropped["stepId"]);
    assert!(!lea.exists());

    let merged = run(&zoe, &["weave"], true);
    assert_eq!(merged["target"], "main");
    assert_eq!(merged["inheritedStepId"], dropped["stepId"]);
    assert_eq!(read(&family.project, "lea.txt").unwrap(), "not merged\n");
    step(&tom, "tom.txt", "tom\n");
    let merged = run(&tom, &["weave"], true);
    assert_eq!(merged["target"], "main");
    assert!(merged["inheritedStepId"].is_null(), "{merged}");
}

/// Each waits for the one before, whichever folder it runs in.
#[test]
fn rooms_merge_into_their_parent_all_at_once() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let names = ["one", "two", "three", "four", "five"];
    let children = names.map(|name| family.room(&lea, name));
    for (name, child) in names.iter().zip(&children) {
        step(child, name, "done");
    }
    step(&lea, "lea.txt", "lea\n");
    let merges = children.iter().map(|child| {
        let mut command = layrs(child, &["weave"]);
        command.stdout(Stdio::piped()).spawn().unwrap()
    });
    for merge in merges.collect::<Vec<_>>() {
        let output = merge.wait_with_output().unwrap();
        let answer = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{answer}");
    }
    for name in names {
        assert_eq!(read(&lea, name).unwrap(), "done");
    }
    assert_eq!(run(&lea, &["status"], true)["dirty"], false);
}
