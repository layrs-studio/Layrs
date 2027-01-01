use crate::{
    args::{Cli, CliCommand, usage_of},
    error::{CliError, error, not_found},
    input::{absolute, optional},
    render::{Rendered, divergent},
};
use layrs_client_core::native_scm::{
    CapturePlan, LocalIdentity, NativeClientError, NativeFileChange, NativeWorkspace,
    OperationHistoryFilter, ProjectionAction, WorkspaceAction, WorkspaceState, diagnose_checkout,
    execute_projection, execute_workspace,
};
use layrs_core::scm::{ActorId, CaptureReason, DeviceId, MarkerId, OperationId, StepId, Timestamp};
use layrs_store_local::projection::{ProjectionStore, RecoveryBinding};
use layrs_store_local::scm_v1::NativeStoreOpen;
use serde_json::{Value, json};
use std::path::Path;
#[path = "native_blocks.rs"]
mod blocks;
#[path = "native_conflicts.rs"]
mod conflicts;
#[path = "native_git.rs"]
mod git;
#[path = "native_maintenance.rs"]
mod maintenance;
#[path = "native_preview.rs"]
mod preview_output;
#[path = "native_worktree.rs"]
mod worktree;

/// The session a Workspace was discovered in, with the state it read.
type Opening = Option<(NativeStoreOpen, WorkspaceState)>;

pub fn run(cli: &Cli) -> Result<Rendered, CliError> {
    match &cli.command {
        CliCommand::Help { topic } => {
            let human = usage_of(topic).ok_or_else(|| {
                let name = topic.join(" ");
                CliError::usage(format!("unknown command `{name}`: `layrs help` lists them"))
            })?;
            let data = json!({ "usage": human });
            Ok(Rendered { human, data })
        }
        CliCommand::Offline(command) => crate::native_offline::run(cli, command),
        CliCommand::Vfs(command) => crate::native_vfs::run(cli, command),
        CliCommand::Room(command) => crate::native_room::run(cli, command),
        CliCommand::Weave(asked) => crate::native_weave::run(cli, asked),
        CliCommand::Partial { args } => partial_command(cli, args),
        CliCommand::Remote { args } => crate::native_remote::run(cli, args),
        CliCommand::GitScanCache {
            source,
            output,
            timeout_seconds,
            references,
        } => git::cache_scan(source, output, references, *timeout_seconds),
        CliCommand::GitImport {
            source,
            dry_run: true,
            timeout_seconds,
            references,
        } => git::scan(source, references, *timeout_seconds)
            .map(|plan| git::dry_run(&plan, "commits")),
        CliCommand::GitImportCache {
            checkpoint,
            digest,
            dry_run: true,
            timeout_seconds,
        } => git::resume(checkpoint, digest, *timeout_seconds)
            .map(|plan| git::dry_run(&plan, "cached commits")),
        command => run_in_folder(cli, &cli.root()?, command),
    }
}

fn run_in_folder(cli: &Cli, root: &Path, command: &CliCommand) -> Result<Rendered, CliError> {
    if let CliCommand::Init { name, path } = command {
        let path = path.as_deref().map(absolute).transpose()?;
        return init(path.as_deref().unwrap_or(root), name);
    }
    crate::native_vfs::refuse_ordinary_workspace(root)?;
    match command {
        CliCommand::Doctor => return doctor(root),
        CliCommand::Worktree(command) => return worktree::run(cli, root, command),
        // Maintenance must run before opening a Store fenced by an interrupted
        // compaction.
        CliCommand::Compact { resume } => return maintenance::compact(root, *resume),
        _ => {}
    }
    let (workspace, opening) = discover(&cli.start(root), command).map_err(not_found)?;
    run_in_workspace(&workspace, opening, command)
}

