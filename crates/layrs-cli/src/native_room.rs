//! `layrs room` (ADR 0025): lightweight working folders, physical by default
//! (`--virtual` for a virtual one).
use crate::{
    args::{Cli, RoomCommand, RoomLocationAction},
    error::{CliError, error},
    folders::{Folder, Here, NewFolder, in_room, room_at},
    input::absolute,
    render::Rendered,
};
use layrs_client_core::native_scm::{
    CapturePlan, NativeClientError, NativeWorkspace, RoomKind, RoomRecord, RoomsLocationSource,
    WorkspaceState, room_layer_name, room_on, set_user_rooms_location, user_rooms_location,
    user_rooms_location_file,
};
use layrs_core::scm::{LayerId, StepId, WorktreeId};
#[cfg(unix)]
use layrs_store_local::empty_folder;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// `layrs room location`: applies a change to this project's or the user's
/// choice, then shows where new Rooms go and every level's setting.
fn location(
    project: Option<&NativeWorkspace>,
    action: &RoomLocationAction,
    global: bool,
) -> Result<Rendered, CliError> {
    let chosen = match action {
        RoomLocationAction::Show => None,
        RoomLocationAction::Set(dir) => Some(Some(dir.as_path())),
        RoomLocationAction::Reset => Some(None),
    };
    if let Some(chosen) = chosen {
        if global {
            set_user_rooms_location(chosen).map_err(error)?;
        } else {
            project
                .ok_or_else(|| CliError::usage("run this from a project, or add --global"))?
                .set_project_rooms_location(chosen)
                .map_err(error)?;
        }
    }
    let user = user_rooms_location().map_err(error)?;
    let user_file = user_rooms_location_file().map_err(error)?;
    let text = |path: &Option<std::path::PathBuf>| {
        path.as_ref()
            .map_or_else(|| "not set".to_owned(), |p| p.display().to_string())
    };
    let Some(project) = project else {
        return Ok(Rendered {
            human: format!(
                "Your Rooms location (every project): {}\n  setting: {}",
                text(&user),
                user_file.display()
            ),
            data: json!({ "user": user, "userSetting": user_file }),
        });
    };
    let state = project.state().map_err(error)?;
    let effective = project
        .rooms_location(state.space.name(), state.space.id().as_str())
        .map_err(error)?;
    let own = project.project_rooms_location().map_err(error)?;
    let why = match effective.source {
        RoomsLocationSource::Project => "this project's choice",
        RoomsLocationSource::User => "your choice for every project",
        RoomsLocationSource::Default => "default",
    };
    Ok(Rendered {
        human: format!(
            "New Rooms go to: {} ({why})\n  this project: {}\n  every project: {} ({})",
            effective.parent.display(),
            text(&own),
            text(&user),
            user_file.display()
        ),
        data: json!({
            "location": effective,
            "project": own,
            "user": user,
            "userSetting": user_file,
        }),
    })
}

fn found(name: &str, room: Result<RoomRecord, NativeClientError>) -> Result<RoomRecord, CliError> {
    room.map_err(|e| match e {
        NativeClientError::Missing(_) => CliError::usage(format!(
            "no Room is named {name}: `layrs room list` shows them"
        )),
        e => error(e),
    })
}

/// The Room named, or the one the command runs in.
fn selected(here: &Here, name: Option<&String>) -> Result<RoomRecord, CliError> {
    match (name, &here.room) {
        (Some(name), _) => found(name, here.folder.workspace.room(name)),
        (None, Some(room)) => Ok(room.clone()),
        (None, None) => Err(CliError::usage(
            "name the Room, or run this command from inside it",
        )),
    }
}

pub fn run(cli: &Cli, command: &RoomCommand) -> Result<Rendered, CliError> {
    // The user's choice applies to every project: no project is needed.
    if let RoomCommand::Location {
        action,
        global: true,
    } = command
    {
        if !matches!(action, RoomLocationAction::Show) {
            return location(None, action, true);
        }
    }
    // A step reads projections: the Store's catalog loads while the Room is
    // discovered.
    if matches!(command, RoomCommand::Step { .. }) {
        layrs_store_local::scm_v1::request_catalog_warmup();
    }
    let span = layrs_store_local::perf::span("room.here");
    let here = Here::find(&cli.root()?)?;
    drop(span);
    let workspace = &here.folder.workspace;
    workspace.release_session();
    match command {
        RoomCommand::Location { action, global } => location(Some(workspace), action, *global),
        RoomCommand::List => Ok(list(&here.rooms)),
        RoomCommand::Path { name } => {
            let room = found(name, workspace.room(name))?;
            Ok(Rendered {
                human: room.path.clone(),
                data: json!({ "room": room }),
            })
        }
        RoomCommand::New {
            name,
            physical,
            dir,
        } => new(cli, &here, name, *physical, dir.as_deref()),
        RoomCommand::Status { name } => {
            let mut room = selected(&here, name.as_ref())?;
            let status = status(cli, workspace, &mut room)?;
            Ok(Rendered {
                human: format!(
                    "Room {} ({}) on Layer {}\n{}\nStep {}{}",
                    room.name,
                    kind_text(room.kind),
                    room.layer_name,
                    room.path,
                    status["stepId"].as_str().unwrap_or("?"),
                    if status["conflicted"] == true {
                        "\nUnresolved conflict: see `layrs weave conflicts` in the Room"
                    } else {
                        ""
                    }
                ),
                data: json!({ "room": room, "status": status }),
            })
        }
        RoomCommand::Step { name } => {
            let mut room = selected(&here, name.as_ref())?;
            let step = step(cli, workspace, &mut room)?;
            Ok(Rendered {
                human: if step["changed"] == true {
                    format!(
                        "Room {}: new Step {}",
                        room.name,
                        step["stepId"].as_str().unwrap_or("?")
                    )
                } else {
                    format!("Room {}: no change", room.name)
                },
                data: json!({ "room": room, "step": step }),
            })
        }
        RoomCommand::Drop {
            name,
            force,
            full,
            discard_ignored,
        } => {
            // One drop of a Room at a time, on its record as read under the
            // lock: a concurrent drop has finished or not started.
            let room = selected(&here, name.as_ref())?;
            let project = here.project()?;
            let project = &project.as_ref().unwrap_or(&here.folder).workspace;
            project.release_session();
            let _lock = project.lock_room(&room.name).map_err(error)?;
            // No Room is made from it meanwhile either, and none merges into it.
            let is_met = here.rooms.iter().any(|other| other.goes_to(&room));
            let turn = is_met.then(|| project.lock_merges());
            let _turn = turn.transpose().map_err(error)?;
            let room = found(&room.name, project.room_again(&room))?;
            let rooms = project.rooms().map_err(error)?;
            let above = room.source_layer_id.clone();
            let above = above.map(|layer| (here.layer_label(&layer), layer));
            let family = Family { rooms, above };
            drop_room(cli, project, &family, room, *force, *full, *discard_ignored)
        }
    }
}

