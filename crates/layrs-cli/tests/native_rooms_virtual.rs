//! Virtual Rooms (ADR 0025) on real Windows CFAPI. Opt-in: run explicitly with
//! LAYRS_VFS_TEST_PARENT set to an existing disposable local NTFS directory.
//! Covers change detection without reopening files (in-sync placeholders and
//! the change index), `.layrsignore`, renames inside the Room, and `drop`.
#![cfg(windows)]
mod command;

use command::*;
use layrs_client_core::native_scm::{
    NativeWorkspace, VfsHostClient, VfsHostCommand, VfsHostResponse, VfsHostTicket,
    unregister_virtual_room,
};
use layrs_core::scm::WorktreeId;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// Stops the host of `ticket` (bounded) if the test panics while it may
/// still run, so a failed assertion never leaves it holding its lease.
struct HostGuard(VfsHostTicket);
impl HostGuard {
    fn new(ticket: &Value) -> Self {
        Self(serde_json::from_value(ticket.clone()).unwrap())
    }
}
impl Drop for HostGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let result = VfsHostClient::open(&self.0).and_then(|client| {
            client.request_with_timeout(VfsHostCommand::Stop {}, Duration::from_secs(3))
        });
        if !matches!(result, Ok(VfsHostResponse::Ok { .. })) {
            eprintln!(
                "host stop not confirmed (already stopped?): endpoint {}",
                self.0.endpoint_id
            );
        }
    }
}