fn init(root: &Path, name: &str) -> Result<Rendered, CliError> {
    crate::native_vfs::refuse_ordinary_workspace(root)?;
    let workspace = NativeWorkspace::initialize(root, name).map_err(error)?;
    let state = workspace.state().map_err(error)?;
    Ok(Rendered {
        human: format!(
            "Initialized {} at {}",
            state.space.name(),
            state.worktree.checkout_root()
        ),
        data: json!({"spaceId":state.space.id(),"worktreeId":state.worktree.id(),"path":state.worktree.checkout_root(),"state":state}),
    })
}

fn doctor(root: &Path) -> Result<Rendered, CliError> {
    let data = diagnose_checkout(root).map_err(error)?;
    let mut human = format!(
        "Integrity: {}. {} objects, {} rows checked.",
        if data["clean"] == true && data["complete"] == true {
            "clean"
        } else {
            "needs attention"
        },
        data["checkedObjects"],
        data["checkedRows"]
    );
    let findings = data["findings"].as_array();
    if let Some(findings) = findings.filter(|findings| !findings.is_empty()) {
        human.push('\n');
        human.push_str(&serde_json::to_string_pretty(findings).map_err(error)?);
    }
    Ok(Rendered { human, data })
}

/// Shared discovery validates both a primary Store and a secondary file
/// locator, including its registered root and filesystem identity.
///
/// `status` is read-only: it continues in the session discovery opened, and so
/// do the reads a `step` makes before reading the folder (it releases the
/// session before its scan and its write), and every query, whose Workspace
/// holds that session. Any other command releases it at once (it may write).
fn discover(
    root: &Path,
    command: &CliCommand,
) -> Result<(NativeWorkspace, Opening), NativeClientError> {
    // A `step` reads its base projection first: its Store's catalog loads
    // while the Workspace is discovered.
    if matches!(command, CliCommand::Step { .. }) {
        layrs_store_local::scm_v1::request_catalog_warmup();
    }
    let _span = layrs_store_local::perf::span("cli.discover");
    let (workspace, store, state) = NativeWorkspace::discover_session(root)?;
    let opening = match command {
        CliCommand::Status { .. } | CliCommand::Step { full: false } => Some((store, state)),
        CliCommand::Timeline { .. }
        | CliCommand::Layers
        | CliCommand::Markers
        | CliCommand::Releases
        | CliCommand::History { .. }
        | CliCommand::OperationHistory { .. }
        | CliCommand::LocalIdentity { actor: None, .. }
        | CliCommand::Diff { .. }
        | CliCommand::Rewrite { preview: true, .. } => {
            workspace.adopt_session(store);
            None
        }
        _ => None,
    };
    Ok((workspace, opening))
}

fn run_in_workspace(
    workspace: &NativeWorkspace,
    opening: Opening,
    command: &CliCommand,
) -> Result<Rendered, CliError> {
    match command {
        CliCommand::Maintenance => return maintenance::maintain(workspace.store_root()),
        CliCommand::Diff {
            step_id,
            stat,
            name_only,
            window,
            ..
        } => {
            let changes = match step_id {
                Some(id) => {
                    let step = workspace.resolve_step_name(id).map_err(error)?.step_id;
                    workspace.step_diff(&step, None)
                }
                None => workspace.working_diff(),
            }
            .map_err(error)?;
            let lines = window.as_ref().map_or((0, usize::MAX), |window| {
                (window.start as usize, window.limit as usize)
            });
            return Ok(Rendered {
                human: diff_text(&changes, *name_only, (!stat).then_some(lines)),
                data: json!({"changes":changes}),
            });
        }
        _ => {}
    }
    let data = execute(workspace, opening, command)?;
    Ok(Rendered {
        human: human_output(command, &data),
        data,
    })
}