fn list(rooms: &[RoomRecord]) -> Rendered {
    let listed = rooms.iter().map(|room| {
        let (gone, parent) = (room.is_gone(), room.source_layer_id.as_ref());
        let parent = parent.and_then(|parent| room_on(rooms, parent));
        let parent = parent.map(|parent| parent.name.as_str());
        let of = parent.map_or_else(String::new, |parent| format!("  (from {parent})"));
        let line = format!(
            "{:<24} {:<8} {:<28} {}{of}{}",
            room.name,
            kind_text(room.kind),
            room.layer_name,
            room.path,
            if gone { "  (gone)" } else { "" }
        );
        let mut data = json!(room);
        data["gone"] = json!(gone);
        data["parent"] = json!(parent);
        (line, data)
    });
    let (lines, data): (Vec<_>, Vec<_>) = listed.unzip();
    Rendered {
        human: if lines.is_empty() {
            "No Room yet. Start one with `layrs room new NAME`.".into()
        } else {
            lines.join("\n")
        },
        data: json!({ "rooms": data }),
    }
}

/// Makes a Room from the folder the command runs in, the one of another Room
/// included.
fn new(
    cli: &Cli,
    here: &Here,
    name: &str,
    physical: bool,
    dir: Option<&Path>,
) -> Result<Rendered, CliError> {
    let Folder {
        workspace, state, ..
    } = here.writable()?;
    // Before anything is created: a second `room new` of this name waits here,
    // then finds the Room.
    let _lock = workspace.lock_room(name).map_err(error)?;
    match workspace.room(name) {
        Err(NativeClientError::Missing(_)) => {}
        Ok(_) => return Err(CliError::usage(format!("Room {name} already exists"))),
        Err(unreadable) => return Err(error(unreadable)),
    }
    let parent = here.room.as_ref().map(|parent| parent.name.as_str());
    let _parent = parent
        .map(|parent| match workspace.lock_parent_room(parent) {
            Err(NativeClientError::Missing(_)) => Err(CliError::runtime(format!(
                "Room {parent} was just dropped: make this one from another folder"
            ))),
            locked => locked.map_err(error),
        })
        .transpose()?;
    let path = match dir {
        Some(dir) => absolute(dir)?,
        None => free_room_folder(
            &workspace
                .rooms_location(state.space.name(), state.space.id().as_str())
                .map_err(error)?
                .parent,
            name,
        ),
    };
    if let Some(holder) = room_at(&here.rooms, &path) {
        let holder = &holder.name;
        return Err(CliError::usage(format!(
            "Room {holder} has that folder, {}: `layrs room drop {holder}` first, or name another folder",
            path.display()
        )));
    }
    let _new_folder = prepare_empty_folder(&path)?;
    workspace.check_worktree_root(&path).map_err(error)?;
    let path_text = path
        .to_str()
        .ok_or_else(|| CliError::usage("Room path must be UTF-8"))?
        .to_owned();
    let layer_name = free_layer_name(here, name)?;
    // The Room's Layer starts at this folder's current Step (unsaved work is
    // captured first, as for any Layer creation).
    let layer = workspace.create_layer(&layer_name).map_err(error)?;
    let base_step_id = own_base_step(&workspace.state().map_err(error)?)?;
    let virtual_room = !physical && cfg!(windows);
    let (kind, worktree_id, ticket) = if virtual_room {
        let data = crate::native_vfs::create_room_host(
            cli,
            &path,
            layer.id().as_str(),
            base_step_id.as_str(),
        )?;
        (
            RoomKind::Virtual,
            data["ticket"]["worktreeId"].as_str().map(str::to_owned),
            Some(data["ticket"].clone()),
        )
    } else {
        // Physical Rooms keep a change index (ADR 0025): the files written
        // here are recognised by later captures without being reopened.
        let created = workspace
            .create_room_worktree(&path, layer.id(), &base_step_id)
            .map_err(error)?;
        (
            RoomKind::Physical,
            Some(created.worktree_id().as_str().to_owned()),
            None,
        )
    };
    let record = RoomRecord {
        name: name.to_owned(),
        kind,
        path: path_text.clone(),
        layer_id: layer.id().clone(),
        layer_name: layer_name.clone(),
        source_layer_id: here.layer(),
        base_step_id,
        worktree_id,
        ticket,
        created_at: unix_millis(),
        merged_step_id: None,
        merged_layer_id: None,
    };
    workspace.record_room(&record).map_err(error)?;
    let from = parent.map_or_else(String::new, |parent| format!(", from Room {parent}"));
    let note = if !physical && !virtual_room {
        "\n(virtual Rooms need Windows today: this one is a physical folder)"
    } else {
        ""
    };
    Ok(Rendered {
        human: format!(
            "Room {name} ready ({}) on Layer {layer_name}{from}\n{path_text}{note}",
            kind_text(kind)
        ),
        data: json!({ "room": record }),
    })
}

/// The name of the Layer of a new Room. A dropped Room keeps its Layer (and
/// history): a new Room of the same name gets the next free one.
fn free_layer_name(here: &Here, name: &str) -> Result<String, CliError> {
    let project = here.project()?;
    let states = [Some(&here.folder), project.as_ref()];
    let layers = states
        .iter()
        .flatten()
        .flat_map(|folder| &folder.state.layers);
    let taken: std::collections::BTreeSet<_> = layers.map(|layer| layer.name()).collect();
    let numbered = (2..1000).map(|n| format!("{}-{n}", room_layer_name(name)));
    std::iter::once(room_layer_name(name))
        .chain(numbered)
        .find(|candidate| !taken.contains(candidate.as_str()))
        .ok_or_else(|| CliError::usage("no free Layer name for this Room"))
}

fn own_base_step(state: &WorkspaceState) -> Result<StepId, CliError> {
    let own = state.own_worktree();
    own.and_then(|own| own.base_step_id())
        .cloned()
        .ok_or_else(|| CliError::runtime("folder has no base Step"))
}

