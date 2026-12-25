//! A `room merge` killed between the Weave it accepted and the Room's record.
mod command;

use command::*;
use serde_json::Value;
use std::fs;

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