/// The changed files, with the `lines` (the first, how many) of each text diff
/// asked for.
fn diff_text(
    changes: &[NativeFileChange],
    name_only: bool,
    lines: Option<(usize, usize)>,
) -> String {
    let bytes = |length: Option<usize>| length.map_or("absent".into(), |n| n.to_string());
    let mut human = String::new();
    for change in changes {
        if name_only {
            human.push_str(&format!("{}\n", change.path));
            continue;
        }
        human.push_str(&format!(
            "{} {} ({} → {} bytes)\n",
            change.status,
            change.path,
            bytes(change.before_bytes),
            bytes(change.after_bytes)
        ));
        let Some((start, limit)) = lines else {
            continue;
        };
        if let Some(diff) = &change.text_diff {
            for line in diff.iter().skip(start).take(limit) {
                human.push_str(match line.op {
                    "insert" => "+",
                    "delete" => "-",
                    _ => " ",
                });
                human.push_str(&line.text);
                if !line.text.ends_with('\n') {
                    human.push_str("\n\\ No newline at end of file\n");
                }
            }
        } else if change.binary {
            human.push_str("Binary content changed\n");
        } else if change.text_omitted {
            human.push_str("Text preview exceeds display limits\n");
        }
    }
    if human.is_empty() {
        human = "No changes.".into();
    }
    human
}

