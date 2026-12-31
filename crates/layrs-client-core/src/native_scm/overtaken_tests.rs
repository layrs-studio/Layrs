//! Each command of a folder, and another one that comes exactly between what it
//! chose and what it writes: all goes as if one had run after the other.
use super::references::base_step;
use super::worktree_operations::own_worktree;
use super::*;
use layrs_core::scm::{CaptureReason, StepId};
use layrs_store_local::scm_v1::NativeStoreOpen;
use std::{
    cell::{Cell, LazyCell, RefCell},
    path::{Path, PathBuf},
    rc::Rc,
};

type Hook = Box<dyn FnMut()>;
thread_local! { static OTHER: RefCell<Option<Hook>> = const { RefCell::new(None) }; }

/// Called where a command writes: it holds nothing that another one waits for.
pub(super) fn before_write() {
    if let Some(mut other) = OTHER.take() {
        other();
        OTHER.set(Some(other));
    }
}

/// `before_write`, where the `session` in which the command read is handed on.
pub(super) fn before_write_in(session: Option<NativeStoreOpen>) -> Option<NativeStoreOpen> {
    let kept = session.filter(|_| OTHER.with_borrow(Option::is_none));
    before_write();
    kept
}

/// A project on Layer `main`, with two Steps, and a Room with a Step to merge.
struct Project {
    here: NativeWorkspace,
    steps: [StepId; 2],
    room: NativeWorkspace,
}

/// Where a `Project` is made once, then put back as it was before each run.
struct Folder {
    at: PathBuf,
    steps: [StepId; 2],
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.at);
    }
}

impl Folder {
    fn new() -> Self {
        let name = format!("layrs-overtaken-{}", uuid::Uuid::new_v4());
        let at = std::env::temp_dir().join(name);
        let [root, there] = Self::checkouts(&at);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(&there).unwrap();
        let here = NativeWorkspace::initialize(&root, "Project").unwrap();
        let first = step(&here, "file", "one");
        here.create_layer("side").unwrap();
        let layer = here.create_layer("room").unwrap();
        let room = here.create_worktree(&there, layer.id(), &first).unwrap();
        step(&room, "from the room", "work");
        let steps = [first, step(&here, "file", "two")];
        drop((here, room));
        copy(&at.join("used"), &at.join("kept"));
        Self { at, steps }
    }

    fn checkouts(at: &Path) -> [PathBuf; 2] {
        ["project", "room"].map(|name| at.join("used").join(name))
    }

    fn project(&self) -> Project {
        copy(&self.at.join("kept"), &self.at.join("used"));
        let [here, room] = Self::checkouts(&self.at).map(|at| NativeWorkspace::open(at).unwrap());
        let steps = self.steps.clone();
        Project { here, steps, room }
    }
}

/// Makes `to` as `from`. A folder that both have stays: Layrs knows a checkout by it.
fn copy(from: &Path, to: &Path) {
    let names = |folder| {
        let entries = std::fs::read_dir(folder).unwrap();
        entries.map(|entry| entry.unwrap().file_name())
    };
    std::fs::create_dir_all(to).unwrap();
    for (there, here) in names(to).map(|name| (from.join(&name), to.join(&name))) {
        match here.is_dir() {
            true if there.is_dir() => {}
            true => std::fs::remove_dir_all(here).unwrap(),
            false => std::fs::remove_file(here).unwrap(),
        }
    }
    for (from, to) in names(from).map(|name| (from.join(&name), to.join(&name))) {
        match from.is_dir() {
            true => copy(&from, &to),
            false => drop(std::fs::copy(from, to).unwrap()),
        }
    }
}

impl Project {
    fn merge(&self) -> Result<()> {
        let work = base_step(&self.room.state()?)?;
        let main = self.here.layer_named("main")?;
        self.here.merge_steps(&[work], &main, true).map(drop)
    }

    /// What the project shows, without the IDs that differ from run to run.
    fn shows(&self) -> Vec<String> {
        let here = NativeWorkspace::open(self.here.checkout_root().unwrap()).unwrap();
        assert!(!here.needs_repair().unwrap());
        let state = here.state().unwrap();
        let on = own_worktree(&state).unwrap().active_layer_id().unwrap();
        let mut shows = vec![format!("on {}", state.layer_name(on))];
        for entry in std::fs::read_dir(here.checkout_root().unwrap()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let text = std::fs::read_to_string(&path).unwrap();
                shows.push(format!("file {:?} {text}", path.file_name().unwrap()));
            }
        }
        for layer in &state.layers {
            let heads = state.view.heads_of(layer.id());
            shows.push(format!("Layer {} {heads:?}", layer.name()));
        }
        for marker in here.markers().unwrap() {
            shows.push(format!(
                "Marker {} {}",
                marker.name(),
                marker.target_step_id()
            ));
        }
        for release in here.releases().unwrap() {
            shows.push(format!(
                "Release {} {}",
                release.version(),
                release.target_step_id()
            ));
        }
        shows.sort();
        shows
    }
}