fn worktree_of(room: &RoomRecord) -> Result<WorktreeId, CliError> {
    let id = room.worktree_id.clone();
    let id = id.ok_or_else(|| CliError::runtime("the Room has no Worktree yet"))?;
    WorktreeId::parse(id).map_err(error)
}

/// The Room's last Step, as the Store recorded it.
fn last_step(project: &NativeWorkspace, room: &RoomRecord) -> Result<StepId, CliError> {
    project.last_step(&worktree_of(room)?).map_err(error)
}

/// The same, only if it stands for all of the Room's captured work.
pub(crate) fn step_to_merge(
    project: &NativeWorkspace,
    room: &RoomRecord,
) -> Result<StepId, CliError> {
    let step = project.room_step(room, &worktree_of(room)?);
    step.map_err(in_room(room))
}

/// Sends a command to a virtual Room's VFS host, starting the host first
/// (and recording its new ticket) if it is not running.
#[cfg(windows)]
fn host_request(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
    command: layrs_client_core::native_scm::VfsHostCommand,
) -> Result<Value, CliError> {
    use layrs_client_core::native_scm::{
        VfsControlRequest, VfsHostClient, VfsHostCommand, VfsHostResponse, VfsHostTicket,
        execute_vfs_control,
    };
    let connected = |ticket: &VfsHostTicket| {
        VfsHostClient::open(ticket)
            .and_then(|client| {
                client.request_with_timeout(
                    VfsHostCommand::Status {},
                    Duration::from_secs(3),
                )
            })
            .is_ok_and(|response| {
                matches!(response, VfsHostResponse::Ok { ref value } if value["connected"] == true)
            })
    };
    let mut ticket: Option<VfsHostTicket> = room
        .ticket
        .clone()
        .and_then(|ticket| serde_json::from_value(ticket).ok());
    // The recorded host answers an idempotent request directly. Only when
    // that fails is it probed: a live, connected host's error is the answer;
    // otherwise it is replaced below (a request it may have executed is safe
    // to repeat: a status or capture of the same folder, a stop of a gone
    // host). Any other request is sent only after the probe.
    let idempotent = matches!(
        command,
        VfsHostCommand::Status {}
            | VfsHostCommand::Capture { .. }
            | VfsHostCommand::CaptureVerifying {}
            | VfsHostCommand::Stop {}
    );
    if let Some(recorded) = ticket.as_ref().filter(|_| idempotent) {
        match execute_vfs_control(VfsControlRequest {
            ticket: recorded.clone(),
            command: command.clone(),
        }) {
            Ok(value) => return Ok(value),
            Err(message) if connected(recorded) => return Err(error(message)),
            Err(_) => {}
        }
    }
    if !ticket.as_ref().is_some_and(connected) {
        // A host started by hand (`layrs vfs start`) holds the Room's lease
        // under a ticket never recorded here: adopt it once it proves to
        // serve this Room's Worktree and folder in this project's Store,
        // rather than start a second host that cannot take the lease.
        let live = ticket
            .as_ref()
            .filter(|recorded| {
                recorded.store_identity == project.store_identity()
                    && recorded.store_metadata_identity == project.metadata_identity()
                    && room.worktree_id.as_deref() == Some(recorded.worktree_id.as_str())
            })
            .and_then(|recorded| {
                VfsHostClient::find_live(recorded, Path::new(&room.path))
                    .ok()
                    .flatten()
            });
        let data = match live {
            Some(live) => json!({ "ticket": live }),
            None => crate::native_vfs::start_room_host(cli, Path::new(&room.path))?,
        };
        project
            .record_room_ticket(room, data["ticket"].clone())
            .map_err(error)?;
        ticket = Some(
            serde_json::from_value(data["ticket"].clone())
                .map_err(|_| CliError::runtime("VFS host returned an invalid ticket"))?,
        );
    }
    let ticket = ticket.expect("ticket set above");
    execute_vfs_control(VfsControlRequest { ticket, command }).map_err(error)
}

fn status(cli: &Cli, project: &NativeWorkspace, room: &mut RoomRecord) -> Result<Value, CliError> {
    match room.kind {
        #[cfg(windows)]
        RoomKind::Virtual => {
            let value = host_request(
                cli,
                project,
                room,
                layrs_client_core::native_scm::VfsHostCommand::Status {},
            )?;
            Ok(json!({ "stepId": value["acceptedStepId"], "host": value }))
        }
        #[cfg(not(windows))]
        RoomKind::Virtual => {
            let _ = (cli, project);
            Err(CliError::runtime("virtual Rooms need Windows today"))
        }
        RoomKind::Physical => {
            let _ = cli;
            let (room_workspace, session, _) = project.open_room(room).map_err(error)?;
            drop(session);
            let dirty = room_workspace.is_dirty().map_err(error)?;
            let state = room_workspace.state().map_err(error)?;
            let step = own_base_step(&state)?;
            Ok(json!({ "stepId": step, "dirty": dirty, "conflicted": state.conflicted() }))
        }
    }
}

/// Captures the Room's current files as a Step of its Layer.
pub(crate) fn step(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
) -> Result<Value, CliError> {
    match room.kind {
        #[cfg(windows)]
        RoomKind::Virtual => {
            // A Room command is issued by its user/agent between edits: the
            // writers are its own and are quiescent while it runs.
            let value = host_request(
                cli,
                project,
                room,
                layrs_client_core::native_scm::VfsHostCommand::Capture {
                    writers_quiesced: true,
                },
            )?;
            let step_id = match value["stepId"].as_str() {
                Some(step) => Value::String(step.to_owned()),
                None => status(cli, project, room)?["stepId"].clone(),
            };
            Ok(
                json!({ "changed": value["changed"] == true, "stepId": step_id, "counts": value["counts"] }),
            )
        }
        #[cfg(not(windows))]
        RoomKind::Virtual => {
            let _ = (cli, project);
            Err(CliError::runtime("virtual Rooms need Windows today"))
        }
        RoomKind::Physical => {
            let _ = cli;
            let (room_workspace, session, state) =
                project.open_room(room).map_err(in_room(room))?;
            let plan = room_workspace.capture_in(session, state);
            let plan = plan.map_err(in_room(room))?;
            let (changed, step) = match &plan {
                CapturePlan::Unchanged { step_id } => (false, step_id),
                CapturePlan::Change(change) => (true, change.step_id()),
            };
            Ok(json!({ "changed": changed, "stepId": step }))
        }
    }
}