/// What the command did or read, as `--json` shows it.
fn execute(
    workspace: &NativeWorkspace,
    opening: Opening,
    command: &CliCommand,
) -> Result<Value, CliError> {
    Ok(match command {
        CliCommand::ResolveBlock { .. } => blocks::execute(workspace, command)?,
        CliCommand::ResolveTerm {
            layer,
            conflict,
            term,
            preview,
        } => conflicts::resolve_term(workspace, layer, conflict, term, *preview)?,
        CliCommand::ResolveFile {
            layer,
            conflict,
            file,
            executable,
            preview,
        } => conflicts::resolve_file(workspace, layer, conflict, file, *executable, *preview)?,
        CliCommand::ConflictVariant {
            layer,
            conflict,
            term: None,
            output,
            ..
        } => conflicts::merged_text(workspace, layer, conflict, output.as_deref())?,
        CliCommand::ConflictVariant {
            layer,
            conflict,
            term: Some(term),
            against,
            output,
        } => conflicts::variant(
            workspace,
            layer,
            conflict,
            term,
            against.as_deref(),
            output.as_deref(),
        )?,
        CliCommand::Conflicts { layer } => conflicts::list(workspace, layer.as_deref())?,
        CliCommand::OperationHistory {
            search,
            actor,
            since,
            until,
            cursor,
            limit,
        } => {
            let filter = history_filter(actor, since, until)?;
            let cursor = optional(cursor, serde_json::from_str)?;
            let page =
                workspace.operation_history(cursor.as_ref(), *limit as usize, search, &filter);
            json!(page.map_err(error)?)
        }
        CliCommand::LocalIdentity {
            actor,
            device,
            name,
        } => {
            let identity = match actor {
                Some(actor) => Some(workspace.configure_identity(LocalIdentity {
                    actor_id: ActorId::parse(actor).map_err(error)?,
                    device_id: optional(device, DeviceId::parse)?,
                    display_name: name.clone(),
                }))
                .transpose(),
                None => workspace.local_identity(),
            };
            json!({"identity": identity.map_err(error)?})
        }
        CliCommand::History {
            selector,
            path,
            actor,
            since,
            until,
            cursor,
            limit,
        } => {
            let filter = history_filter(actor, since, until)?;
            let cursor = optional(cursor, serde_json::from_str)?;
            let page = workspace.step_history(
                selector,
                cursor.as_ref(),
                *limit as usize,
                path.as_deref(),
                &filter,
            );
            json!(page.map_err(error)?)
        }
        CliCommand::Rewrite {
            kind,
            source,
            mainline,
            preview,
        } => rewrite(workspace, kind, source, mainline.as_deref(), *preview)?,
        CliCommand::GitImport {
            source,
            timeout_seconds,
            references,
            ..
        } => git::install(workspace, &git::scan(source, references, *timeout_seconds)?)?,
        CliCommand::GitImportCache {
            checkpoint,
            digest,
            timeout_seconds,
            ..
        } => git::install(
            workspace,
            &git::resume(checkpoint, digest, *timeout_seconds)?,
        )?,
        CliCommand::GitExport {
            destination,
            snapshot,
            resume,
            timeout_seconds,
            references,
        } => {
            let mode = git::export_mode(snapshot.as_deref(), references)?;
            git::export(workspace, destination, mode, *resume, *timeout_seconds)?
        }
        CliCommand::Status { full } => {
            let _span = layrs_store_local::perf::span("cli.status");
            let report = match opening {
                Some((store, state)) => workspace.status_report_in(store, state, !*full),
                None => workspace.status_report(!*full),
            }
            .map_err(error)?;
            let (conflicted, divergent) =
                (report.state.conflicted(), report.state.divergent_layers());
            json!({"dirty":report.dirty,"needsRepair":report.needs_repair,"conflicted":conflicted,"divergentLayers":divergent,"state":report.state})
        }
        CliCommand::Step { full } => {
            let plan = match opening {
                _ if *full => workspace.capture_verifying_all(CaptureReason::ManualSnapshot),
                Some((store, state)) => workspace.capture_in(store, state),
                None => workspace.capture(),
            };
            match plan.map_err(error)? {
                CapturePlan::Unchanged { step_id } => {
                    json!({"status":"unchanged","stepId":step_id})
                }
                CapturePlan::Change(change) => {
                    json!({"status":"captured","stepId":change.step_id()})
                }
            }
        }
        CliCommand::Timeline { limit } => {
            let limit = limit.unwrap_or(100) as usize;
            json!({"operations":workspace.operations(limit).map_err(error)?})
        }
        CliCommand::Layers => json!({"layers":workspace.state().map_err(error)?.layers}),
        CliCommand::LayerCreate { name } => {
            json!({"layer":workspace.create_layer(name).map_err(error)?})
        }
        CliCommand::LayerUse { name_or_id } => {
            json!({"stepId":workspace.switch_layer(name_or_id).map_err(error)?})
        }
        CliCommand::Restore {
            step,
            path,
            preview,
            expected,
        } => {
            let target = workspace.resolve_step_name(step).map_err(error)?.step_id;
            let path = path.as_deref();
            if *preview {
                json!({"preview":workspace.preview_restore_step(&target,path).map_err(error)?})
            } else {
                let restored = match expected {
                    Some(expected) => {
                        let guard = serde_json::from_str(expectation(expected)?).map_err(error)?;
                        workspace.restore_step_guarded(&target, path, &guard)
                    }
                    None => workspace.restore_step(&target, path),
                };
                json!(restored.map_err(error)?)
            }
        }
        CliCommand::RestoreView {
            operation,
            preview,
            expected,
        } => restore_view(workspace, operation, *preview, expected.as_deref())?,
        CliCommand::Undo => json!(workspace.undo().map_err(error)?),
        CliCommand::Redo { operation } => {
            let id = optional(operation, OperationId::parse)?;
            json!(workspace.redo(id.as_ref()).map_err(error)?)
        }
        CliCommand::Recover => json!({"recovered":workspace.recover().map_err(error)?}),
        CliCommand::Markers => json!({"markers":workspace.markers().map_err(error)?}),
        CliCommand::MarkerShow { id } => {
            let id = MarkerId::parse(id).map_err(error)?;
            json!({"marker":workspace.show_marker(&id).map_err(error)?})
        }
        CliCommand::MarkerCreate { name } => {
            json!({"marker":workspace.create_marker(name,"").map_err(error)?})
        }
        CliCommand::MarkerHide { id } => {
            workspace
                .hide_marker(&MarkerId::parse(id).map_err(error)?)
                .map_err(error)?;
            json!({"hidden":id})
        }
        CliCommand::Releases => json!({"releases":workspace.releases().map_err(error)?}),
        CliCommand::ReleaseCreate { version } => {
            json!({"release":workspace.create_release(version,"").map_err(error)?})
        }
        CliCommand::Help { .. }
        | CliCommand::Offline(_)
        | CliCommand::Vfs(_)
        | CliCommand::Room(_)
        | CliCommand::Weave(_)
        | CliCommand::Partial { .. }
        | CliCommand::Remote { .. }
        | CliCommand::GitScanCache { .. }
        | CliCommand::Init { .. }
        | CliCommand::Doctor
        | CliCommand::Worktree(_)
        | CliCommand::Compact { .. }
        | CliCommand::Maintenance
        | CliCommand::Diff { .. } => unreachable!("answered before it reaches here"),
    })
}