fn step(workspace: &NativeWorkspace, name: &str, text: &str) -> StepId {
    write(workspace, name, text);
    workspace.capture().unwrap();
    base_step(&workspace.state().unwrap()).unwrap()
}

fn write(workspace: &NativeWorkspace, name: &str, text: &str) {
    std::fs::write(workspace.checkout_root().unwrap().join(name), text).unwrap();
}

fn nothing(_: &Project) {}
fn edits(project: &Project) {
    write(&project.here, "file", "edits");
}
fn conflicting(project: &Project) {
    write(&project.here, "from the room", "mine");
}
fn undone(project: &Project) {
    project.here.undo().unwrap();
}
fn undone_then_edits(project: &Project) {
    undone(project);
    edits(project);
}
fn marked(project: &Project) {
    project.here.create_marker("marked", "").unwrap();
}

type Prepare = fn(&Project);
type Act = fn(&Project) -> Result<()>;
type Command = (&'static str, Prepare, Act);

/// The name of each command, what was done before it, and itself.
const COMMANDS: [Command; 21] = [
    ("step", edits, |p| p.here.capture().map(drop)),
    ("layer create", edits, |p| {
        p.here.create_layer("new").map(drop)
    }),
    ("layer use", nothing, |p| {
        p.here.switch_layer("side").map(drop)
    }),
    ("layer use, edits", edits, |p| {
        p.here.switch_layer("side").map(drop)
    }),
    ("marker create", edits, |p| {
        p.here.create_marker("new", "").map(drop)
    }),
    ("marker hide", marked, |p| {
        let markers = p.here.markers()?;
        let marker = markers.first().ok_or(NativeClientError::StaleCapture)?;
        p.here.hide_marker(marker.id())
    }),
    ("release create", edits, |p| {
        p.here.create_release("1.0.0", "").map(drop)
    }),
    ("undo", nothing, |p| p.here.undo().map(drop)),
    ("undo of edits", edits, |p| p.here.undo().map(drop)),
    ("redo", undone, |p| p.here.redo(None).map(drop)),
    ("redo, edits", undone_then_edits, |p| {
        p.here.redo(None).map(drop)
    }),
    ("restore", nothing, |p| {
        p.here.restore_step(&p.steps[0], None).map(drop)
    }),
    ("restore, edits", edits, |p| {
        p.here.restore_step(&p.steps[0], None).map(drop)
    }),
    ("restore of a file", edits, |p| {
        p.here.restore_step(&p.steps[0], Some("file")).map(drop)
    }),
    ("restore-view", edits, |p| {
        let first = p.here.operations(100)?.pop().unwrap();
        p.here.restore_operation(first.id()).map(drop)
    }),
    ("revert", edits, |p| {
        p.here
            .rewrite(|| p.here.prepare_revert(&p.steps[1], None))
            .map(drop)
    }),
    ("squash", nothing, |p| {
        p.here
            .rewrite(|| p.here.prepare_squash(&p.steps[0]))
            .map(drop)
    }),
    ("weave", nothing, Project::merge),
    ("weave, edits", edits, Project::merge),
    ("weave, conflicts", conflicting, Project::merge),
    ("weave, fast-forward", undone, Project::merge),
];

const OTHERS: [(&str, Act); 6] = [
    ("marker create", |p| {
        p.here.create_marker("of another", "").map(drop)
    }),
    ("step", |p| {
        write(&p.here, "from another", "step");
        p.here.capture().map(drop)
    }),
    ("layer use", |p| p.here.switch_layer("side").map(drop)),
    ("undo", |p| p.here.undo().map(drop)),
    ("weave", Project::merge),
    ("step in the Room", |p| {
        write(&p.room, "from another", "step");
        p.room.capture().map(drop)
    }),
];

/// What a command answered, and what the project shows at the end.
type End = (bool, Vec<String>);

/// Runs `act` once the project was prepared and `first` ran, then `last`.
fn in_turn(folder: &Folder, prepare: Prepare, first: &[Act], act: Act, last: &[Act]) -> End {
    let project = folder.project();
    prepare(&project);
    first.iter().for_each(|act| drop(act(&project)));
    let done = act(&project).is_ok();
    last.iter().for_each(|act| drop(act(&project)));
    (done, project.shows())
}

/// Runs `act`, and `other` where it writes for the time `place`: none if it does
/// not write that many times.
fn crossed(folder: &Folder, prepare: Prepare, act: Act, other: Act, place: usize) -> Option<End> {
    let (project, writes) = (Rc::new(folder.project()), Rc::new(Cell::new(0)));
    prepare(&project);
    let (there, count) = (project.clone(), writes.clone());
    OTHER.set(Some(Box::new(move || {
        count.set(count.get() + 1);
        if count.get() == place {
            drop(other(&there));
        }
    })));
    let done = act(&project).is_ok();
    OTHER.set(None);
    (writes.get() >= place).then(|| (done, project.shows()))
}

/// All goes as if the two commands ran in turn. The edits of the folder may be
/// captured on their own: after the other one, or before it once the command wrote.
fn meet(folder: &Folder, (name, prepare, act): Command, (other_name, other): (&str, Act)) {
    let capture: Act = |project| project.here.capture().map(drop);
    // What another command recorded after the edits is not undone in their place.
    let once_captured: Act = match name {
        "undo of edits" => |_| Err(NativeClientError::StaleCapture),
        _ => act,
    };
    let orders: [(&[Act], Act, &[Act]); 4] = [
        (&[other], act, &[]),
        (&[other, capture], act, &[]),
        (&[], act, &[other]),
        (&[capture, other], once_captured, &[]),
    ];
    let orders = orders.map(|(first, act, last)| {
        LazyCell::new(move || in_turn(folder, prepare, first, act, last))
    });
    for place in 1.. {
        let Some(end) = crossed(folder, prepare, act, other, place) else {
            break;
        };
        let orders = if place == 1 {
            &orders[..3]
        } else {
            &orders[2..]
        };
        assert!(
            orders.iter().any(|order| **order == end),
            "{name}, crossed by {other_name} at its write {place}: {end:#?}, and in turn {:#?}",
            orders.iter().map(|order| &**order).collect::<Vec<_>>()
        );
    }
}

/// It is recorded on other references than those it was made for.
#[test]
fn a_change_that_was_overtaken_and_asked_for_again_is_recorded_once() {
    let folder = Folder::new();
    let Project { here, room, .. } = folder.project();
    write(&here, "file", "edits");
    let change = here.client().prepare_disk_capture(
        here.worktree_id(),
        MutationStamp::fresh().unwrap(),
        CaptureReason::ManualSnapshot,
    );
    let CapturePlan::Change(change) = change.unwrap() else {
        panic!("the edits are a change");
    };
    step(&room, "more", "work");
    let first = here.client().record(&change).unwrap();
    let again = here.client().record(&change).unwrap();
    assert_eq!([first.was_replay(), again.was_replay()], [false, true]);
}

/// It goes on after another Room, but not once its own folder has moved.
#[test]
fn a_restore_of_what_was_previewed_is_refused_only_if_that_changed() {
    let folder = Folder::new();
    let restore: Act = |p| {
        let expected = p.here.preview_restore_step(&p.steps[0], None)?.expected;
        p.here
            .restore_step_guarded(&p.steps[0], None, &expected)
            .map(drop)
    };
    let [(_, here), .., (_, room)] = OTHERS;
    let after_room = crossed(&folder, edits, restore, room, 1).unwrap();
    assert_eq!(after_room, in_turn(&folder, edits, &[room], restore, &[]));
    // No Operation tells of an edit.
    let edit_and_room: Act = |p| {
        write(&p.here, "file", "later");
        OTHERS[5].1(p)
    };
    let refused: Act = |_| Err(NativeClientError::StaleCapture);
    for other in [here, edit_and_room] {
        let end = crossed(&folder, edits, restore, other, 1).unwrap();
        assert_eq!(end, in_turn(&folder, edits, &[other], refused, &[]));
    }
}

#[test]
fn a_command_that_another_one_overtakes_goes_as_if_it_ran_after_it() {
    std::thread::scope(|scope| {
        for other in OTHERS {
            scope.spawn(move || {
                let folder = Folder::new();
                for command in COMMANDS {
                    // An undo waits for its turn, before it chooses.
                    if !(command.0.starts_with("undo") && other.0 == "undo") {
                        meet(&folder, command, other);
                    }
                }
            });
        }
    });
}
