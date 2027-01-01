//! Rooms made from Rooms (ADR 0025), and the merges between their folders.
mod command;

use command::*;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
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

    /// The folder of a new Layer, side, which is no Room.
    fn side(&self) -> PathBuf {
        run(&self.project, &["layer", "create", "side"], true);
        self.on_side("side")
    }

    /// A new folder on the Layer side.
    fn on_side(&self, name: &str) -> PathBuf {
        let folder = self.root.directory(name);
        let open = ["worktree", "create", text(&folder), "--layer", "side"];
        let open = [&open[..], &["--step", "@layer:side"]].concat();
        run(&self.project, &open, true);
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
fn the_name_of_a_layer_is_its_last_step_in_the_project() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    let main = step(&family.project, "main.txt", "since\n");
    let own = step(&lea, "lea.txt", "since\n");
    for folder in [&family.project, &lea] {
        for (layer, last) in [("main", &main), ("room/lea", &own)] {
            let history = run(folder, &["history", layer, "--limit", "1"], true);
            assert_eq!(history["steps"][0]["stepId"], *last, "{layer}: {history}");
        }
    }
    // No folder is on `main` any more: the project has what is merged there.
    run(&family.project, &["layer", "create", "side"], true);
    run(&family.project, &["layer", "use", "side"], true);
    let merged = run(&lea, &["weave"], true)["weave"]["stepId"].take();
    for folder in [&family.project, &lea] {
        let history = run(folder, &["history", "main", "--limit", "1"], true);
        assert_eq!(history["steps"][0]["stepId"], merged, "{history}");
    }
    // Another folder on `side`, which goes on, then the project does.
    let (one, kim) = (family.on_side("one"), family.room(&family.project, "kim"));
    let last = |ok| run(&kim, &["history", "side", "--limit", "1"], ok);
    let since = step(&one, "one.txt", "since\n");
    assert_eq!(last(true)["steps"][0]["stepId"], since);
    let other = step(&family.project, "other.txt", "since\n");
    let refused = last(false)["message"].take();
    for step in [&since, &other] {
        let step = step.as_str().unwrap();
        assert!(refused.as_str().unwrap().contains(step), "{refused}");
    }
}

#[test]
fn a_step_that_the_project_took_back_is_not_the_last_of_its_layer() {
    let family = Family::new();
    let main = step(&family.project, "main.txt", "one\n");
    step(&family.project, "main.txt", "two\n");
    let lea = family.room(&family.project, "lea");
    while read(&family.project, "main.txt").unwrap() != "one\n" {
        run(&family.project, &["undo"], true);
    }
    let history = run(&lea, &["history", "main", "--limit", "1"], true);
    assert_eq!(history["steps"][0]["stepId"], main, "{history}");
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
    let stopped = conflicted(&mut layrs(&lea, &["merge", "tom"]));
    assert_eq!(stopped["conflicts"], brought["conflicts"]);
    keep(&tom, &brought, &own);
    assert_eq!(run(&tom, &["weave"], true)["merged"], true);
    assert_eq!(read(&lea, "a.txt").unwrap(), "tom\n");
    assert_eq!(run(&lea, &["status"], true)["conflicted"], false);
}