fn rewrite(
    workspace: &NativeWorkspace,
    kind: &str,
    source: &str,
    mainline: Option<&str>,
    preview: bool,
) -> Result<Value, CliError> {
    let step = |name| {
        workspace
            .resolve_step_name(name)
            .map(|found| found.step_id)
            .map_err(error)
    };
    let source = step(source)?;
    let mainline = mainline.map(step).transpose()?;
    let plan = || match kind {
        "replay" if preview => workspace.preview_replay(&source, mainline.as_ref()),
        "revert" if preview => workspace.preview_revert(&source, mainline.as_ref()),
        "squash" if preview => workspace.preview_squash(&source),
        "replay" => workspace.prepare_replay(&source, mainline.as_ref()),
        "revert" => workspace.prepare_revert(&source, mainline.as_ref()),
        "squash" => workspace.prepare_squash(&source),
        _ => unreachable!(),
    };
    if preview {
        let plan = plan().map_err(error)?;
        return Ok(json!({"preview":plan.summary(),"conflicts":plan.conflicts()}));
    }
    let (plan, step) = workspace.rewrite(plan).map_err(error)?;
    Ok(json!({"stepId":step,"rewrite":plan.summary()}))
}

fn restore_view(
    workspace: &NativeWorkspace,
    operation: &str,
    preview: bool,
    expected: Option<&str>,
) -> Result<Value, CliError> {
    let target = OperationId::parse(operation).map_err(error)?;
    if preview {
        let state = workspace.state().map_err(error)?;
        let action = WorkspaceAction::PreviewView { operation: target };
        let view = execute_workspace(state.worktree.checkout_root(), action).map_err(error)?;
        return Ok(json!({ "preview": view }));
    }
    let restored = match expected {
        Some(expected) => {
            let guard = serde_json::from_str(expectation(expected)?).map_err(error)?;
            workspace.restore_operation_guarded(&target, &guard)
        }
        None => workspace.restore_operation(&target),
    };
    Ok(json!(restored.map_err(error)?))
}

/// The state a restore must still find, as its preview printed it.
fn expectation(text: &str) -> Result<&str, CliError> {
    if text.len() > 4096 {
        return Err(CliError::usage("restore expectation exceeds 4096 bytes"));
    }
    Ok(text)
}

fn history_filter(
    actor: &Option<String>,
    since: &Option<String>,
    until: &Option<String>,
) -> Result<OperationHistoryFilter, CliError> {
    Ok(OperationHistoryFilter {
        actor: optional(actor, ActorId::parse)?,
        since: optional(since, Timestamp::parse)?,
        until: optional(until, Timestamp::parse)?,
    })
}

type Recovery = fn(RecoveryBinding) -> ProjectionAction;

/// The recoveries of an interrupted partial checkout, by command name.
const PARTIAL_RECOVERIES: [(&str, Recovery); 5] = [
    ("resume-installation", |expected| {
        ProjectionAction::ResumeInstallation { expected }
    }),
    ("resume-namespace", |expected| {
        ProjectionAction::ResumeNamespace { expected }
    }),
    ("resume-refresh", |expected| {
        ProjectionAction::ResumeRefresh { expected }
    }),
    ("resume-restore", |expected| {
        ProjectionAction::ResumeRestore { expected }
    }),
    ("resume-rebase", |expected| ProjectionAction::ResumeRebase {
        expected,
    }),
];