fn drop_room(
    cli: &Cli,
    project: &NativeWorkspace,
    family: &Family,
    mut room: RoomRecord,
    force: bool,
    full: bool,
    discard_ignored: bool,
) -> Result<Rendered, CliError> {
    if let Some(finished) = finish_interrupted_drop(project, family, &room, discard_ignored)? {
        return Ok(finished);
    }
    // Whatever the folder holds is captured first: dropping never loses work
    // that the capture sees, it stays on the Room's Layer. Two equal passes; a
    // physical Room trusts its change index as git trusts its index, unless
    // `--full` rereads every local byte. A virtual Room rechecks its
    // placeholders live.
    let span = layrs_store_local::perf::span("room.drop.capture");
    let gone = room.is_gone();
    let (head, identity, outside) = if gone {
        (step_without_folder(project, &room, force)?, None, vec![])
    } else {
        capture_before_drop(cli, project, &mut room, full)?
    };
    drop(span);
    let above_keeps_it = family.above_keeps(project, &head).map_err(error)?;
    // So does the Layer it was last merged into, whichever that is.
    let settled = match &room.merged_layer_id {
        Some(layer) if !above_keeps_it => project.keeps(layer, &head).map_err(error)?,
        _ => above_keeps_it,
    };
    if !force {
        refuse_to_leave(project, family, &room, &head, settled)?;
    }
    // The whole folder goes, but its capture skips what `.layrsignore` (or
    // `.git`) keeps out: such files would be lost, `--force` included,
    // unless the drop is told to delete them. A virtual Room's host listed
    // them; a physical Room's folder is listed once set aside.
    if !discard_ignored {
        refuse_ignored(&room, &outside, &room.path)?;
    }
    let kept = if above_keeps_it {
        "nothing was left to merge".into()
    } else {
        keep_on_layer(project, &room, &head)?
    };
    let purging = match identity {
        Some(identity) => drop_physical_folder(project, &room, &identity, &head, discard_ignored)?,
        // A virtual Room, whose folder its host answers for.
        #[cfg(windows)]
        None if !gone => drop_virtual_folder(cli, project, &mut room)?,
        None => {
            retire(project, &room)?;
            None
        }
    };
    let _span = layrs_store_local::perf::span("room.drop.retire");
    let children = let_go(project, family, &room, &head).map_err(|e| {
        error(format!(
            "Room {} was dropped but its record stays ({e}): run `layrs room drop {}` again to finish",
            room.name, room.name
        ))
    })?;
    Ok(Rendered {
        human: format!(
            "Room {} dropped; its last Step is {head}, {kept}{}",
            room.name, children.human
        ),
        data: json!({ "room": room, "dropped": true, "stepId": head, "unmergedKept": !settled, "purging": purging, "children": children.data }),
    })
}

/// The Rooms around one to drop.
struct Family {
    rooms: Vec<RoomRecord>,
    /// The name and the Layer of its parent, where its work goes, and that of the
    /// Rooms made from it once it is dropped.
    above: Option<(String, LayerId)>,
}

impl Family {
    /// The Rooms made from `room`.
    fn children<'r>(&'r self, room: &'r RoomRecord) -> impl Iterator<Item = &'r RoomRecord> {
        self.rooms.iter().filter(|child| child.is_from(room))
    }

    fn above_keeps(
        &self,
        project: &NativeWorkspace,
        step: &StepId,
    ) -> Result<bool, NativeClientError> {
        let keeps = |(_, layer): &(_, LayerId)| project.keeps(layer, step);
        self.above.as_ref().map_or(Ok(false), keeps)
    }
}

/// Refuses to drop a Room with work to merge, or with Rooms made from it.
fn refuse_to_leave(
    project: &NativeWorkspace,
    family: &Family,
    room: &RoomRecord,
    head: &StepId,
    settled: bool,
) -> Result<(), CliError> {
    let children = family.children(room);
    let names: Vec<_> = children.map(|child| &*child.name).collect();
    if settled && names.is_empty() {
        return Ok(());
    }
    let (name, names) = (&room.name, names.join(", "));
    let children = match (names.is_empty(), &family.above) {
        (true, _) => String::new(),
        (false, None) => format!(" The Rooms made from it ({names}) then have no parent."),
        (false, Some((name, _))) => {
            format!(" The Rooms made from it ({names}) then go to {name}.")
        }
    };
    if settled {
        return Err(CliError::usage(format!(
            "Room {name} has Rooms made from it. Merge and drop them first, or drop it anyway with --force.{children}"
        )));
    }
    let into = family.above.as_ref().map_or("LAYER", |(above, _)| above);
    let merge = format!("`layrs weave {} --into {into}`", room.layer_name);
    let merged = room.merged_step_id.as_ref() == Some(head);
    let why = match &room.merged_layer_id {
        Some(layer) if merged => {
            let state = project.state().map_err(error)?;
            let into = room_on(&family.rooms, layer);
            let into = into.map_or(state.layer_name(layer), |room| &room.layer_name);
            format!(
                "was merged into {into}, which does not hold its work now (undone or squashed since). To merge it again, {merge}; else"
            )
        }
        _ => format!("has work not merged yet. Merge it with {merge}, or"),
    };
    Err(CliError::usage(format!(
        "Room {name} {why} drop it anyway with --force: its last Step, {head}, stays in the history.{children}"
    )))
}

