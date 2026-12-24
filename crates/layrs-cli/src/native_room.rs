//! `layrs room` (ADR 0025): lightweight working folders, physical by default
//! (`--virtual` for a virtual one, council s10).
use crate::{
    args::{Cli, RoomCommand, RoomLocationAction},
    error::{CliError, error},
    render::Rendered,
};
use layrs_client_core::native_scm::{
    NativeWorkspace, RoomKind, RoomRecord, RoomsLocationSource, room_layer_name,
    set_user_rooms_location, user_rooms_location, user_rooms_location_file, validate_room_name,
    virtual_room_origin,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Where a Room command runs: the project that owns the Store (and the Room
/// registry), and the Room the current folder belongs to, if any.
struct Context {
    project: NativeWorkspace,
    current_room: Option<String>,
    /// The project's state as discovery read it (Layer names and ids, the
    /// project folder): read once per command.
    project_state: layrs_client_core::native_scm::WorkspaceState,
    /// The shared session the project's discovery opened: kept only by a
    /// merge (its first reads), released by every other command at once.
    project_session: Option<layrs_store_local::scm_v1::NativeStoreOpen>,
}

fn context(cli: &Cli) -> Result<Context, CliError> {
    let start = cli.root()?;
    let start = std::path::absolute(&start).map_err(error)?;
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
                    "Room {} ({}) on Layer {}\n{}\nStep {}",
                    room.name,
                    kind_text(room.kind),
                    room.layer_name,
                    room.path,
                    status["stepId"].as_str().unwrap_or("?")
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
            context.project.release_held_session();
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
    let human = if rooms.is_empty() {
        "No Room yet. Start one with `layrs room new NAME`.".to_owned()
    } else {
        rooms
            .iter()
            .map(|room| {
                format!(
                    "{:<24} {:<8} {:<28} {}",
                    room.name,
                    kind_text(room.kind),
                    room.layer_name,
                    room.path
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    Ok(Rendered {
        human,
        data: json!({ "rooms": rooms }),
    })
}

fn new(
    cli: &Cli,
    workspace: &NativeWorkspace,
    state: &layrs_client_core::native_scm::WorkspaceState,
    name: &str,
    physical: bool,
    dir: Option<&Path>,
) -> Result<Rendered, CliError> {
    validate_room_name(name).map_err(error)?;
    if workspace.room(name).is_ok() {
        return Err(CliError::usage(format!("Room {name} already exists")));
    }
    let source_layer_id = state
        .view
        .worktrees()
        .iter()
        .find(|worktree| worktree.worktree_id() == workspace.worktree_id())
        .and_then(|worktree| worktree.active_layer_id())
        .map(|layer| layer.as_str().to_owned());
    let path = match dir {
        Some(dir) => std::path::absolute(dir).map_err(error)?,
        None => free_room_folder(
            &workspace
                .rooms_location(state.space.name(), state.space.id().as_str())
                .map_err(error)?
                .parent,
            name,
        ),
    };
    prepare_empty_folder(&path)?;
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
    let base_step_id = own_base_step(workspace)?;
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

fn own_base_step(workspace: &NativeWorkspace) -> Result<String, CliError> {
    workspace
        .state()
        .map_err(error)?
        .view
        .worktrees()
        .iter()
        .find(|worktree| worktree.worktree_id() == workspace.worktree_id())
        .and_then(|worktree| worktree.base_step_id())
        .map(|step| step.as_str().to_owned())
        .ok_or_else(|| CliError::runtime("folder has no base Step"))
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
            Err(message) if message.starts_with("invalid_vfs_control_request") => {}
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
    match execute_vfs_control(VfsControlRequest {
        ticket: ticket.clone(),
        command: command.clone(),
    }) {
        // A host started by an older layrs does not know this request: stop
        // it (its work stays in the folder), start one from this executable
        // and retry once.
        Err(message) if message.starts_with("invalid_vfs_control_request") => {
            let _ = execute_vfs_control(VfsControlRequest {
                ticket,
                command: VfsHostCommand::Stop {},
            });
            let data = crate::native_vfs::start_room_host(cli, Path::new(&room.path))?;
            room.ticket = Some(data["ticket"].clone());
            project.update_room(room).map_err(error)?;
            let ticket: VfsHostTicket = serde_json::from_value(data["ticket"].clone())
                .map_err(|_| CliError::runtime("VFS host returned an invalid ticket"))?;
            execute_vfs_control(VfsControlRequest { ticket, command }).map_err(error)
        }
        other => other.map_err(error),
    }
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
            Ok(json!({ "stepId": own_base_step(&room_workspace)?, "dirty": dirty }))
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

fn layer_name_of(
    state: &layrs_client_core::native_scm::WorkspaceState,
    id: &str,
) -> Result<String, CliError> {
    state
        .layers
        .iter()
        .find(|layer| layer.id().as_str() == id)
        .map(|layer| layer.name().to_owned())
        .ok_or_else(|| CliError::runtime("the Room's source Layer is no longer visible"))
}

fn merge(
    cli: &Cli,
    project: &NativeWorkspace,
    project_state: &layrs_client_core::native_scm::WorkspaceState,
    room: &mut RoomRecord,
    into: Option<&str>,
    preview: bool,
    capture: bool,
) -> Result<Rendered, CliError> {
    let span = layrs_store_local::perf::span("room.merge.target");
    let target = match into {
        Some(layer) => layer.to_owned(),
        None => layer_name_of(
            project_state,
            room.source_layer_id.as_deref().ok_or_else(|| {
                CliError::usage("this Room has no source Layer: pass --into LAYER")
            })?,
        )?,
    };
    drop(span);
    // The Room's last captured Step, as git merges a branch's last commit
    // (council s13 Q4): its working files are not read, and edits it has not
    // captured stay in it. `--capture` captures them first.
    let head = if capture {
        let span = layrs_store_local::perf::span("room.merge.capture_room");
        let captured = step(cli, project, room)?;
        drop(span);
        captured["stepId"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| CliError::runtime("the Room has no captured Step"))?
    } else {
        let _span = layrs_store_local::perf::span("room.merge.room_head");
        let worktree = room
            .worktree_id
            .as_deref()
            .ok_or_else(|| CliError::runtime("the Room has no Worktree yet"))?;
        let worktree = layrs_core::scm::WorktreeId::parse(worktree.to_owned())
            .map_err(|e| CliError::runtime(e.to_string()))?;
        project
            .worktree_base_step(&worktree)
            .map_err(error)?
            .as_str()
            .to_owned()
    };
    // Said whenever the Room's files were not captured: whether they hold
    // edits is not known without reading them.
    let uncaptured = (!capture).then(|| {
        format!(
            "edits not captured in Room {} are not merged (`layrs room step`, or `room merge --capture`)",
            room.name
        )
    });
    let with_note = |human: String| match &uncaptured {
        Some(note) => format!("{human}\n{note}"),
        None => human,
    };
    // Layer names and ids are those discovery read: the Room's capture
    // changes only its own Layer's head. An unknown target refuses here.
    let target_id = NativeWorkspace::layer_named_in(project_state, &target).map_err(error)?;
    let parse = |step: &str| {
        layrs_core::scm::StepId::parse(step.to_owned())
            .map_err(|e| CliError::runtime(e.to_string()))
    };
    // Nothing to merge: the Room captured nothing, or the target already
    // holds its Step. The Room's last merge is only a hint (it may have gone
    // to another Layer): the target's own head decides.
    let nothing_new = head == room.base_step_id || {
        let step = parse(&head)?;
        let at_head = project_state
            .view
            .layer_heads()
            .iter()
            .any(|h| h.layer_id() == &target_id && h.step_ids() == [step.clone()]);
        (at_head || room.merged_step_id.as_deref() == Some(&head))
            && project
                .layer_contains_step(&target_id, &step)
                .map_err(error)?
    };
    if nothing_new {
        // The target holds the Room's Step: a merge recorded nowhere (an
        // interrupted one, or a Weave by hand) is recorded now, so that a
        // drop sees the work merged. A preview changes nothing.
        if !preview && head != room.base_step_id && room.merged_step_id.as_deref() != Some(&head) {
            room.merged_step_id = Some(head.clone());
            project
                .update_room(room)
                .map_err(|e| error(format!("recording the merge in Room {}: {e}", room.name)))?;
        }
        return Ok(Rendered {
            human: with_note(format!(
                "Room {}: no new captured Step to merge into {target}",
                room.name
            )),
            data: json!({ "room": room, "target": target, "merged": false, "conflicts": [], "stepId": head, "captured": capture }),
        });
    }
    // Fast path: the target has not moved since the Room forked (or since its
    // last merge), so the target simply advances to the Room's Step and only
    // the changed files are written. Otherwise a full Weave reconciles both.
    let expected = room
        .merged_step_id
        .clone()
        .unwrap_or_else(|| room.base_step_id.clone());
    if !preview {
        let span = layrs_store_local::perf::span("room.merge.fast_forward_attempt");
        // The Room's record after a fast-forward is written and synced
        // meanwhile; it replaces the old one only once the merge succeeded.
        let merged_record = RoomRecord {
            merged_step_id: Some(head.clone()),
            ..room.clone()
        };
        let (attempt, staged) = std::thread::scope(|scope| {
            let staged = scope.spawn(|| project.stage_room_update(&merged_record));
            let attempt =
                project.fast_forward_layer(&target_id, &parse(&expected)?, &parse(&head)?);
            let staged = staged.join().unwrap_or(Err(
                layrs_client_core::native_scm::NativeClientError::InvalidState(
                    "staging the Room record panicked",
                ),
            ));
            Ok::<_, CliError>((attempt, staged))
        })?;
        drop(span);
        match attempt {
            Ok(materialized) => {
                room.merged_step_id = Some(head.clone());
                let _span = layrs_store_local::perf::span("room.merge.update_room");
                staged
                    .and_then(|staged| staged.commit())
                    .or_else(|_| project.update_room(room))
                    .map_err(|e| {
                        error(format!("recording the merge in Room {}: {e}", room.name))
                    })?;
                return Ok(Rendered {
                    human: with_note(format!(
                        "Room {} merged into {target} (fast-forward to {head}){}",
                        room.name,
                        if materialized {
                            "; project files updated"
                        } else {
                            ""
                        }
                    )),
                    data: json!({ "room": room, "target": target, "merged": true, "fastForward": true, "materialized": materialized, "stepId": head, "captured": capture }),
                });
            }
            Err(layrs_client_core::native_scm::NativeClientError::NeedsIntegration) => {}
            Err(e) => return Err(error(format!("fast-forwarding {target}: {e}"))),
        }
    }
    // Each folder sees Layer heads through its own last Operation: name the
    // Room's exact captured Step as the source, not its Layer.
    // The project folder is not captured (council s10, Q2: git's merge): its
    // working changes are carried, unrecorded; acceptance writes only the
    // paths the result changes, each proven to hold its base content.
    let span = layrs_store_local::perf::span("room.merge.weave_prepare");
    let plan = project
        .prepare_named_weave_without_capture(&head, &target)
        .map_err(error)?;
    drop(span);
    let conflicts: Vec<Value> = plan
        .plan()
        .conflicts()
        .values()
        .map(|conflict| serde_json::to_value(conflict).unwrap_or(Value::Null))
        .collect();
    if preview || !conflicts.is_empty() {
        // The folder is not captured (Q2): say so when it has working
        // changes, which refuse the merge if they touch a path it writes.
        let dirty = if preview {
            Some(project.is_dirty().map_err(error)?)
        } else {
            None
        };
        let human = if conflicts.is_empty() && dirty == Some(true) {
            format!(
                "Room {} merges cleanly into {target}; the project folder has working changes: the merge refuses if they touch a path it writes",
                room.name
            )
        } else if conflicts.is_empty() {
            format!("Room {} merges cleanly into {target}", room.name)
        } else {
            // The exact Step this preparation wove: the project may still
            // see the Room's Layer at an older head.
            format!(
                "Room {} conflicts with {target} on {} path(s); nothing was merged. Resolve with `layrs weave {head} --target {target}`.",
                room.name,
                conflicts.len(),
            )
        };
        return Ok(Rendered {
            human: with_note(human),
            data: json!({ "room": room, "target": target, "conflicts": conflicts, "merged": false, "projectDirty": dirty, "stepId": head, "captured": capture }),
        });
    }
    let span = layrs_store_local::perf::span("room.merge.weave_accept");
    let accepted = project.accept_merge(&plan).map_err(error)?;
    drop(span);
    room.merged_step_id = Some(head.clone());
    project.update_room(room).map_err(error)?;
    let human = with_note(format!(
        "Room {} merged into {target} (Step {}){}",
        room.name,
        accepted.step_id,
        if accepted.materialized {
            "; project files updated"
        } else {
            ""
        }
    ));
    Ok(Rendered {
        human,
        data: json!({ "room": room, "target": target, "merged": true, "weave": accepted, "stepId": head, "captured": capture }),
    })
}

fn drop_room(
    cli: &Cli,
    project: &NativeWorkspace,
    mut room: RoomRecord,
    force: bool,
    full: bool,
    discard_ignored: bool,
) -> Result<Rendered, CliError> {
    // A drop that stopped part way left the folder gone from its path.
    let missing = matches!(
        std::fs::symlink_metadata(&room.path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    );
    if let Some(worktree) = room.worktree_id.as_deref().filter(|_| missing) {
        let aside = set_aside_folder(project, &room)?;
        // Stopped once the Worktree was retired: the folder's work was
        // verified and kept then. A physical Room's folder still set aside
        // (that very folder, by its identity) is deleted, then the record,
        // once the retirement is durable (its first sync may have failed).
        if project.worktree_retired(worktree).map_err(error)? {
            project.retire_worktree(worktree).map_err(error)?;
            let purging = match &aside {
                Some((aside, identity)) => purge_aside(aside, identity)?,
                None => None,
            };
            forget_worktree_caches(project, &room);
            project.forget_room(&room).map_err(error)?;
            return Ok(Rendered {
                human: format!(
                    "Room {} dropped (an interrupted drop finished); its Steps stay on Layer {}",
                    room.name, room.layer_name
                ),
                data: json!({ "room": room, "dropped": true, "resumed": true, "purging": purging }),
            });
        }
        // Stopped with a physical Room's folder set aside: back to its
        // path, then dropped as usual.
        if let Some((aside, _)) = aside {
            std::fs::rename(&aside, &room.path).map_err(error)?;
        }
    }
    // Whatever the folder holds is captured first: dropping never loses work
    // that the capture sees, it stays on the Room's Layer. Two equal passes;
    // a physical Room trusts its change index as git trusts its index
    // (council s10, Q4: exact stat match, racy entries read again), unless
    // `--full` rereads every local byte. A virtual Room rechecks its
    // placeholders live.
    let span = layrs_store_local::perf::span("room.drop.verify_all");
    let (head, identity, outside) = verify_all(cli, project, &mut room, full)?;
    drop(span);
    let settled = head == room.base_step_id || room.merged_step_id.as_deref() == Some(&head);
    if !settled && !force {
        return Err(CliError::usage(format!(
            "Room {} has work not merged yet (kept on Layer {}). Merge it with `layrs room merge {}`, or drop it anyway with --force (the work stays on that Layer).",
            room.name, room.layer_name, room.name
        )));
    }
    let path = PathBuf::from(&room.path);
    // The whole folder goes, but its capture skips what `.layrsignore` (or
    // `.git`) keeps out: such files would be lost, `--force` included,
    // unless the drop is told to delete them. A virtual Room's host listed
    // them; a physical Room's folder is listed once set aside, below.
    if !discard_ignored {
        refuse_ignored(&room, &outside)?;
    }
    match room.kind {
        #[cfg(windows)]
        RoomKind::Virtual => {
            let span = layrs_store_local::perf::span("room.drop.host_stop");
            host_request(
                cli,
                project,
                &mut room,
                layrs_client_core::native_scm::VfsHostCommand::Stop {},
            )?;
            drop(span);
        }
        #[cfg(not(windows))]
        RoomKind::Virtual => {}
        RoomKind::Physical => {}
    }
    let span = layrs_store_local::perf::span("room.drop.discard_folder");
    let retire = || match &room.worktree_id {
        Some(worktree) => project.retire_worktree(worktree).map_err(error),
        None => Ok(()),
    };
    let purging = match room.kind {
        // Unregistering a sync root walks its every placeholder (seconds at
        // 10k files): a detached process unregisters, then deletes it.
        #[cfg(windows)]
        RoomKind::Virtual => {
            let purging = discard_virtual_folder(&path)?;
            retire()?;
            purging
        }
        // Undone until the Worktree is retired: the folder is set aside,
        // listed (nothing may have appeared since the capture that no Step
        // keeps), the Worktree retired, and only then is the folder deleted.
        // A refusal before the retirement puts the folder back.
        _ => {
            let identity = identity
                .as_deref()
                .ok_or_else(|| CliError::runtime("the Room's folder identity is unknown"))?;
            let aside = set_aside(&path, identity)?;
            let put_back = |aside: &Path, e: CliError| match std::fs::rename(aside, &path) {
                Ok(()) => e,
                Err(_) => CliError::runtime(format!(
                    "{}; the Room's folder was left at {} (rename it back to {})",
                    e.message,
                    aside.display(),
                    path.display()
                )),
            };
            if let Some(aside) = aside.as_deref().filter(|_| !discard_ignored) {
                let outside = layrs_core::scm::StepId::parse(head.clone())
                    .map_err(|e| CliError::runtime(e.to_string()))
                    .and_then(|step| {
                        project
                            .entries_outside_step(aside, identity, &step, 6)
                            .map_err(error)
                    })
                    .and_then(|outside| refuse_ignored(&room, &outside));
                if let Err(e) = outside {
                    return Err(put_back(aside, e));
                }
            }
            if let Err(e) = retire() {
                // Once published, the retirement stands even if it failed
                // after: the folder stays set aside for a new drop to finish.
                let retired = room
                    .worktree_id
                    .as_deref()
                    .map(|worktree| project.worktree_retired(worktree));
                return Err(match (&aside, retired) {
                    (Some(aside), Some(Ok(false)) | None) => put_back(aside, e),
                    (Some(aside), _) => CliError::runtime(format!(
                        "{}; the Room's folder is kept at {}: run `layrs room drop {}` again to finish",
                        e.message,
                        aside.display(),
                        room.name
                    )),
                    (None, _) => e,
                });
            }
            match aside {
                Some(aside) => purge_aside(&aside, identity)?,
                None => None,
            }
        }
    };
    drop(span);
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
            "Room {} dropped; its Steps stay on Layer {}",
            room.name, room.layer_name
        ),
        data: json!({ "room": room, "dropped": true, "unmergedKept": !settled, "purging": purging }),
    })
}

/// Refuses to delete a Room's folder holding the files `outside` no Step
/// keeps.
fn refuse_ignored(room: &RoomRecord, outside: &[String]) -> Result<(), CliError> {
    if outside.is_empty() {
        return Ok(());
    }
    let more = if outside.len() > 5 { ", ..." } else { "" };
    Err(CliError::usage(format!(
        "Room {} holds files no Step keeps (ignored): {}{more}. Move them out of {}, or drop it with --discard-ignored to delete them with the folder.",
        room.name,
        outside[..outside.len().min(5)].join(", "),
        room.path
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
    let mut command = std::process::Command::new(std::env::current_exe().map_err(error)?);
    command
        .arg(PURGE_VIRTUAL_COMMAND)
        .arg(&target)
        .arg(&identity)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: outlives this console.
        command.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    crate::native_vfs::keep_standard_handles_private();
    if command.spawn().is_err() {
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

/// Renames a dropped Room's folder aside on its volume (at once, and undone
/// by renaming it back), so dropping never waits for every file. A refused
/// rename means a handle is still open inside (council r5): the folder is
/// never deleted in place, the drop fails and the Room is kept. Only the
/// folder of `identity` is taken: one found renamed under another identity
/// is put back. `None` when the folder is already gone.
fn set_aside(path: &Path, identity: &str) -> Result<Option<PathBuf>, CliError> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| CliError::runtime("Room folder has no UTF-8 name"))?;
    let aside = path.with_file_name(format!(".{name}{DROPPED_MARK}{}", unix_millis()));
    // A VFS host that just acknowledged Stop may still be closing its handles
    // on the folder: retry the rename briefly before deleting in place.
    let mut renamed = std::fs::rename(path, &aside).is_ok();
    for attempt in 0..30 {
        if renamed || !path.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20 + 10 * attempt));
        renamed = std::fs::rename(path, &aside).is_ok();
    }
    if !renamed {
        if !path.exists() {
            return Ok(None);
        }
        return Err(CliError::runtime(format!(
            "Room folder {} is still in use (a program holds a file or folder open in it); close it and drop again. Nothing was deleted.",
            path.display()
        )));
    }
    if !same_folder(&aside, identity) {
        let _ = std::fs::rename(&aside, path);
        return Err(CliError::runtime(format!(
            "Room folder {} changed before it was deleted (another folder took its place). Nothing was deleted.",
            path.display()
        )));
    }
    Ok(Some(aside))
}

/// Deletes a folder `set_aside` by a detached process (here, when none can
/// start), only while it is still the folder of `identity` (`purge_dropped`
/// either way). Returns the folder being deleted, if any. A folder neither
/// handed to that process nor deleted here is an error: the Room's record
/// then stays, and dropping it again resumes the purge.
fn purge_aside(aside: &Path, identity: &str) -> Result<Option<String>, CliError> {
    let aside_text = aside.to_string_lossy().into_owned();
    let mut command = std::process::Command::new(std::env::current_exe().map_err(error)?);
    command
        .arg(PURGE_COMMAND)
        .arg(aside)
        .arg(identity)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP: outlives this console.
        command.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    crate::native_vfs::keep_standard_handles_private();
    if command.spawn().is_err() {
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
/// and only while it is still the folder of the given identity, checked
/// right before each removal: anything else is left for recovery.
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
        // Pinned before the identity check and until its content is gone, so
        // the content deleted is that of the folder checked.
        let pin = pin_folder(&path);
        if !same_folder(&path, identity) {
            return 2;
        }
        // The pin is released at the end of this closure, before removal.
        let emptied = pin.and_then(|_pin| empty_folder(&path));
        // Only an empty folder is removed by path: a folder that took this
        // name after the pin was released keeps its content.
        match emptied.and_then(|()| std::fs::remove_dir(&path)) {
            Ok(()) => return 0,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(250 * (attempt + 1))),
        }
    }
    1
}

/// Holds a folder in place: on Windows, a handle that does not share
/// deletion keeps it from being renamed, replaced or deleted while open.
/// Unix cannot hold a directory's name; there `purge_dropped` relies on
/// the folder's private set-aside name.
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
#[cfg(not(windows))]
fn pin_folder(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Deletes everything inside `path`, never following a link.
fn empty_folder(path: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let (kind, path) = (entry.file_type()?, entry.path());
        if kind.is_dir() {
            std::fs::remove_dir_all(path)?;
        } else if kind.is_symlink() {
            // The link itself: a Windows directory link or junction is
            // removed as a directory.
            std::fs::remove_file(&path).or_else(|_| std::fs::remove_dir(&path))?;
        } else {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Captures the Room again reading every local byte (no change-index trust)
/// and returns its resulting Step: the verification required before deleting.
/// A physical Room's folder identity comes with it: only that very folder
/// is deleted afterwards.
fn verify_all(
    cli: &Cli,
    project: &NativeWorkspace,
    room: &mut RoomRecord,
    full: bool,
) -> Result<(String, Option<String>, Vec<String>), CliError> {
    match room.kind {
        #[cfg(windows)]
        RoomKind::Virtual => {
            // A virtual Room's verifying capture keeps in-sync files by
            // reference and cannot store again what an unreadable pack held:
            // its folder may hold the only copy (council s18 r3).
            if project.store_has_unreadable_pack().map_err(error)? {
                return Err(CliError::runtime(
                    "A registered pack of this Store cannot be read: a virtual Room is not deleted while its folder may hold the only copy of content. Copy what it holds, or repair the Store first.",
                ));
            }
            use layrs_client_core::native_scm::VfsHostCommand;
            let mut value = host_request(cli, project, room, VfsHostCommand::CaptureVerifying {})?;
            // The host lists what `.layrsignore` kept out of its capture (its
            // own metadata-only walk; no file is opened or hydrated). A host
            // started by an older layrs does not: it is stopped (its work
            // stays in the folder) and the capture asked of a new one.
            if value.get("ignored").is_none() {
                host_request(cli, project, room, VfsHostCommand::Stop {})?;
                value = host_request(cli, project, room, VfsHostCommand::CaptureVerifying {})?;
            }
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
            Ok((step, None, ignored))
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
                workspace.capture_before_deletion_in(reason, session, state)
            }
            .map_err(error)?;
            // What the capture kept out is listed by the drop, once the
            // folder is set aside.
            Ok((own_base_step(&workspace)?, Some(identity), Vec::new()))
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