fn fixture() -> PathBuf {
    let parent = PathBuf::from(
        std::env::var_os("LAYRS_VFS_TEST_PARENT")
            .expect("set an explicit disposable LAYRS_VFS_TEST_PARENT"),
    );
    assert!(parent.is_absolute() && parent.is_dir());
    let root = parent.join(format!(
        "virtual-rooms-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(root.join("project/src")).unwrap();
    eprintln!("virtual Room fixture retained: {}", root.display());
    root
}

#[test]
#[ignore = "real CFAPI virtual Room; explicit disposable LAYRS_VFS_TEST_PARENT required"]
fn virtual_room_detects_edits_renames_and_ignores_without_reopening_files() {
    let root = fixture();
    let project = root.join("project");
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    fs::write(project.join("src/b.txt"), b"b content\n").unwrap();
    fs::write(project.join("readme.txt"), b"readme\n").unwrap();
    fs::write(project.join("cache"), b"tracked\n").unwrap();
    fs::write(project.join(".layrsignore"), b"build/\ncache/\n").unwrap();
    run(&project, &["init", "Virtual Rooms"], true);
    let dir = root.join("rooms").join("agent-v");
    let created = run(
        &project,
        &[
            "room",
            "new",
            "agent-v",
            "--virtual",
            "--dir",
            dir.to_str().unwrap(),
        ],
        true,
    );
    assert_eq!(created["room"]["kind"], "virtual");
    let _host = HostGuard::new(&created["room"]["ticket"]);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());

    // Reading every file hydrates it; nothing changed.
    for file in ["src/a.txt", "src/b.txt", "readme.txt"] {
        assert_eq!(
            fs::read(room.join(file)).unwrap(),
            fs::read(project.join(file)).unwrap()
        );
    }
    let step = run(&room, &["room", "step"], true);
    assert_eq!(step["step"]["changed"], false, "{step}");

    // A same-size edit clears the placeholder's in-sync state: it is seen.
    fs::write(room.join("src/a.txt"), b"A\n").unwrap();
    assert_eq!(run(&room, &["room", "step"], true)["step"]["changed"], true);
    // Unchanged again: the hashed file is now known to the change index.
    assert_eq!(
        run(&room, &["room", "step"], true)["step"]["changed"],
        false
    );

    // New files: an ignored build output is neither read nor captured.
    fs::create_dir_all(room.join("build")).unwrap();
    fs::write(room.join("build/out.bin"), vec![7u8; 4096]).unwrap();
    fs::write(room.join("src/new.txt"), b"new\n").unwrap();
    // A tracked file replaced by an ignored folder: its deletion is captured,
    // the folder's content is not.
    fs::remove_file(room.join("cache")).unwrap();
    fs::create_dir(room.join("cache")).unwrap();
    fs::write(room.join("cache/local.bin"), b"local\n").unwrap();
    // A rename inside the Room is accepted and captured at its new path.
    fs::rename(room.join("src/b.txt"), room.join("src/b2.txt")).unwrap();
    assert_eq!(run(&room, &["room", "step"], true)["step"]["changed"], true);

    let merged = run(&project, &["room", "merge", "agent-v"], true);
    assert_eq!(merged["merged"], true, "{merged}");
    assert_eq!(fs::read(project.join("src/a.txt")).unwrap(), b"A\n");
    assert_eq!(fs::read(project.join("src/new.txt")).unwrap(), b"new\n");
    assert_eq!(
        fs::read(project.join("src/b2.txt")).unwrap(),
        b"b content\n"
    );
    assert!(!project.join("src/b.txt").exists());
    assert!(
        !project.join("build").exists(),
        "ignored output must not be merged"
    );

    // Merged and verified, but the ignored output exists only in the
    // folder: the drop refuses until told to delete it.
    let refused = run(&project, &["room", "drop", "agent-v"], false);
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains("build") && message.contains("cache"),
        "{refused}"
    );
    assert_eq!(fs::read(room.join("build/out.bin")).unwrap().len(), 4096);
    let dropped = run(
        &project,
        &["room", "drop", "agent-v", "--discard-ignored"],
        true,
    );
    assert_eq!(dropped["dropped"], true);
    assert!(!room.exists());
    assert_eq!(
        run(&project, &["room", "list"], true)["rooms"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

/// What is written in a virtual Room between the capture of its drop and the deletion
/// of its folder is kept: the drop refuses, and the Room goes on.
#[test]
#[ignore = "real CFAPI virtual Room; explicit disposable LAYRS_VFS_TEST_PARENT required"]
fn virtual_room_drop_refuses_what_changed_since_its_capture() {
    let root = fixture();
    let project = root.join("project");
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    fs::write(project.join("large.bin"), vec![7; 3 << 20]).unwrap();
    fs::write(project.join(".layrsignore"), b"build/\n").unwrap();
    run(&project, &["init", "Virtual drop"], true);
    let dir = root.join("rooms").join("agent-l");
    let dir = dir.to_str().unwrap();
    let created = run(
        &project,
        &["room", "new", "agent-l", "--virtual", "--dir", dir],
        true,
    );
    let _host = HostGuard::new(&created["room"]["ticket"]);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    fs::create_dir(room.join("build")).unwrap();
    fs::write(room.join("build/out.bin"), b"out").unwrap();
    fs::write(room.join("captured.txt"), b"captured\n").unwrap();

    // The drop captures, then waits for the merges, which this test holds.
    let workspace = NativeWorkspace::open(&project).unwrap();
    let worktree = created["room"]["worktreeId"].as_str().unwrap();
    let worktree = WorktreeId::parse(worktree).unwrap();
    let last_step = || workspace.last_step(&worktree).unwrap();
    let before = last_step();
    let merges = workspace.lock_merges().unwrap();
    let drop_room = |success| {
        let args = ["room", "drop", "agent-l", "--force", "--discard-ignored"];
        run(&project, &args, success)
    };
    let refused = std::thread::scope(|scope| {
        let refused = scope.spawn(|| drop_room(false));
        while last_step() == before && !refused.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // The host answers once it has ended the capture.
        run(&project, &["room", "status", "agent-l"], true);
        fs::write(room.join("src/a.txt"), b"A\n").unwrap();
        fs::write(room.join("late.txt"), b"late\n").unwrap();
        fs::write(room.join("build/late.bin"), b"late").unwrap();
        drop(merges);
        refused.join().unwrap()
    });
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("late.txt, src/a.txt."), "{refused}");
    assert_eq!(fs::read(room.join("src/a.txt")).unwrap(), b"A\n");
    assert_eq!(fs::read(room.join("late.txt")).unwrap(), b"late\n");
    assert_eq!(fs::read(room.join("large.bin")).unwrap(), vec![7; 3 << 20]);

    let dropped = drop_room(true);
    assert!(!room.exists());
    let step = dropped["stepId"].as_str().unwrap();
    run(&project, &["restore", step, "--path", "late.txt"], true);
    assert_eq!(fs::read(project.join("late.txt")).unwrap(), b"late\n");
    wait_deleted(Path::new(dropped["purging"].as_str().unwrap()));
}

/// The next drop finishes one that stopped once it had retired the Room and begun to
/// delete its folder, and still reads what is left there.
#[test]
#[ignore = "real CFAPI virtual Room; explicit disposable LAYRS_VFS_TEST_PARENT required"]
fn virtual_room_drop_finishes_one_that_stopped_part_way() {
    let root = fixture();
    let project = root.join("project");
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    run(&project, &["init", "Virtual stop"], true);
    let dir = root.join("rooms").join("agent-s");
    let dir = dir.to_str().unwrap();
    let created = run(
        &project,
        &["room", "new", "agent-s", "--virtual", "--dir", dir],
        true,
    );
    let _host = HostGuard::new(&created["room"]["ticket"]);
    let ticket = root.join("ticket.json");
    fs::write(&ticket, created["room"]["ticket"].to_string()).unwrap();
    run(
        &project,
        &["vfs", "stop", "--ticket", ticket.to_str().unwrap()],
        true,
    );
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    let aside = room.with_file_name(".agent-s.dropped-1");
    fs::rename(&room, &aside).unwrap();
    let workspace = NativeWorkspace::open(&project).unwrap();
    let worktree = created["room"]["worktreeId"].as_str().unwrap();
    workspace.retire_worktree(worktree).unwrap();
    unregister_virtual_room(&room)
        .or_else(|_| unregister_virtual_room(&aside))
        .unwrap();
    fs::remove_file(aside.join(".layrs")).unwrap();

    let drop_room = |success| run(&project, &["room", "drop", "agent-s"], success);
    fs::write(aside.join("late.txt"), b"late\n").unwrap();
    let refused = drop_room(false);
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("changed since: late.txt."), "{refused}");
    fs::remove_file(aside.join("late.txt")).unwrap();
    // Not the file that its host had there.
    fs::create_dir(aside.join(".layrs")).unwrap();
    fs::write(aside.join(".layrs/late.txt"), b"late\n").unwrap();
    drop_room(false);
    assert!(aside.join("src/a.txt").exists());
    fs::remove_dir_all(aside.join(".layrs")).unwrap();
    assert_eq!(drop_room(true)["resumed"], true);
    wait_deleted(&aside);
}

fn wait_deleted(folder: &Path) {
    for _ in 0..600 {
        if !folder.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{} was not deleted", folder.display());
}

#[test]
#[ignore = "real CFAPI virtual Room; explicit disposable LAYRS_VFS_TEST_PARENT required"]
fn virtual_room_drop_keeps_unmerged_work() {
    let root = fixture();
    let project = root.join("project");
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    run(&project, &["init", "Virtual Drop"], true);
    let dir = root.join("rooms").join("agent-w");
    let room = PathBuf::from(
        run(
            &project,
            &[
                "room",
                "new",
                "agent-w",
                "--virtual",
                "--dir",
                dir.to_str().unwrap(),
            ],
            true,
        )["room"]["path"]
            .as_str()
            .unwrap(),
    );
    fs::write(room.join("src/a.txt"), b"unmerged\n").unwrap();
    let refused = run(&project, &["room", "drop", "agent-w"], false);
    assert!(refused["message"].as_str().unwrap().contains("not merged"));
    assert_eq!(fs::read(room.join("src/a.txt")).unwrap(), b"unmerged\n");
    // --force drops the folder; the work stays on the Room's Layer.
    let forced = run(&project, &["room", "drop", "agent-w", "--force"], true);
    assert_eq!(forced["unmergedKept"], true);
    assert!(!room.exists());
}

/// A host restarted by hand (`vfs stop`, then `vfs start`) holds the Room's
/// lease under a ticket the Room never recorded: Room commands adopt it
/// instead of starting a second host, which could not take the lease.
#[test]
#[ignore = "real CFAPI virtual Room; explicit disposable LAYRS_VFS_TEST_PARENT required"]
fn virtual_room_adopts_a_host_restarted_by_hand() {
    let root = fixture();
    let project = root.join("project");
    fs::write(project.join("src/a.txt"), b"a\n").unwrap();
    run(&project, &["init", "Virtual Restart"], true);
    let dir = root.join("rooms").join("agent-r");
    let created = run(
        &project,
        &[
            "room",
            "new",
            "agent-r",
            "--virtual",
            "--dir",
            dir.to_str().unwrap(),
        ],
        true,
    );
    let _created_host = HostGuard::new(&created["room"]["ticket"]);
    let room = PathBuf::from(created["room"]["path"].as_str().unwrap());
    let recorded = root.join("recorded-ticket.json");
    fs::write(
        &recorded,
        serde_json::to_vec(&created["room"]["ticket"]).unwrap(),
    )
    .unwrap();
    run(
        &project,
        &["vfs", "stop", "--ticket", recorded.to_str().unwrap()],
        true,
    );
    let started = run(&project, &["vfs", "start", room.to_str().unwrap()], true);
    let _started_host = HostGuard::new(&started["ticket"]);
    assert_ne!(
        started["ticket"]["endpointId"],
        created["room"]["ticket"]["endpointId"]
    );
    run(&project, &["room", "status", "agent-r"], true);
    assert_eq!(
        run(&project, &["room", "list"], true)["rooms"][0]["ticket"],
        started["ticket"],
        "the live host's ticket is recorded"
    );
    fs::write(room.join("src/a.txt"), b"edited under the restarted host\n").unwrap();
    assert_eq!(run(&room, &["room", "step"], true)["step"]["changed"], true);
    let dropped = run(&project, &["room", "drop", "agent-r", "--force"], true);
    assert_eq!(dropped["dropped"], true);
    assert!(!room.exists());
}