/// Forgets a Room, dropped at `head` and out of its folder. The Rooms made from it
/// go to the parent above; the answer names each, and the last Step that it shares
/// with the dropped one if that parent does not have it. A merge into the dropped
/// Room counts for that parent if it has the work, and else is to be made again.
fn let_go(
    project: &NativeWorkspace,
    family: &Family,
    room: &RoomRecord,
    head: &StepId,
) -> Result<Rendered, CliError> {
    forget_worktree_caches(project, room);
    let (mut human, mut moved) = (String::new(), Vec::new());
    let is_dropped = |layer: &Option<LayerId>| layer.as_ref() == Some(&room.layer_id);
    let above_layer = family.above.as_ref().map(|(_, layer)| layer.clone());
    for other in family.rooms.iter().filter(|other| other.goes_to(room)) {
        let mut other = match project.room(&other.name) {
            Ok(other) => other,
            // Dropped meanwhile.
            Err(NativeClientError::Missing(_)) => continue,
            Err(e) => return Err(error(e)),
        };
        if is_dropped(&other.source_layer_id) {
            let unmerged = move_up(project, family, &mut other, head)?;
            let name = &other.name;
            human += &match (&family.above, &unmerged) {
                (None, _) => format!("\nRoom {name} has no parent now"),
                (Some((above, _)), None) => format!("\nRoom {name} now goes to {above}"),
                (Some((above, _)), Some(step)) => format!(
                    "\nRoom {name} now goes to {above}, which does not have the work it shares with Room {} (up to Step {step}): merging it brings that work too",
                    room.name
                ),
            };
            moved.push(json!({ "name": name, "unmergedStepId": unmerged }));
            other.source_layer_id.clone_from(&above_layer);
        }
        if is_dropped(&other.merged_layer_id) {
            let kept = match &other.merged_step_id {
                Some(step) => family.above_keeps(project, step).map_err(error)?,
                None => false,
            };
            other.merged_layer_id = above_layer.clone().filter(|_| kept);
            other.merged_step_id = other.merged_step_id.filter(|_| kept);
        }
        project.update_room(&other).map_err(error)?;
    }
    project.forget_room(room).map_err(error)?;
    Ok(Rendered {
        human,
        data: json!(moved),
    })
}

/// Readies `child` for the parent above the Room dropped at `head`. Answers the
/// last Step that it shares with that Room, if the parent does not have it.
fn move_up(
    project: &NativeWorkspace,
    family: &Family,
    child: &mut RoomRecord,
    head: &StepId,
) -> Result<Option<StepId>, CliError> {
    let (base, last) = (child.base_step_id.clone(), last_step(project, child)?);
    let mut unmerged = None;
    for step in project.shared_steps(&last, head).map_err(error)? {
        if family.above_keeps(project, &step).map_err(error)? {
            continue;
        }
        // The next merge says what the Room began on, that work included. Not
        // the work that the Room itself brought there.
        let began_before = project.is_held(&base, std::slice::from_ref(&step));
        if child.merged_step_id.as_ref() != Some(&step) && began_before.map_err(error)? {
            child.base_step_id = step.clone();
        }
        unmerged = Some(step);
    }
    Ok(unmerged)
}

/// What is left of a Room without its folder.
fn step_without_folder(
    project: &NativeWorkspace,
    room: &RoomRecord,
    force: bool,
) -> Result<StepId, CliError> {
    let step = last_step(project, room)?;
    if force {
        return Ok(step);
    }
    let (name, path) = (&room.name, &room.path);
    Err(CliError::usage(format!(
        "Room {name} is no longer in its folder, {path}, which was moved, deleted, or replaced (by a copy too). Put that very folder back, or drop the Room with --force: nothing at that path is touched, and its last Step, {step}, stays in the history."
    )))
}

/// Moves the Room's Layer in the project, which saw it only as the Room began, to
/// the Room's last Step, `head`: with the folder gone, nothing else leads there.
/// Answers where that Step is.
fn keep_on_layer(
    project: &NativeWorkspace,
    room: &RoomRecord,
    head: &StepId,
) -> Result<String, CliError> {
    let layer = &room.layer_id;
    // Without its folder, a Room may have ended on another Layer, with an older
    // version: its own then keeps the work done there.
    let mut own = vec![];
    if room.is_gone() {
        own = (project.heads_seen_by(&worktree_of(room)?, layer)).map_err(error)?;
    }
    let last = match &own[..] {
        [own] => own,
        _ => head,
    };
    let view = project.state().map_err(error)?.view;
    let moved = match view.heads_of(layer) {
        // The project went back to before it made the Room.
        [] => project.show_layer(layer, last).map(|()| false),
        seen if project.is_held(last, seen).map_err(error)? => Ok(false),
        [seen] => project.fast_forward_layer(layer, seen, last),
        _ => Err(NativeClientError::NeedsIntegration),
    };
    let updated = match moved {
        // The project took that Layer along another line.
        Err(NativeClientError::NeedsIntegration) => false,
        moved => moved.map_err(error)?,
    };
    let state = project.state().map_err(error)?;
    let held = project.is_held(head, state.view.heads_of(layer));
    let on = if held.map_err(error)? { "on" } else { "not on" };
    let files = if updated {
        "; project files updated"
    } else {
        ""
    };
    Ok(format!("{on} Layer {}{files}", state.layer_name(layer)))
}

/// A drop that stopped part way left the folder gone from its path. Finishes it
/// if it had retired the Worktree; else puts a folder set aside back, to be
/// dropped as usual.
fn finish_interrupted_drop(
    project: &NativeWorkspace,
    family: &Family,
    room: &RoomRecord,
    discard_ignored: bool,
) -> Result<Option<Rendered>, CliError> {
    let Some(worktree) = room.worktree_id.as_deref().filter(|_| room.is_gone()) else {
        return Ok(None);
    };
    let aside = set_aside_folder(project, room)?;
    if !project.worktree_retired(worktree).map_err(error)? {
        if let Some((aside, _)) = aside {
            layrs_store_local::rename(&aside, Path::new(&room.path)).map_err(|e| {
                error(format!(
                    "putting the folder of Room {} back from {} to {}: {e}",
                    room.name,
                    aside.display(),
                    room.path
                ))
            })?;
        }
        return Ok(None);
    }
    // The folder's work was verified and kept before the retirement. A physical
    // Room's folder still set aside (that very folder, by its identity) is read
    // again, as a program at work in it goes on there, then deleted, then the
    // record, once the retirement is durable (its first sync may have failed).
    let head = last_step(project, room)?;
    if let Some((aside, identity)) = &aside {
        refuse_to_lose(project, room, aside, identity, &head, discard_ignored, true)?;
    }
    project.retire_worktree(worktree).map_err(error)?;
    let purging = match &aside {
        Some((aside, identity)) => purge_aside(aside, identity)?,
        None => None,
    };
    let children = let_go(project, family, room, &head)?;
    Ok(Some(Rendered {
        human: format!(
            "Room {} dropped (an interrupted drop finished); its last Step is {head}{}",
            room.name, children.human
        ),
        data: json!({ "room": room, "dropped": true, "resumed": true, "stepId": head, "purging": purging, "children": children.data }),
    }))
}

fn retire(project: &NativeWorkspace, room: &RoomRecord) -> Result<(), CliError> {
    match &room.worktree_id {
        Some(worktree) => project.retire_worktree(worktree).map_err(error),
        None => Ok(()),
    }
}

