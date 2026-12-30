//! `layrs room` (ADR 0025): lightweight working folders, physical by default
//! (`--virtual` for a virtual one).
use crate::{
    args::{Cli, RoomCommand, RoomLocationAction},
    error::{CliError, error},
    input::absolute,
    render::{Rendered, quoted},
};
use layrs_client_core::native_scm::{
    NativeClientError, NativeWorkspace, RoomKind, RoomRecord, RoomsLocationSource, WorkspaceState,
    room_layer_name, set_user_rooms_location, user_rooms_location, user_rooms_location_file,
    virtual_room_origin,
};
use layrs_core::scm::{LayerHeadSet, LayerId, StepId, WorktreeId};
#[cfg(unix)]
use layrs_store_local::empty_folder;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Where a Room command runs: the project that owns the Store (and the Room
/// registry), and the Room the current folder belongs to, if any.
struct Context {
    project: NativeWorkspace,
    current_room: Option<String>,
    /// The project's state as discovery read it (Layer names and ids, the
    /// project folder): read once per command.
    project_state: WorkspaceState,
    /// The shared session the project's discovery opened: kept only by a
    /// merge (its first reads), released by every other command at once.
    project_session: Option<layrs_store_local::scm_v1::NativeStoreOpen>,
}

fn context(cli: &Cli) -> Result<Context, CliError> {
    let start = cli.root()?;
    // A discovery's opening session is kept for the project only (see
    // `Context::project_session`); only the state it read is kept otherwise.
    let discover = |root: &Path| NativeWorkspace::discover_session(root).map_err(error);
    if let Some((room_root, project_root)) = virtual_room_origin(&start).map_err(error)? {
        let (project, session, project_state) = discover(&project_root)?;
        let current_room = room_at(&project, &room_root)?;
        return Ok(Context {
            project,
            current_room,
            project_state,
            project_session: Some(session),
        });
    }
    let (here, here_session, here_state) = discover(&start)?;
    // A physical Room is a Worktree of the same Store: always act from the
    // project folder that owns the Store, so merges reach its files.
    let project_root = here
        .store_root()
        .parent()
        .ok_or_else(|| CliError::runtime("Store has no project folder"))?
        .to_path_buf();
    let here_root = PathBuf::from(here_state.worktree.checkout_root());
    let current_room = room_at(&here, &here_root)?;
    let (project, project_session, project_state) = if same_path(&project_root, &here_root) {
        (here, here_session, here_state)
    } else {
        drop(here_session);
        discover(&project_root)?
    };
    Ok(Context {
        project,
        current_room,
        project_state,
        project_session: Some(project_session),
    })
}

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

fn room_at(workspace: &NativeWorkspace, root: &Path) -> Result<Option<String>, CliError> {
    Ok(workspace
        .rooms()
        .map_err(error)?
        .into_iter()
        .find(|room| same_path(Path::new(&room.path), root))
        .map(|room| room.name))
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normalize = |p: &Path| {
        let text = p.to_string_lossy().trim_end_matches(['\\', '/']).to_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    normalize(a) == normalize(b)
}

fn selected(context: &Context, name: Option<&String>) -> Result<RoomRecord, CliError> {
    let name = name
        .cloned()
        .or_else(|| context.current_room.clone())
        .ok_or_else(|| CliError::usage("name the Room, or run this command from inside it"))?;
    context.project.room(&name).map_err(error)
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
    // A merge or a step reads projections: the Store's catalog loads while
    // the Room is discovered.
    if matches!(
        command,
        RoomCommand::Merge { .. } | RoomCommand::Step { .. }
    ) {
        layrs_store_local::scm_v1::request_catalog_warmup();
    }
    let span = layrs_store_local::perf::span("room.context");
    let mut context = context(cli)?;
    drop(span);
    // Only a merge's first reads continue in the discovery's session.
    let session = context.project_session.take();
    let session = match command {
        RoomCommand::Merge {
            preview: false,
            capture: false,
            ..
        } => session,
        _ => {
            drop(session);
            None
        }
    };
    match command {
        RoomCommand::Location { action, global } => {
            location(Some(&context.project), action, *global)
        }
        RoomCommand::List => list(&context.project),
        RoomCommand::Path { name } => {
            let room = context.project.room(name).map_err(error)?;
            Ok(Rendered {
                human: room.path.clone(),
                data: json!({ "room": room }),
            })
        }
        RoomCommand::New {
            name,
            physical,
            dir,
        } => new(
            cli,
            &context.project,
            &context.project_state,
            name,
            *physical,
            dir.as_deref(),
        ),
        RoomCommand::Status { name } => {
            let mut room = selected(&context, name.as_ref())?;
            let status = status(cli, &context.project, &mut room)?;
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
            let mut room = selected(&context, name.as_ref())?;
            let step = step(cli, &context.project, &mut room)?;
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
        RoomCommand::Merge {
            name,
            into,
            preview,
            capture,
        } => {
            let span = layrs_store_local::perf::span("room.selected");
            let mut room = selected(&context, name.as_ref())?;
            drop(span);
            // Held until the fast-forward attempt releases it (every path
            // that writes releases it first).
            if let Some(session) = session {
                context.project.adopt_session(session);
            }
            let merged = merge(
                cli,
                &context.project,
                &context.project_state,
                &mut room,
                into.as_deref(),
                *preview,
                *capture,
            );
            context.project.release_session();
            merged
        }
        RoomCommand::Drop {
            name,
            force,
            full,
            discard_ignored,
        } => {
            // One drop of a Room at a time, on its record as read under the
            // lock: a concurrent drop has finished or not started.
            let room = selected(&context, name.as_ref())?;
            let _lock = context.project.lock_room(&room.name).map_err(error)?;
            let room = context.project.room(&room.name).map_err(error)?;
            drop_room(cli, &context.project, room, *force, *full, *discard_ignored)
        }
    }
}

fn list(workspace: &NativeWorkspace) -> Result<Rendered, CliError> {
    let rooms = workspace.rooms().map_err(error)?;
    let rooms: Vec<_> = rooms.iter().map(|room| (room, room.is_gone())).collect();
    let human = if rooms.is_empty() {
        "No Room yet. Start one with `layrs room new NAME`.".to_owned()
    } else {
        rooms
            .iter()
            .map(|(room, gone)| {
                format!(
                    "{:<24} {:<8} {:<28} {}{}",
                    room.name,
                    kind_text(room.kind),
                    room.layer_name,
                    room.path,
                    if *gone { "  (gone)" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let listed = rooms.iter().map(|(room, gone)| {
        let mut listed = json!(room);
        listed["gone"] = json!(gone);
        listed
    });
    Ok(Rendered {
        human,
        data: json!({ "rooms": listed.collect::<Vec<_>>() }),
    })
}

fn new(
    cli: &Cli,
    workspace: &NativeWorkspace,
    state: &WorkspaceState,
    name: &str,
    physical: bool,
    dir: Option<&Path>,
) -> Result<Rendered, CliError> {
    // Before anything is created: a second `room new` of this name waits here,
    // then finds the Room.
    let _lock = workspace.lock_room(name).map_err(error)?;
    match workspace.room(name) {
        Err(NativeClientError::Missing(_)) => {}
        Ok(_) => return Err(CliError::usage(format!("Room {name} already exists"))),
        Err(unreadable) => return Err(error(unreadable)),
    }
    let source_layer_id = state
        .view
        .worktree(workspace.worktree_id())
        .and_then(|own| own.active_layer_id())
        .map(|layer| layer.as_str().to_owned());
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
    if let Some(holder) = room_at(workspace, &path)? {
        return Err(CliError::usage(format!(
            "Room {holder} has that folder, {}: `layrs room drop {holder}` first, or name another folder",
            path.display()
        )));
    }
    prepare_empty_folder(&path)?;
    workspace.check_worktree_root(&path).map_err(error)?;
    let path_text = path
        .to_str()
        .ok_or_else(|| CliError::usage("Room path must be UTF-8"))?
        .to_owned();
    // The Room's Layer starts at this folder's current Step (unsaved work is
    // captured first, as for any Layer creation).
    // A dropped Room keeps its Layer (and history): a new Room of the same
    // name gets the next free Layer name.
    let taken: std::collections::BTreeSet<String> = state
        .layers
        .iter()
        .map(|layer| layer.name().to_owned())
        .collect();
    let layer_name = std::iter::once(room_layer_name(name))
        .chain((2..1000).map(|n| format!("{}-{n}", room_layer_name(name))))
        .find(|candidate| !taken.contains(candidate))
        .ok_or_else(|| CliError::usage("no free Layer name for this Room"))?;
    let layer = workspace.create_layer(&layer_name).map_err(error)?;
    let base_step_id = own_base_step(&workspace.state().map_err(error)?)?;
    let virtual_room = !physical && cfg!(windows);
    let (kind, worktree_id, ticket) = if virtual_room {
        let data =
            crate::native_vfs::create_room_host(cli, &path, layer.id().as_str(), &base_step_id)?;
        (
            RoomKind::Virtual,
            data["ticket"]["worktreeId"].as_str().map(str::to_owned),
            Some(data["ticket"].clone()),
        )
    } else {
        // Physical Rooms keep a change index (ADR 0025): the files written
        // here are recognised by later captures without being reopened.
        let step = layrs_core::scm::StepId::parse(base_step_id.clone())
            .map_err(|e| CliError::runtime(e.to_string()))?;
        let created = workspace
            .create_room_worktree(&path, layer.id(), &step)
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
        layer_id: layer.id().as_str().to_owned(),
        layer_name: layer_name.clone(),
        source_layer_id,
        base_step_id,
        worktree_id,
        ticket,
        created_at: unix_millis(),
        merged_step_id: None,
    };
    workspace.record_room(&record).map_err(error)?;
    let note = if !physical && !virtual_room {
        "\n(virtual Rooms need Windows today: this one is a physical folder)"
    } else {
        ""
    };
    Ok(Rendered {
        human: format!(
            "Room {name} ready ({}) on Layer {layer_name}\n{path_text}{note}",
            kind_text(kind)
        ),
        data: json!({ "room": record }),
    })
}

fn own_base_step(state: &WorkspaceState) -> Result<String, CliError> {
    state
        .view
        .worktree(state.worktree.id())
        .and_then(|own| own.base_step_id())
        .map(|step| step.as_str().to_owned())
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
                    std::time::Duration::from_secs(3),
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
        room.ticket = Some(data["ticket"].clone());
        project.update_room(room).map_err(error)?;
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
fn step(cli: &Cli, project: &NativeWorkspace, room: &mut RoomRecord) -> Result<Value, CliError> {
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
            let (room_workspace, session, state) = project.open_room(room).map_err(error)?;
            let plan = room_workspace.capture_in(session, state).map_err(error)?;
            let (changed, step_id) = match &plan {
                layrs_client_core::native_scm::CapturePlan::Unchanged { step_id } => {
                    (false, step_id.as_str().to_owned())
                }
                layrs_client_core::native_scm::CapturePlan::Change(change) => {
                    (true, change.step_id().as_str().to_owned())
                }
            };
            Ok(json!({ "changed": changed, "stepId": step_id }))
        }
    }
}

/// The Layer a merge goes to: the one asked for, else the Room's source.
fn merge_target(
    project: &WorkspaceState,
    room: &RoomRecord,
    into: Option<&str>,
) -> Result<LayerId, CliError> {
    if let Some(layer) = into {
        return NativeWorkspace::layer_named_in(project, layer).map_err(error);
    }
    let source = room
        .source_layer_id
        .as_deref()
        .ok_or_else(|| CliError::usage("this Room has no source Layer: pass --into LAYER"))?;
    project
        .layers
        .iter()
        .find(|layer| layer.id().as_str() == source)
        .map(|layer| layer.id().clone())
        .ok_or_else(|| CliError::runtime("the Room's source Layer is no longer visible"))
}

/// The Room's last captured Step, as git merges a branch's last commit: its
/// working files are not read, and edits it has not captured stay in it.
/// `--capture` captures them first.
fn step_to_merge(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
    capture: bool,
) -> Result<StepId, CliError> {
    if capture {
        let _span = layrs_store_local::perf::span("room.merge.capture_room");
        let captured = step(cli, project, room)?;
        let step = captured["stepId"]
            .as_str()
            .ok_or_else(|| CliError::runtime("the Room has no captured Step"))?;
        return StepId::parse(step).map_err(error);
    }
    let _span = layrs_store_local::perf::span("room.merge.room_head");
    let worktree = worktree_of(room)?;
    project.worktree_base_step(&worktree).map_err(error)
}

fn merge(
    cli: &Cli,
    project: &NativeWorkspace,
    state: &WorkspaceState,
    room: &mut RoomRecord,
    into: Option<&str>,
    preview: bool,
    capture: bool,
) -> Result<Rendered, CliError> {
    // Layer names and ids are those discovery read: the Room's capture
    // changes only its own Layer's head. An unknown target refuses here.
    let target = merge_target(state, room, into)?;
    let head = step_to_merge(cli, project, room, capture)?;
    let _turn = (!preview)
        .then(|| project.lock_merges())
        .transpose()
        .map_err(error)?;
    let merge = RoomMerge {
        project,
        state,
        target,
        head,
        captured: capture,
    };
    if merge.is_known_merged(room)? {
        return merge.nothing_new(room, preview);
    }
    if !preview {
        if let Some(merged) = merge.fast_forward(room)? {
            return Ok(merged);
        }
    }
    // Asked only here, where no fast-forward pays for it: the target may hold
    // the Room's Step below its head without the Room knowing.
    if merge.target_holds_head()? {
        return merge.nothing_new(room, preview);
    }
    merge.weave(room, preview)
}

/// A Room's captured Step on its way into a Layer.
struct RoomMerge<'a> {
    project: &'a NativeWorkspace,
    /// The project, as discovery read it.
    state: &'a WorkspaceState,
    target: LayerId,
    head: StepId,
    /// `head` holds the Room's files as they are now.
    captured: bool,
}

impl RoomMerge<'_> {
    /// Nothing to merge: the Room captured nothing, or the target already
    /// holds its Step. The Room's last merge is only a hint (it may have gone
    /// to another Layer): the target's own head decides.
    fn is_known_merged(&self, room: &RoomRecord) -> Result<bool, CliError> {
        if self.head.as_str() == room.base_step_id {
            return Ok(true);
        }
        let at_head = self.state.view.layer_heads().iter().any(|target| {
            target.layer_id() == &self.target && target.step_ids() == [self.head.clone()]
        });
        Ok((at_head || self.is_recorded(room)) && self.target_holds_head()?)
    }

    fn target_name(&self) -> &str {
        self.state.layer_name(&self.target)
    }

    fn target_holds_head(&self) -> Result<bool, CliError> {
        self.project
            .is_held(&self.head, Some(&self.target))
            .map_err(error)
    }

    fn is_recorded(&self, room: &RoomRecord) -> bool {
        room.merged_step_id.as_deref() == Some(self.head.as_str())
    }

    /// Records the merge in the Room, so that a drop sees its work merged.
    fn record(&self, room: &mut RoomRecord) -> Result<(), CliError> {
        room.merged_step_id = Some(self.head.to_string());
        self.project
            .update_room(room)
            .map_err(|e| error(format!("recording the merge in Room {}: {e}", room.name)))
    }

    fn nothing_new(&self, room: &mut RoomRecord, preview: bool) -> Result<Rendered, CliError> {
        // A merge recorded nowhere (an interrupted one, or a Weave by hand) is
        // recorded now. A preview changes nothing.
        if !preview && self.head.as_str() != room.base_step_id && !self.is_recorded(room) {
            self.record(room)?;
        }
        let human = format!(
            "Room {}: no new captured Step to merge into {}",
            room.name,
            self.target_name()
        );
        Ok(self.rendered(room, human, json!({ "merged": false, "conflicts": [] })))
    }

    /// The target has not moved since the Room forked (or since its last
    /// merge): it advances to the Room's Step and only the changed files are
    /// written. `None` if it has moved.
    fn fast_forward(&self, room: &mut RoomRecord) -> Result<Option<Rendered>, CliError> {
        let span = layrs_store_local::perf::span("room.merge.fast_forward_attempt");
        let expected = room.merged_step_id.as_ref().unwrap_or(&room.base_step_id);
        let expected = StepId::parse(expected.clone()).map_err(error)?;
        // The Room's record after a fast-forward is written and synced
        // meanwhile; it replaces the old one only once the merge succeeded.
        let merged = RoomRecord {
            merged_step_id: Some(self.head.to_string()),
            ..room.clone()
        };
        let (attempt, staged) = std::thread::scope(|scope| {
            let staged = scope.spawn(|| self.project.stage_room_update(&merged));
            let attempt = self
                .project
                .fast_forward_layer(&self.target, &expected, &self.head);
            (attempt, staged.join())
        });
        drop(span);
        let materialized = match attempt {
            Ok(materialized) => materialized,
            Err(NativeClientError::NeedsIntegration) => return Ok(None),
            Err(e) => {
                return Err(error(format!(
                    "fast-forwarding {}: {e}",
                    self.target_name()
                )));
            }
        };
        let _span = layrs_store_local::perf::span("room.merge.update_room");
        if staged.is_ok_and(|staged| staged.is_ok_and(|staged| staged.commit().is_ok())) {
            *room = merged;
        } else {
            self.record(room)?;
        }
        let how = format!("fast-forward to {}", self.head);
        let data = json!({ "merged": true, "fastForward": true, "materialized": materialized });
        Ok(Some(self.merged(room, &how, materialized, data)))
    }

    /// Reconciles the Room's Step with a target that moved meanwhile. Each
    /// folder sees Layer heads through its own last Operation: the source is
    /// the Room's exact Step, not its Layer. The project folder is not
    /// captured: its working changes are carried, unrecorded; acceptance writes
    /// only the paths the result changes, each proven to hold its base content.
    fn weave(&self, room: &mut RoomRecord, preview: bool) -> Result<Rendered, CliError> {
        let (project, head, target) = (self.project, self.head.as_str(), self.target.as_str());
        let (plan, accepted) = if preview {
            let plan = project.prepare_named_weave_without_capture(head, target);
            (plan.map_err(error)?, None)
        } else {
            let merged = project.merge_named_without_capture(head, target);
            merged.map_err(error)?
        };
        let Some(accepted) = accepted else {
            let conflicts = plan.plan().conflicts().values();
            let conflicts: Vec<Value> = conflicts
                .map(|conflict| serde_json::to_value(conflict).unwrap_or(Value::Null))
                .collect();
            return self.not_merged(room, preview, &conflicts);
        };
        self.record(room)?;
        let how = format!("Step {}", accepted.step_id);
        let data = json!({ "merged": true, "weave": accepted });
        Ok(self.merged(room, &how, accepted.materialized, data))
    }

    /// A preview, or a merge that conflicts: nothing was written.
    fn not_merged(
        &self,
        room: &RoomRecord,
        preview: bool,
        conflicts: &[Value],
    ) -> Result<Rendered, CliError> {
        let (name, target) = (&room.name, self.target_name());
        let label = quoted(self.state.layer_label(&self.target));
        // The folder is not captured: say so when it has working changes.
        let dirty = preview
            .then(|| self.project.is_dirty().map_err(error))
            .transpose()?;
        let human = if conflicts.is_empty() {
            let files = match dirty {
                Some(true) => {
                    "; the project folder has working changes: the merge refuses if they touch a path it writes"
                }
                _ => "",
            };
            format!("Room {name} merges cleanly into {target}{files}")
        } else if self
            .project
            .layer_conflicts(&self.target)
            .map_err(error)?
            .is_empty()
        {
            format!(
                "Room {name} conflicts with {target} on {} path(s); nothing was merged. In the project folder, `layrs weave {} --target {label}` records the conflict to resolve.",
                conflicts.len(),
                self.head,
            )
        } else {
            format!(
                "{target} has conflicts to resolve first: see `layrs weave conflicts --layer {label}`; nothing was merged"
            )
        };
        let data = json!({ "merged": false, "conflicts": conflicts, "projectDirty": dirty });
        Ok(self.rendered(room, human, data))
    }

    fn merged(&self, room: &RoomRecord, how: &str, materialized: bool, data: Value) -> Rendered {
        let files = if materialized {
            "; project files updated"
        } else {
            ""
        };
        let human = format!(
            "Room {} merged into {} ({how}){files}",
            room.name,
            self.target_name()
        );
        self.rendered(room, human, data)
    }

    /// What happened, with the keys every merge answers. Edits not captured are
    /// named whenever the Room's files were not, if they are still there: whether
    /// they hold any is not known without reading them.
    fn rendered(&self, room: &RoomRecord, mut human: String, mut data: Value) -> Rendered {
        if !self.captured && !room.is_gone() {
            human += &format!(
                "\nedits not captured in Room {} are not merged (`layrs room step`, or `room merge --capture`)",
                room.name
            );
        }
        data["room"] = json!(room);
        data["target"] = json!(self.target_name());
        data["stepId"] = json!(self.head);
        data["captured"] = json!(self.captured);
        Rendered { human, data }
    }
}

fn drop_room(
    cli: &Cli,
    project: &NativeWorkspace,
    mut room: RoomRecord,
    force: bool,
    full: bool,
    discard_ignored: bool,
) -> Result<Rendered, CliError> {
    if let Some(finished) = finish_interrupted_drop(project, &room, discard_ignored)? {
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
    let merged = room.merged_step_id.as_deref() == Some(head.as_str());
    let settled = head.as_str() == room.base_step_id
        || (merged && project.is_held(&head, None).map_err(error)?);
    let name = &room.name;
    if !settled && !force {
        let why = if merged {
            format!(
                "was merged, but no Layer holds its work now (undone or squashed since). To merge it again, `layrs room merge {name}`; else"
            )
        } else {
            format!("has work not merged yet. Merge it with `layrs room merge {name}`, or")
        };
        return Err(CliError::usage(format!(
            "Room {name} {why} drop it anyway with --force: its last Step, {head}, stays in the history."
        )));
    }
    // The whole folder goes, but its capture skips what `.layrsignore` (or
    // `.git`) keeps out: such files would be lost, `--force` included,
    // unless the drop is told to delete them. A virtual Room's host listed
    // them; a physical Room's folder is listed once set aside.
    if !discard_ignored {
        refuse_ignored(&room, &outside, &room.path)?;
    }
    let kept = if settled {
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
    forget_worktree_caches(project, &room);
    project.forget_room(&room).map_err(|e| {
        error(format!(
            "Room {} was dropped but its record stays ({e}): run `layrs room drop {}` again to finish",
            room.name, room.name
        ))
    })?;
    Ok(Rendered {
        human: format!(
            "Room {} dropped; its last Step is {head}, {kept}",
            room.name
        ),
        data: json!({ "room": room, "dropped": true, "stepId": head, "unmergedKept": !settled, "purging": purging }),
    })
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

/// Moves the Room's Layer in the project, which saw it only as the Room began,
/// to `head`, the Room's last Step: with the folder gone, nothing else leads
/// there. Answers where that Step is.
fn keep_on_layer(
    project: &NativeWorkspace,
    room: &RoomRecord,
    head: &StepId,
) -> Result<String, CliError> {
    let layer = LayerId::parse(room.layer_id.clone()).map_err(error)?;
    let view = project.state().map_err(error)?.view;
    let mut layers = view.layer_heads().iter();
    let seen = layers.find(|heads| heads.layer_id() == &layer);
    let moved = match seen.map(LayerHeadSet::step_ids) {
        // The project went back to before it made the Room.
        None => project.show_layer(&layer, head).map(|()| false),
        Some(_) if project.is_held(head, Some(&layer)).map_err(error)? => Ok(false),
        Some([seen]) => project.fast_forward_layer(&layer, seen, head),
        Some(_) => Err(NativeClientError::NeedsIntegration),
    };
    let (on, updated) = match moved {
        Ok(updated) => ("on", updated),
        // The Room worked on another line than its own Layer.
        Err(NativeClientError::NeedsIntegration) => ("not on", false),
        Err(e) => return Err(error(e)),
    };
    let state = project.state().map_err(error)?;
    let files = if updated {
        "; project files updated"
    } else {
        ""
    };
    Ok(format!("{on} Layer {}{files}", state.layer_name(&layer)))
}

/// A drop that stopped part way left the folder gone from its path. Finishes it
/// if it had retired the Worktree; else puts a folder set aside back, to be
/// dropped as usual.
fn finish_interrupted_drop(
    project: &NativeWorkspace,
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
    forget_worktree_caches(project, room);
    project.forget_room(room).map_err(error)?;
    Ok(Some(Rendered {
        human: format!(
            "Room {} dropped (an interrupted drop finished); its last Step is {head}",
            room.name
        ),
        data: json!({ "room": room, "dropped": true, "resumed": true, "stepId": head, "purging": purging }),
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

fn first_paths(paths: &[String]) -> String {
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
/// and only what is inside the folder of the given identity: anything else is
/// left for recovery.
pub fn purge_dropped(args: &[String]) -> i32 {
    let [path, identity] = args else {
        return 2;
    };
    let path = PathBuf::from(path);
    let marked = path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('.') && name.contains(DROPPED_MARK));
    if !marked || !path.is_absolute() {
        return 2;
    }
    for attempt in 0..20 {
        if !path.exists() {
            return 0;
        }
        let removed = match empty_folder(&path, identity) {
            // Only an empty folder is removed by path: one that took this name
            // since then keeps its content.
            Ok(true) => std::fs::remove_dir(&path),
            Ok(false) => return 2,
            Err(error) => Err(error),
        };
        if removed.is_ok() {
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1)));
    }
    1
}

/// Deletes everything inside the folder of `identity` at `path`, which stays,
/// never following a link. `false`, with nothing deleted, if another folder is
/// there.
#[cfg(windows)]
fn empty_folder(path: &Path, identity: &str) -> std::io::Result<bool> {
    // Held in place from the identity check until its content is gone.
    let _pin = pin_folder(path)?;
    if !same_folder(path, identity) {
        return Ok(false);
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
    Ok(true)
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
            let (workspace, session, state) = project.open_room(room).map_err(error)?;
            let identity = state.worktree.filesystem_identity().to_owned();
            let reason = layrs_core::scm::CaptureReason::BeforeOperation;
            if full {
                drop(session);
                workspace.capture_verifying_all(reason)
            } else {
                workspace.capture_before_deletion(reason, session, state)
            }
            .map_err(error)?;
            // What the capture kept out is listed by the drop, once the
            // folder is set aside.
            Ok((last_step(project, room)?, Some(identity), Vec::new()))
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

/// A Room never adopts an existing non-empty folder.
fn prepare_empty_folder(path: &PathBuf) -> Result<(), CliError> {
    match std::fs::read_dir(path) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(CliError::usage(format!(
                    "Room folder {} already exists and is not empty",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(path).map_err(error)
        }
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
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "native_room_tests.rs"]
mod tests;