fn partial_usage() -> CliError {
    let recoveries = PARTIAL_RECOVERIES.map(|(name, _)| name).join(" | ");
    CliError::usage(format!(
        "partial status | fsck | history [BEFORE_SEQUENCE] | capture EXPECTED_GENERATION | rebase-draft | offline ... | {recoveries}"
    ))
}

fn partial_command(cli: &Cli, args: &[String]) -> Result<Rendered, CliError> {
    let root = cli.root()?;
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let action = match args.as_slice() {
        ["status"] => ProjectionAction::Status,
        ["fsck"] => ProjectionAction::Fsck,
        ["history"] => ProjectionAction::History {
            before: None,
            limit: 20,
        },
        ["history", before] => ProjectionAction::History {
            before: Some(
                before
                    .parse()
                    .map_err(|_| CliError::usage("invalid capture history cursor"))?,
            ),
            limit: 20,
        },
        ["capture", generation] => ProjectionAction::Capture {
            expected_generation: generation
                .parse()
                .map_err(|_| CliError::usage("invalid projection generation"))?,
        },
        ["rebase-draft"] => ProjectionAction::RebaseDraft,
        [name] => {
            let (_, recovery) = PARTIAL_RECOVERIES
                .iter()
                .find(|(known, _)| known == name)
                .ok_or_else(partial_usage)?;
            // Only explicit recovery commands inspect this binding. No normal
            // opener may settle or recover the checkout before the shared
            // action receives it.
            recovery(
                ProjectionStore::inspect_recovery(&root)
                    .map_err(error)?
                    .binding,
            )
        }
        _ => return Err(partial_usage()),
    };
    let data = execute_projection(root, action).map_err(error)?;
    Ok(Rendered {
        human: serde_json::to_string_pretty(&data).map_err(error)?,
        data,
    })
}