/// Unregistering a sync root walks its every placeholder (seconds at 10k
/// files): a detached process unregisters, then deletes it.
#[cfg(windows)]
fn drop_virtual_folder(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
) -> Result<Option<String>, CliError> {
    let span = layrs_store_local::perf::span("room.drop.host_stop");
    let stop = layrs_client_core::native_scm::VfsHostCommand::Stop {};
    host_request(cli, project, room, stop)?;
    drop(span);
    let _span = layrs_store_local::perf::span("room.drop.discard_folder");
    let purging = discard_virtual_folder(Path::new(&room.path))?;
    retire(project, room)?;
    Ok(purging)
}

/// Undone until the Worktree is retired: the folder is set aside, read again
/// there (it may have changed since the capture), the Worktree retired, and
/// only then is the folder deleted. A refusal before the retirement puts the
/// folder back.
fn drop_physical_folder(
    project: &NativeWorkspace,
    room: &RoomRecord,
    identity: &str,
    head: &StepId,
    discard_ignored: bool,
) -> Result<Option<String>, CliError> {
    let _span = layrs_store_local::perf::span("room.drop.discard_folder");
    let path = Path::new(&room.path);
    let Some(aside) = set_aside(path, identity)? else {
        retire(project, room)?;
        return Ok(None);
    };
    let put_back = |e: CliError| match layrs_store_local::rename(&aside, path) {
        Ok(()) => e,
        Err(_) => CliError::runtime(format!(
            "{}; the Room's folder was left at {} (rename it back to {})",
            e.message,
            aside.display(),
            path.display()
        )),
    };
    refuse_to_lose(
        project,
        room,
        &aside,
        identity,
        head,
        discard_ignored,
        false,
    )
    .map_err(put_back)?;
    if let Err(e) = retire(project, room) {
        // Once published, the retirement stands even if it failed after: the
        // folder stays set aside for a new drop to finish.
        let retired = room
            .worktree_id
            .as_deref()
            .map(|worktree| project.worktree_retired(worktree));
        return Err(match retired {
            Some(Ok(false)) | None => put_back(e),
            Some(_) => CliError::runtime(format!(
                "{}; the Room's folder is kept at {}: run `layrs room drop {}` again to finish",
                e.message,
                aside.display(),
                room.name
            )),
        });
    }
    purge_aside(&aside, identity)
}

/// Refuses to delete a Room's folder, set aside at `aside`, that holds more
/// than its capture as `head` keeps. Of a drop `resumed`, the folder stays
/// there; else its caller puts it back.
fn refuse_to_lose(
    project: &NativeWorkspace,
    room: &RoomRecord,
    aside: &Path,
    identity: &str,
    head: &StepId,
    discard_ignored: bool,
    resumed: bool,
) -> Result<(), CliError> {
    let lost = project
        .lost_with_folder(room, aside, identity, head)
        .map_err(error)?;
    let folder = if resumed {
        aside
    } else {
        Path::new(&room.path)
    }
    .display();
    if !lost.changed.is_empty() {
        let (name, changed) = (&room.name, first_paths(&lost.changed));
        return Err(CliError::runtime(if resumed {
            format!(
                "The folder of the dropped Room {name} changed since: {changed}. Move them out of {folder}, then drop the Room again."
            )
        } else {
            format!(
                "Room {name} changed while it was being dropped: {changed}. Nothing was deleted; stop what writes there, then drop it again."
            )
        }));
    }
    if discard_ignored {
        return Ok(());
    }
    refuse_ignored(room, &lost.left_out, &folder)
}

/// Paths a refusal names.
const SHOWN_PATHS: usize = 5;

pub(crate) fn first_paths(paths: &[String]) -> String {
    let more = if paths.len() > SHOWN_PATHS {
        ", ..."
    } else {
        ""
    };
    let shown = paths.len().min(SHOWN_PATHS);
    format!("{}{more}", paths[..shown].join(", "))
}

/// Refuses to delete a Room's `folder` holding the files `outside` no Step
/// keeps.
fn refuse_ignored(
    room: &RoomRecord,
    outside: &[String],
    folder: &dyn std::fmt::Display,
) -> Result<(), CliError> {
    if outside.is_empty() {
        return Ok(());
    }
    Err(CliError::usage(format!(
        "Room {} holds files no Step keeps (ignored): {}. Move them out of {}, or drop it with --discard-ignored to delete them with the folder.",
        room.name,
        first_paths(outside),
        folder
    )))
}

/// Hidden first argument of the detached folder deletion.
pub const PURGE_COMMAND: &str = "__layrs-purge-dropped-room";
/// Hidden first argument of the detached unregistration and deletion of a
/// dropped virtual Room's folder.
pub const PURGE_VIRTUAL_COMMAND: &str = "__layrs-purge-dropped-virtual-room";

/// Hands a stopped virtual Room's folder to a detached process that
/// unregisters it, renames it aside and deletes it. Without that process,
/// does both here.
#[cfg(windows)]
fn discard_virtual_folder(path: &Path) -> Result<Option<String>, CliError> {
    // The worker acts only on this very folder (its native identity), never
    // on whatever may occupy a path later.
    let identity = layrs_store_local::scm_v1::checkout::CheckoutReader::open(path, None)
        .map_err(error)?
        .identity();
    // Out of the way at once when the platform allows renaming the stopped
    // sync root; the worker then unregisters it under either name.
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CliError::runtime("Room folder has no UTF-8 name"))?;
    let aside = path.with_file_name(format!(".{name}{DROPPED_MARK}{}", unix_millis()));
    let renamed = std::fs::rename(path, &aside).is_ok();
    let target = if renamed {
        aside.clone()
    } else {
        path.to_path_buf()
    };
    let arguments = [
        PURGE_VIRTUAL_COMMAND.as_ref(),
        target.as_os_str(),
        identity.as_ref(),
        path.as_os_str(),
    ];
    if spawn_detached(&arguments).is_err() {
        if layrs_client_core::native_scm::unregister_virtual_room(path).is_err() {
            layrs_client_core::native_scm::unregister_virtual_room(&target).map_err(error)?;
        }
        return if renamed {
            Ok(
                (purge_dropped(&[target.to_string_lossy().into_owned(), identity.clone()]) != 0)
                    .then(|| target.to_string_lossy().into_owned()),
            )
        } else {
            discard_folder(path, &identity)
        };
    }
    Ok(Some(target.to_string_lossy().into_owned()))
}