/// The project kept the conflict of a merge. The Room that brings it there and
/// resolves it is merged in its place, and one that only carries it takes that.
#[test]
fn a_room_resolves_the_conflict_that_the_project_stands_on() {
    let family = Family::new();
    let tom = family.room(&family.project, "tom");
    step(&family.project, "a.txt", "main\n");
    let own = step(&tom, "a.txt", "tom\n");
    conflicted(&mut layrs(&family.project, &["merge", "tom"]));
    let zoe = family.room(&tom, "zoe");
    step(&zoe, "zoe.txt", "zoe\n");
    conflicted(&mut layrs(&zoe, &["merge", "main"]));
    let brought = conflicted(&mut layrs(&tom, &["merge", "main"]));
    for (folder, args) in [
        (&tom, &["weave"][..]),
        (&tom, &["weave", "--capture"]),
        (&family.project, &["merge", "tom", "--preview"]),
    ] {
        let refused = conflicted(&mut layrs(folder, args));
        assert_eq!(refused["conflicts"], brought["conflicts"]);
    }
    keep(&tom, &brought, &own);
    let preview = run(&tom, &["weave", "--preview"], true);
    assert_eq!(preview["conflicts"], serde_json::json!([]));
    // What stops it now is an edit, no longer the conflict.
    write(&family.project, "a.txt", "an edit\n");
    let refused = run(&tom, &["weave"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("local changes"), "{message}");
    write(&family.project, "a.txt", "main\n");
    assert_eq!(run(&tom, &["weave"], true)["merged"], true);
    assert_eq!(read(&family.project, "a.txt").unwrap(), "tom\n");
    let preview = run(&zoe, &["merge", "main", "--preview"], true);
    assert_eq!(preview["conflicts"], serde_json::json!([]));
    assert_eq!(run(&zoe, &["merge", "main"], true)["merged"], true);
    assert_eq!(run(&zoe, &["status"], true)["conflicted"], false);
    assert_eq!(read(&zoe, "a.txt").unwrap(), "tom\n");
    assert_eq!(read(&zoe, "zoe.txt").unwrap(), "zoe\n");
    let on_a_conflict = || run(&family.project, &["status"], true)["conflicted"].take();
    assert_eq!(on_a_conflict(), false);
    run(&family.project, &["undo"], true);
    assert_eq!(on_a_conflict(), true);
    assert_eq!(read(&family.project, "a.txt").unwrap(), "main\n");
}

/// Asked again, a merge that left a conflict is still not made, nor is another,
/// whether or not a folder is on the Layer.
#[test]
fn a_merge_that_waits_for_its_conflict_is_not_made() {
    for (layer, changed, is_moved) in [
        ("main", "zoe.txt", false),
        ("side", "zoe.txt", false),
        ("main", "a.txt", true),
    ] {
        let family = Family::new();
        let tom = family.room(&family.project, "tom");
        let zoe = family.room(&family.project, "zoe");
        step(&zoe, changed, "zoe\n");
        if is_moved {
            // Into a folder named as a file was: one path of the conflict is under another.
            let [from, folder] = ["a.txt", "b.txt"].map(|file| family.project.join(file));
            fs::remove_file(&folder).unwrap();
            fs::create_dir(&folder).unwrap();
            fs::rename(from, folder.join("a.txt")).unwrap();
            run(&family.project, &["step"], true);
        } else {
            step(&family.project, "a.txt", "main\n");
        }
        step(&tom, "a.txt", "tom\n");
        run(&family.project, &["layer", "create", "side"], true);
        run(&family.project, &["layer", "use", layer], true);
        let merge = ["merge", "tom", "--into", "main"];
        let left = conflicted(&mut layrs(&family.project, &merge));
        for (folder, args) in [
            (&family.project, &merge[..]),
            (&family.project, &[&merge[..], &["--preview"]].concat()),
            (&tom, &["weave"]),
            (&family.project, &["merge", "zoe", "--into", "main"]),
        ] {
            let again = conflicted(&mut layrs(folder, args));
            assert_eq!(again["conflicts"], left["conflicts"]);
            assert_eq!(again["merged"], false);
        }
        let refused = run(&tom, &["room", "drop"], false);
        let message = refused["message"].as_str().unwrap();
        assert!(message.contains("not merged yet"), "{message}");
        if is_moved {
            // A part of it that zoe changed stops the whole.
            let refused = conflicted(&mut layrs(&zoe, &["merge", "main"]));
            assert_eq!(refused["conflicts"], left["conflicts"]);
            assert_eq!(run(&zoe, &["status"], true)["conflicted"], false);
            let mut merge = Command::new(env!("CARGO_BIN_EXE_layrs"));
            let refused = merge.current_dir(&zoe).args(["merge", "main"]).output();
            let refused = String::from_utf8(refused.unwrap().stdout).unwrap();
            let see = format!("--layer main` in {}", text(&family.project));
            assert!(refused.contains(&see), "{refused}");
        }
    }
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
fn a_room_and_its_parent_that_each_brought_the_project_still_merge() {
    let family = Family::new();
    let dad = family.room(&family.project, "dad");
    let kid = family.room(&dad, "kid");
    for round in ["1", "2"] {
        step(&family.project, "a.txt", round);
        step(&dad, "dad.txt", round);
        step(&kid, "kid.txt", round);
        for room in [&dad, &kid] {
            run(room, &["merge", "main"], true);
        }
        let changed = run(&kid, &["weave"], true);
        assert_eq!(changed["conflicts"], Value::Array(vec![]));
        for (file, text) in [("a.txt", round), ("dad.txt", round), ("kid.txt", round)] {
            assert_eq!(read(&dad, file).as_deref(), Some(text), "{file}");
        }
    }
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
    for folder in [&family.project, &tom] {
        let refused = run(folder, &["merge", "tom"], false);
        let message = refused["message"].as_str().unwrap();
        assert!(message.contains("Several Rooms or Layers"), "{message}");
    }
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
    let side = family.side();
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

/// Its merges and its drop go by its Layer.
#[test]
fn a_room_stays_on_its_layer_alone() {
    let family = Family::new();
    let tom = family.room(&family.project, "tom");
    write(&tom, "tom.txt", "not captured\n");
    let refused = |folder: &Path, args: &[&str], hint: &str| {
        let message = run(folder, args, false)["message"].take();
        assert!(message.as_str().unwrap().contains(hint), "{message}");
    };
    refused(&tom, &["layer", "use", "main"], "layrs merge LAYER");
    assert_eq!(run(&tom, &["status"], true)["dirty"], true);

    let hint = "layrs merge room/tom";
    refused(&family.project, &["layer", "use", "room/tom"], hint);
    let other = family.root.directory("other");
    let open = ["worktree", "create", text(&other), "--layer", "room/tom"];
    let open = [&open[..], &["--step", "@layer:room/tom"]].concat();
    refused(&family.project, &open, hint);
    run(&family.project, &["room", "drop", "tom", "--force"], true);
    run(&family.project, &["layer", "use", "room/tom"], true);
    assert_eq!(read(&family.project, "tom.txt").unwrap(), "not captured\n");
}

/// The Room tom, that an older version let go to `main`, and its last Step there.
fn on_another_layer(family: &Family) -> (PathBuf, Value) {
    let tom = family.room(&family.project, "tom");
    step(&tom, "tom.txt", "on its Layer\n");
    let record = family.project.join(".layrs/rooms/tom.json");
    let aside = family.root.join("tom.json");
    fs::rename(&record, &aside).unwrap();
    run(&tom, &["layer", "use", "main"], true);
    fs::rename(&aside, &record).unwrap();
    let last = step(&tom, "main.txt", "on main\n");
    (tom, last)
}

#[test]
fn a_room_left_on_another_layer_comes_back_with_all_of_its_work() {
    let family = Family::new();
    let (tom, _) = on_another_layer(&family);

    // No other folder is on `main`: the Room is not to answer for it.
    run(&family.project, &["layer", "create", "side"], true);
    run(&family.project, &["layer", "use", "side"], true);
    let drop = ["room", "drop", "tom"];
    for (folder, args) in [(&tom, &["weave"][..]), (&family.project, &drop)] {
        let refused = run(folder, args, false);
        let message = refused["message"].as_str().unwrap();
        assert!(message.contains("not on its own Layer"), "{message}");
    }
    run(&family.project, &["layer", "use", "main"], true);
    run(&tom, &["layer", "use", "room/tom"], true);
    run(&tom, &["merge", "main"], true);
    run(&tom, &["weave"], true);
    assert_eq!(run(&family.project, &drop, true)["unmergedKept"], false);
    for file in ["tom.txt", "main.txt"] {
        assert!(read(&family.project, file).is_some(), "{file}");
    }
}

#[test]
fn a_room_left_on_another_layer_without_its_folder_is_dropped_by_force() {
    let family = Family::new();
    let (tom, last) = on_another_layer(&family);
    let drop = ["room", "drop", "tom", "--force"];
    run(&family.project, &drop, false);
    fs::remove_dir_all(&tom).unwrap();
    run(&family.project, &drop[..3], false);
    let dropped = run(&family.project, &drop, true);
    assert_eq!(dropped["stepId"], last);
    // Its own Layer keeps what it did there.
    run(&family.project, &["merge", last.as_str().unwrap()], true);
    run(&family.project, &["merge", "room/tom"], true);
    for file in ["tom.txt", "main.txt"] {
        assert!(read(&family.project, file).is_some(), "{file}");
    }
}

/// The Store still has the work of a folder that was deleted by hand.
#[test]
fn a_layer_is_merged_without_the_folder_that_followed_it() {
    let family = Family::new();
    let side = family.side();
    let last = step(&side, "side.txt", "side\n");
    let tom = family.room(&side, "tom");
    fs::remove_dir_all(&side).unwrap();
    let merged = run(&family.project, &["weave", "side"], true);
    assert_eq!(merged["sourceHeads"], serde_json::json!([last]));
    assert_eq!(read(&family.project, "side.txt").unwrap(), "side\n");
    let into = ["weave", "main", "--into", "side"];
    assert_eq!(run(&family.project, &into, true)["materialized"], false);

    step(&tom, "tom.txt", "tom\n");
    let refused = run(&family.project, &["room", "drop", "tom"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("--into side"), "{message}");
    run(&tom, &["weave"], true);
    run(&tom, &["room", "drop"], true);
}

/// Each folder on a Layer has the work done in it: a merge takes it from them all,
/// and a Room merged in one of them can go.
#[test]
fn a_layer_is_what_every_folder_that_follows_it_holds() {
    let family = Family::new();
    let folders = [family.side(), family.on_side("other")];
    for (folder, name) in folders.iter().zip(["tom", "zoe"]) {
        let room = family.room(folder, name);
        step(&room, name, "from its Room\n");
        run(folder, &["weave", name], true);
        run(folder, &["room", "drop", name], true);
        run(&family.project, &["weave", "side"], true);
        assert!(read(&family.project, name).is_some(), "{name}");
    }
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

/// What a dropped Room keeps on its Layer is merged nowhere.
#[test]
fn a_room_is_not_let_go_for_what_a_dropped_one_holds() {
    let family = Family::new();
    let lea = family.room(&family.project, "lea");
    step(&lea, "lea.txt", "lea\n");
    family.room(&lea, "tom");
    let zoe = family.room(&lea, "zoe");
    let own = step(&zoe, "zoe.txt", "zoe\n");
    run(&zoe, &["weave"], true);
    let kim = family.room(&family.project, "kim");
    step(&kim, "kim.txt", "kim\n");
    run(&kim, &["weave", "--into", "lea"], true);
    let ivy = family.room(&family.project, "ivy");
    let eve = family.room(&ivy, "eve");
    step(&eve, "eve.txt", "eve\n");
    run(&family.project, &["layer", "create", "side"], true);
    run(&eve, &["weave", "--into", "side"], true);
    let drop =
        |args: &[&str], done| run(&family.project, &[&["room", "drop"], args].concat(), done);
    drop(&["tom", "--force"], true);
    let refused = drop(&["lea"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("has work not merged yet"), "{message}");
    let dropped = drop(&["lea", "--force"], true);
    assert_eq!(dropped["children"][0]["unmergedStepId"], own);
    for merged_into_it in ["zoe", "kim"] {
        let refused = drop(&[merged_into_it], false);
        let message = refused["message"].as_str().unwrap();
        assert!(message.contains("has work not merged yet"), "{message}");
    }

    // What another Layer took does not depend on the parent.
    let ann = family.room(&ivy, "ann");
    run(&kim, &["weave", "--into", "ann"], true);
    run(&ann, &["weave"], true);
    drop(&["ann"], true);
    drop(&["kim"], true);
    drop(&["ivy", "--force"], true);
    drop(&["eve"], true);

    // The work it began on is told, not its own.
    let merged = run(&family.project, &["weave", "zoe"], true);
    assert_ne!(merged["inheritedStepId"], own);
    assert!(merged["inheritedStepId"].is_string(), "{merged}");
    assert_eq!(read(&family.project, "zoe.txt").unwrap(), "zoe\n");
    assert_eq!(drop(&["zoe"], true)["unmergedKept"], false);
}

/// Also a Room made after the one that merges it, which does not see its Layer.
#[test]
fn a_side_of_a_conflict_has_the_name_of_its_room() {
    let names = ["lea", "tom"];
    for (at, other) in [(0, "tom"), (1, "lea")] {
        let family = Family::new();
        let rooms = names.map(|name| family.room(&family.project, name));
        for (name, room) in names.iter().zip(&rooms) {
            step(room, "a.txt", name);
        }
        let layer = format!("room/{}", names[at]);
        let room = &rooms[at];
        let merged = conflicted(&mut layrs(room, &["merge", other, "--into", &layer]));
        let conflict = merged["conflicts"][0]["conflictId"].as_str().unwrap();
        let shown = ["conflict-variant", conflict, "--layer", &layer];
        let shown = run(room, &shown, true);
        let text = format!(
            "<<<<<<< {layer}\n{}\n=======\n{other}\n>>>>>>> room/{other}\n",
            names[at]
        );
        assert_eq!(shown["text"], text);
    }
}

/// The one who settles a block did not choose the rest of the file: both folders took what
/// the other had before.
#[test]
fn a_file_merges_by_lines_after_a_block_was_settled() {
    let family = Family::new();
    let (main, text) = (&family.project, ["first", "1", "2", "3", "4", "last"]);
    let with = |changes: [(usize, &str); 2]| {
        let mut lines = text;
        changes.map(|(line, new)| lines[line] = new);
        lines.map(|line| format!("{line}\n")).concat()
    };
    step(main, "a.txt", &with([(0, "first"), (5, "last")]));
    let lea = family.room(main, "lea");
    let ours = step(main, "a.txt", &with([(0, "main"), (5, "last")]));
    step(main, "a.txt", &with([(0, "main again"), (5, "last")]));
    let theirs = step(&lea, "a.txt", &with([(0, "first"), (5, "lea")]));
    run(main, &["weave", theirs.as_str().unwrap()], true);
    run(&lea, &["weave", ours.as_str().unwrap()], true);
    let tom = family.room(&lea, "tom");
    step(&lea, "a.txt", &with([(0, "main"), (5, "lea again")]));
    step(&tom, "a.txt", &with([(0, "main"), (5, "tom")]));
    let open = conflicted(&mut layrs(&lea, &["weave", "tom"]));
    let conflict = &open["conflicts"][0];
    let [id, block] = [&conflict["conflictId"], &conflict["blocks"][0]["blockId"]];
    let term = &conflict["blocks"][0]["sideValues"][0]["termId"];
    let [id, block, term] = [id, block, term].map(|id| id.as_str().unwrap());
    let settle = [
        "resolve-block",
        id,
        block,
        "--term",
        term,
        "--layer",
        "room/lea",
    ];
    run(&lea, &settle, true);
    let settled = fs::read_to_string(lea.join("a.txt")).unwrap();
    run(main, &["weave", "lea"], true);
    let merged = fs::read_to_string(main.join("a.txt")).unwrap();
    assert_eq!(merged, settled.replace("main\n", "main again\n"));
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