fn human_output(command: &CliCommand, data: &serde_json::Value) -> String {
    if let Some(output) =
        preview_output::render(command, data).or_else(|| conflicts::render(command, data))
    {
        return output;
    }
    match command {
        CliCommand::OperationHistory { .. } => {
            let mut output = rows(data, "operations", &["summary", "operationId"]);
            if !data["next"].is_null() {
                output.push_str(&format!("\nNext cursor: {}", data["next"]));
            }
            output
        }
        CliCommand::History { .. } => {
            let mut output = data["steps"]
                .as_array()
                .map(|steps| {
                    steps
                        .iter()
                        .map(|step| {
                            format!(
                                "{}  parents: {}",
                                step["stepId"].as_str().unwrap_or(""),
                                step["parentStepIds"]
                                    .as_array()
                                    .map(|parents| parents
                                        .iter()
                                        .filter_map(|p| p.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", "))
                                    .unwrap_or_default()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            if !data["next"].is_null() {
                output.push_str(&format!("\nNext cursor: {}", data["next"]));
            }
            output
        }
        CliCommand::Status { .. } => format!(
            "{} — {}\n{}",
            data["state"]["space"]["name"].as_str().unwrap_or("Project"),
            if data["needsRepair"] == true {
                "Interrupted write: run layrs recover".into()
            } else if data["conflicted"] == true && data["dirty"] == true {
                "Unresolved conflict, and edits beside it: put them aside, or go back with `layrs undo`, which keeps them".into()
            } else if data["conflicted"] == true {
                "Unresolved conflict: see `layrs weave conflicts`".into()
            } else if data["dirty"] == true {
                "Changes to capture".into()
            } else if let Some(divergent) = divergent(&data["divergentLayers"]) {
                divergent
            } else {
                "Working tree clean".into()
            },
            data["state"]["worktree"]["checkoutRoot"]
                .as_str()
                .unwrap_or("")
        ),
        CliCommand::Step { .. } => format!(
            "{} {}",
            data["status"].as_str().unwrap_or("Captured"),
            data["stepId"].as_str().unwrap_or("")
        ),
        CliCommand::Undo
        | CliCommand::Redo { .. }
        | CliCommand::RestoreView { .. }
        | CliCommand::Restore { .. } => {
            let made = data["operationId"].as_str().or(data["stepId"].as_str());
            let done = format!("Done. {}", made.unwrap_or(""));
            let Some(step) = data["capturedStepId"].as_str() else {
                return done;
            };
            if matches!(command, CliCommand::Undo) {
                format!(
                    "{done}\nOnly the edits of the folder were undone, captured first as Step {step}: `layrs redo` brings them back, and `layrs undo` again undoes the command before them"
                )
            } else {
                format!(
                    "{done}\nThe edits of the folder were captured first, as Step {step}: `layrs undo` brings them back"
                )
            }
        }
        CliCommand::Layers => rows(data, "layers", &["name", "layerId"]),
        CliCommand::LayerCreate { name } => format!("Layer {name} created."),
        CliCommand::MarkerCreate { name } => {
            let id = data["marker"]["markerId"].as_str().unwrap_or("");
            format!("Marker {name} created: {id}")
        }
        CliCommand::Markers => rows(data, "markers", &["name", "markerId", "targetStepId"]),
        CliCommand::Releases => rows(data, "releases", &["version", "targetStepId"]),
        CliCommand::Timeline { .. } => rows(data, "operations", &["summary", "operationId"]),
        CliCommand::Recover => format!("Recovered {} interrupted operation(s).", data["recovered"]),
        CliCommand::ConflictVariant {
            output: Some(file), ..
        } => format!("Wrote {}", file.display()),
        CliCommand::ConflictVariant { term: None, .. } => {
            data["text"].as_str().unwrap_or("").into()
        }
        CliCommand::ConflictVariant { against, .. } => {
            if against.is_none() {
                let other = match data["value"]["kind"].as_str() {
                    Some("file") => {
                        "Not shown: it is no text, or is too long. `--output FILE` writes it as it is."
                    }
                    Some("absent") => "This version has nothing there.",
                    _ => "This version has something else than a file there: `--json` tells what.",
                };
                format!(
                    "{}\n{}\n{}",
                    data["termId"].as_str().unwrap_or(""),
                    data["path"].as_str().unwrap_or(""),
                    data["text"].as_str().unwrap_or(other)
                )
            } else if data["available"] != true {
                "Text comparison unavailable (binary, structural value or size limit). Use --json to inspect exact variant identities.".into()
            } else {
                let mut output = format!(
                    "{} -> {}\n",
                    data["beforeTerm"].as_str().unwrap_or(""),
                    data["afterTerm"].as_str().unwrap_or("")
                );
                for change in data["changes"].as_array().into_iter().flatten() {
                    output.push_str(change["path"].as_str().unwrap_or(""));
                    output.push('\n');
                    if change["textOmitted"] == true {
                        output.push_str("Text diff exceeds preview limits.\n");
                    }
                    if change["executableChanged"] == true {
                        output.push_str("Executable mode changed.\n");
                    }
                    preview_output::push_text_diff(&mut output, change);
                }
                output
            }
        }
        _ => match data["operationId"].as_str().or(data["stepId"].as_str()) {
            Some(id) => format!("Done. {id}"),
            None => "Done.".into(),
        },
    }
}
/// A line for each of `data[key]`, with its `columns`.
fn rows(data: &serde_json::Value, key: &str, columns: &[&str]) -> String {
    let items = data[key].as_array().into_iter().flatten();
    let line = |item: &serde_json::Value| {
        let cells = columns.iter().map(|key| item[*key].as_str().unwrap_or(""));
        cells.collect::<Vec<_>>().join("  ")
    };
    let lines: Vec<_> = items.map(line).collect();
    if lines.is_empty() {
        return "None.".into();
    }
    lines.join("\n")
}