/// The detached half of `discard_virtual_folder`: `target` is the stopped
/// Room folder (renamed aside, or still at its `original` path). It acts
/// only on that very folder (same native identity, checked before each
/// step) still holding a virtual Room's control file: unregisters its sync
/// root, under either name, then deletes it like `purge_dropped`.
#[cfg(windows)]
pub fn purge_dropped_virtual(args: &[String]) -> i32 {
    let [target, identity, original] = args else {
        return 2;
    };
    let target = PathBuf::from(target);
    let original = PathBuf::from(original);
    let same_folder = || {
        layrs_store_local::scm_v1::checkout::CheckoutReader::open(&target, Some(identity)).is_ok()
    };
    if !target.is_absolute()
        || !same_folder()
        || !layrs_client_core::native_scm::is_virtual_room_root(&target)
    {
        return 2;
    }
    if layrs_client_core::native_scm::unregister_virtual_room(&original).is_err()
        && layrs_client_core::native_scm::unregister_virtual_room(&target).is_err()
    {
        return 1;
    }
    if !same_folder() {
        return 2;
    }
    if target != original {
        return purge_dropped(&[target.to_string_lossy().into_owned(), identity.clone()]);
    }
    match discard_folder(&target, identity) {
        Ok(Some(aside)) => purge_dropped(&[aside, identity.clone()]),
        Ok(None) => 0,
        Err(_) => 1,
    }
}
const DROPPED_MARK: &str = ".dropped-";

/// Takes a dropped Room's folder out of the way at once: `set_aside`, then
/// `purge_aside`. Returns the folder being deleted, if any.
#[cfg(windows)]
fn discard_folder(path: &Path, identity: &str) -> Result<Option<String>, CliError> {
    match set_aside(path, identity)? {
        // A virtual Room's folder left here is retried by its caller.
        Some(aside) => purge_aside(&aside, identity)
            .or_else(|_| Ok(Some(aside.to_string_lossy().into_owned()))),
        None => Ok(None),
    }
}

/// Renames a dropped Room's folder aside on its volume (at once, and undone by
/// renaming it back), so dropping never waits for every file. A refused rename
/// means a handle is still open inside: the folder is never deleted in place,
/// the drop fails and the Room is kept. Only the folder of `identity` is taken:
/// one found renamed under another identity is put back. `None` when the folder
/// is already gone.
fn set_aside(path: &Path, identity: &str) -> Result<Option<PathBuf>, CliError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CliError::runtime("Room folder has no UTF-8 name"))?;
    let aside = path.with_file_name(format!(".{name}{DROPPED_MARK}{}", unix_millis()));
    match layrs_store_local::rename(path, &aside) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(CliError::runtime(format!(
                "Room folder {} is still in use (a program holds a file or folder open in it): {error}. Close it and drop again. Nothing was deleted.",
                path.display()
            )));
        }
    }
    if !same_folder(&aside, identity) {
        let _ = layrs_store_local::rename(&aside, path);
        return Err(CliError::runtime(format!(
            "Room folder {} changed before it was deleted (another folder took its place). Nothing was deleted.",
            path.display()
        )));
    }
    Ok(Some(aside))
}

/// Starts this executable for `arguments`, to go on once this command ended.
fn spawn_detached(arguments: &[&std::ffi::OsStr]) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: outlives this console.
        command.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    layrs_store_local::keep_standard_handles_private();
    command.spawn().map(drop)
}

/// Deletes a folder `set_aside` by a detached process (here, when none can
/// start), only while it is still the folder of `identity` (`purge_dropped`
/// either way). Returns the folder being deleted, if any. A folder neither
/// handed to that process nor deleted here is an error: the Room's record
/// then stays, and dropping it again resumes the purge.
fn purge_aside(aside: &Path, identity: &str) -> Result<Option<String>, CliError> {
    let aside_text = aside.to_string_lossy().into_owned();
    let arguments = [PURGE_COMMAND.as_ref(), aside.as_os_str(), identity.as_ref()];
    if spawn_detached(&arguments).is_err() {
        if purge_dropped(&[aside_text.clone(), identity.to_owned()]) != 0 {
            return Err(CliError::runtime(format!(
                "The Room's folder, set aside at {aside_text}, could not be deleted; its record stays: drop the Room again to finish"
            )));
        }
        return Ok(None);
    }
    Ok(Some(aside_text))
}

/// The folder of a physical Room that a drop set aside and stopped before
/// deleting it: among the folders set aside beside its path, the one of its
/// Worktree's identity (retired or not), with that identity.
fn set_aside_folder(
    project: &NativeWorkspace,
    room: &RoomRecord,
) -> Result<Option<(PathBuf, String)>, CliError> {
    let path = Path::new(&room.path);
    let (Some(worktree), RoomKind::Physical, Some(parent), Some(name)) = (
        room.worktree_id.as_deref(),
        room.kind,
        path.parent(),
        path.file_name().and_then(|name| name.to_str()),
    ) else {
        return Ok(None);
    };
    let Some(identity) = project.worktree_identity(worktree).map_err(error)? else {
        return Ok(None);
    };
    let prefix = format!(".{name}{DROPPED_MARK}");
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Ok(None);
    };
    Ok(entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|candidate| {
            candidate
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
                && same_folder(candidate, &identity)
        })
        .map(|aside| (aside, identity)))
}

/// Removes what a retired Room Worktree leaves in the Store besides its
/// history: caches and leftovers, so failing to remove them changes nothing.
fn forget_worktree_caches(project: &NativeWorkspace, room: &RoomRecord) {
    if let Some(worktree) = &room.worktree_id {
        let _ = project.forget_change_index(worktree);
        let _ = project.forget_staged_attempts(worktree);
        if matches!(room.kind, RoomKind::Virtual) {
            let _ = project.forget_vfs_journal(worktree);
        }
    }
}

/// Whether `path` is the folder of filesystem `identity`.
fn same_folder(path: &Path, identity: &str) -> bool {
    layrs_store_local::scm_v1::checkout::CheckoutReader::open(path, Some(identity)).is_ok()
}

