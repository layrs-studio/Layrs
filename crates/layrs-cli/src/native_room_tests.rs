use super::*;
use crate::args::{CliCommand, GlobalFlags};
use std::fs;

#[path = "../../layrs-client-core/tests/temp_dir/mod.rs"]
mod temp_dir;

/// What is written in a Room between the capture of its drop and the deletion
/// of its folder is kept: the drop refuses and puts the folder back, also when
/// told to delete ignored files.
#[test]
fn a_drop_refuses_what_changed_since_its_capture() {
    let root = temp_dir::TempDir::new("room-drop");
    let folder = root.join("room");
    fs::create_dir_all(root.join("project")).unwrap();
    fs::write(root.join("project/a.txt"), b"one").unwrap();
    let project = NativeWorkspace::initialize(root.join("project"), "Rooms").unwrap();
    let new = RoomCommand::New {
        name: "agent".into(),
        physical: true,
        dir: Some(folder.clone()),
    };
    let globals = GlobalFlags {
        space: Some(root.join("project")),
        json: true,
    };
    let cli = Cli {
        globals,
        command: CliCommand::Room(new.clone()),
    };
    run(&cli, &new).unwrap();
    let mut room = project.room("agent").unwrap();
    let (head, identity, _) = capture_before_drop(&cli, &project, &mut room, false).unwrap();
    let identity = identity.unwrap();

    fs::write(folder.join("a.txt"), b"two").unwrap();
    fs::write(folder.join("new.txt"), b"new").unwrap();
    for discard_ignored in [false, true] {
        let refused = drop_physical_folder(&project, &room, &identity, &head, discard_ignored);
        let message = refused.unwrap_err().message;
        assert!(
            message.contains("changed") && message.contains("a.txt, new.txt"),
            "{message}"
        );
        assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"two");
        assert_eq!(fs::read(folder.join("new.txt")).unwrap(), b"new");
    }

    // A retirement refused before it is published puts the folder back too:
    // here the record names the project's own folder.
    let (head, _, _) = capture_before_drop(&cli, &project, &mut room, false).unwrap();
    room.worktree_id = Some(project.worktree_id().as_str().to_owned());
    let refused = drop_physical_folder(&project, &room, &identity, &head, false);
    let message = refused.unwrap_err().message;
    assert!(message.contains("cannot retire"), "{message}");
    assert_eq!(fs::read(folder.join("a.txt")).unwrap(), b"two");

    // A program at work in the folder writes on after the last check. The date it
    // gives to a file does not count, nor does the loss of another name, here or in
    // a cache that lends its files.
    #[cfg(unix)]
    {
        let date = |file: &Path, at| fs::File::open(file).unwrap().set_modified(at).unwrap();
        let (cached, elsewhere) = (root.join("cached"), root.join("elsewhere"));
        fs::write(&cached, b"lent").unwrap();
        for (file, name) in [
            (&cached, &elsewhere),
            (&cached, &folder.join("lent.txt")),
            (&folder.join("a.txt"), &folder.join("twin.txt")),
        ] {
            fs::hard_link(file, name).unwrap();
        }
        let later = std::time::SystemTime::now() + Duration::from_secs(3600);
        date(&folder.join("new.txt"), later);
        std::thread::sleep(Duration::from_millis(50));
        let aside = set_aside(&folder, &identity).unwrap().unwrap();
        fs::remove_file(&elsewhere).unwrap();
        fs::write(aside.join("late.txt"), b"late").unwrap();
        date(&aside.join("late.txt"), std::time::UNIX_EPOCH);
        let aside = aside.to_str().unwrap().to_owned();
        assert_eq!(purge_dropped(&[aside, identity]), 0);
        let left = fs::read_dir(&folder).unwrap();
        let left: Vec<_> = left.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, ["late.txt"]);
    }
}

/// A merge under way may end in the Room to drop, which none did before.
#[test]
fn a_drop_reads_the_other_rooms_once_no_merge_is_under_way() {
    let root = temp_dir::TempDir::new("room-drop-merge");
    fs::create_dir_all(root.join("project")).unwrap();
    let project = NativeWorkspace::initialize(root.join("project"), "Rooms").unwrap();
    let globals = GlobalFlags {
        space: Some(root.join("project")),
        json: true,
    };
    let run_here = |command: RoomCommand| {
        let cli = Cli {
            globals: globals.clone(),
            command: CliCommand::Room(command.clone()),
        };
        run(&cli, &command).unwrap()
    };
    for name in ["lea", "xav"] {
        run_here(RoomCommand::New {
            name: name.into(),
            physical: true,
            dir: Some(root.join(name)),
        });
    }
    let (into, mut merged) = (project.room("lea").unwrap(), project.room("xav").unwrap());
    let merge = project.lock_merges().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            run_here(RoomCommand::Drop {
                name: Some("lea".into()),
                force: true,
                full: false,
                discard_ignored: false,
            })
        });
        std::thread::sleep(Duration::from_millis(100));
        merged.merged_layer_id = Some(into.layer_id);
        project.update_room(&merged).unwrap();
        drop(merge);
    });
    assert_eq!(project.room("xav").unwrap().merged_layer_id, None);
}