/// The detached deletion. It only ever deletes a folder renamed aside by
/// `set_aside` (its name says so), retrying briefly while handles close,
/// and only what is inside the folder of the given identity, as old as its new
/// name: anything else is left.
pub fn purge_dropped(args: &[String]) -> i32 {
    let [path, identity] = args else {
        return 2;
    };
    let path = PathBuf::from(path);
    let marked = path.file_name().and_then(|name| name.to_str());
    let marked = marked.and_then(|name| name.strip_prefix('.')?.rsplit_once(DROPPED_MARK));
    let Some((name, Ok(aside_at))) = marked.map(|(name, at)| (name, at.parse::<u64>())) else {
        return 2;
    };
    if !path.is_absolute() {
        return 2;
    }
    // The clock of the files may be a tick late.
    let since = Duration::from_millis(aside_at.saturating_sub(10));
    for attempt in 0..20 {
        if !path.exists() {
            return 0;
        }
        let removed = match empty_folder(&path, identity, UNIX_EPOCH + since) {
            // Only an empty folder is removed by path: one that took this name
            // since then keeps its content.
            Ok(Some(true)) => std::fs::remove_dir(&path),
            // A program at work there wrote since: its files go back to where
            // the folder was, if nothing took that place.
            Ok(Some(false)) => {
                let before = path.with_file_name(name);
                if !before.exists() {
                    let _ = layrs_store_local::rename(&path, &before);
                }
                return 0;
            }
            Ok(None) => return 2,
            Err(error) => Err(error),
        };
        if removed.is_ok() {
            return 0;
        }
        std::thread::sleep(Duration::from_millis(250 * (attempt + 1)));
    }
    1
}

/// Deletes everything inside the folder of `identity` at `path`, which stays,
/// never following a link. No program was at work in a folder that Windows
/// renamed. `None`, with nothing deleted, if another folder is there.
#[cfg(windows)]
fn empty_folder(path: &Path, identity: &str, _: SystemTime) -> std::io::Result<Option<bool>> {
    // Held in place from the identity check until its content is gone.
    let _pin = pin_folder(path)?;
    if !same_folder(path, identity) {
        return Ok(None);
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let (kind, path) = (entry.file_type()?, entry.path());
        if kind.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else if kind.is_symlink() {
            // The link itself: a directory link or junction is removed as a
            // directory.
            std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path))?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    Ok(Some(true))
}

/// Holds a folder in place: a handle that does not share deletion keeps it
/// from being renamed, replaced or deleted while open.
#[cfg(windows)]
fn pin_folder(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_READ_ATTRIBUTES; FILE_SHARE_READ | FILE_SHARE_WRITE;
    // FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT.
    std::fs::OpenOptions::new()
        .access_mode(0x0000_0080)
        .share_mode(0x0000_0003)
        .custom_flags(0x0200_0000 | 0x0020_0000)
        .open(path)
}

/// Captures what the Room's folder holds before it is deleted, and returns the
/// resulting Step: a physical Room trusts its change index unless `full`, which
/// reads every local byte. Its folder's identity comes with it: only that very
/// folder is deleted afterwards. Then, for a virtual Room, what `.layrsignore`
/// kept out.
fn capture_before_drop(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
    full: bool,
) -> Result<(StepId, Option<String>, Vec<String>), CliError> {
    match room.kind {
        #[cfg(windows)]
        RoomKind::Virtual => {
            // A virtual Room's verifying capture keeps in-sync files by
            // reference and cannot store again what an unreadable pack held:
            // its folder may hold the only copy.
            if project.store_has_unreadable_pack().map_err(error)? {
                return Err(CliError::runtime(
                    "A registered pack of this Store cannot be read: a virtual Room is not deleted while its folder may hold the only copy of content. Copy what it holds, or repair the Store first.",
                ));
            }
            use layrs_client_core::native_scm::VfsHostCommand;
            let value = host_request(cli, project, room, VfsHostCommand::CaptureVerifying {})?;
            // The host lists what `.layrsignore` kept out of its capture (its
            // own metadata-only walk; no file is opened or hydrated).
            let ignored = value["ignored"]
                .as_array()
                .map(|ignored| {
                    ignored
                        .iter()
                        .filter_map(|path| path.as_str().map(str::to_owned))
                        .collect()
                })
                .ok_or_else(|| {
                    CliError::runtime(
                        "the Room's VFS host did not say which files its capture kept out; nothing was deleted",
                    )
                })?;
            let step = match value["stepId"].as_str() {
                Some(step) => step.to_owned(),
                None => status(cli, project, room)?["stepId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            };
            Ok((StepId::parse(step).map_err(error)?, None, ignored))
        }
        #[cfg(not(windows))]
        RoomKind::Virtual => {
            let _ = (cli, project);
            Err(CliError::runtime("virtual Rooms need Windows today"))
        }
        RoomKind::Physical => {
            let _ = cli;
            let (workspace, session, state) = project.open_room(room).map_err(in_room(room))?;
            let identity = state.worktree.filesystem_identity().to_owned();
            let reason = layrs_core::scm::CaptureReason::BeforeOperation;
            if full {
                drop(session);
                workspace.capture_verifying_all(reason)
            } else {
                workspace.capture_before_deletion(reason, session, state)
            }
            .map_err(in_room(room))?;
            // What the capture kept out is listed by the drop, once the
            // folder is set aside.
            Ok((step_to_merge(project, room)?, Some(identity), Vec::new()))
        }
    }
}

/// `parent/name`, or `parent/name-2`, `-3`... while that folder is taken
/// (a dropped Room's folder may still be being removed in the background).
fn free_room_folder(parent: &Path, name: &str) -> PathBuf {
    let taken =
        |path: &Path| std::fs::read_dir(path).is_ok_and(|mut entries| entries.next().is_some());
    let first = parent.join(name);
    if !taken(&first) {
        return first;
    }
    (2..1000)
        .map(|n| parent.join(format!("{name}-{n}")))
        .find(|path| !taken(path))
        .unwrap_or(first)
}

/// Makes `path`, unless it is an empty folder already: a Room never adopts any
/// other.
fn prepare_empty_folder(path: &Path) -> Result<Option<NewFolder>, CliError> {
    match std::fs::read_dir(path).map(|mut entries| entries.next().is_none()) {
        Ok(true) => Ok(None),
        Ok(false) => Err(CliError::usage(format!(
            "Room folder {} already exists and is not empty",
            path.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => NewFolder::make(path).map(Some),
        Err(e) => Err(error(e)),
    }
}

fn kind_text(kind: RoomKind) -> &'static str {
    match kind {
        RoomKind::Virtual => "virtual",
        RoomKind::Physical => "physical",
    }
}

fn unix_millis() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "native_room_tests.rs"]
mod tests;
