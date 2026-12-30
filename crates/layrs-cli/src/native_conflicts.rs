//! The conflicts of a Layer: listed, compared and resolved as whole files.
use super::*;
use crate::{input::read_bounded, render::quoted};
use layrs_client_core::native_scm::{ConflictReplacement, NativeResolutionPreview};
use layrs_core::scm::{ConflictId, LayerId, ObjectId};
use std::collections::BTreeMap;

fn layer_named(workspace: &NativeWorkspace, name: &str) -> Result<LayerId, CliError> {
    workspace.layer_named(name).map_err(error)
}

/// The conflicts of `layer`, or of the active one.
pub(super) fn list(workspace: &NativeWorkspace, layer: Option<&str>) -> Result<Value, CliError> {
    let state = workspace.state().map_err(error)?;
    let id = match layer {
        Some(name) => NativeWorkspace::layer_named_in(&state, name).map_err(error)?,
        None => {
            let own = state.view.worktree(workspace.worktree_id());
            own.and_then(|own| own.active_layer_id().cloned())
                .ok_or_else(|| CliError::runtime("No active Layer"))?
        }
    };
    let conflicts = workspace.layer_conflicts(&id).map_err(error)?;
    Ok(json!({"layerId":id,"layer":state.layer_label(&id),"conflicts":conflicts}))
}

/// One version of a conflict, or its difference from the version `against`.
pub(super) fn variant(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: &str,
    term: &str,
    against: Option<&str>,
) -> Result<Value, CliError> {
    let layer = layer_named(workspace, layer)?;
    let conflict = ConflictId::parse(conflict).map_err(error)?;
    let term = ObjectId::parse(term).map_err(error)?;
    match against {
        Some(before) => {
            let before = ObjectId::parse(before).map_err(error)?;
            workspace.compare_conflict_variants(&layer, &conflict, &before, &term)
        }
        None => workspace.conflict_variant(&layer, &conflict, &term),
    }
    .map_err(error)
}

pub(super) fn resolve_term(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: &str,
    term: &str,
    preview: bool,
) -> Result<Value, CliError> {
    let choices = BTreeMap::from([(
        ConflictId::parse(conflict).map_err(error)?,
        ObjectId::parse(term).map_err(error)?,
    )]);
    let layer = layer_named(workspace, layer)?;
    let plan = workspace.preview_conflict_resolution(&layer, &choices, Default::default());
    resolved(workspace, &plan.map_err(error)?, preview)
}

pub(super) fn resolve_file(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: &str,
    file: &Path,
    executable: bool,
    preview: bool,
) -> Result<Value, CliError> {
    let bytes = read_bounded(file, 64 * 1024 * 1024, "replacement exceeds 64 MiB")?;
    let choices = BTreeMap::from([(
        ConflictId::parse(conflict).map_err(error)?,
        ConflictReplacement { bytes, executable },
    )]);
    let layer = layer_named(workspace, layer)?;
    let plan = workspace.preview_conflict_replacements(&layer, &choices, Default::default());
    resolved(workspace, &plan.map_err(error)?, preview)
}

/// Shows a resolution, or accepts it.
fn resolved(
    workspace: &NativeWorkspace,
    plan: &NativeResolutionPreview,
    preview: bool,
) -> Result<Value, CliError> {
    if preview {
        workspace.check_resolution(plan).map_err(error)?;
        let bundle = plan.bundle();
        return Ok(json!({"resultStep":bundle.step,"conflicts":bundle.open_conflicts()}));
    }
    accept(workspace, plan)
}

pub(super) fn accept(
    workspace: &NativeWorkspace,
    plan: &NativeResolutionPreview,
) -> Result<Value, CliError> {
    let accepted = workspace.accept_conflict_resolution(plan).map_err(error)?;
    Ok(json!({"resolution":accepted,"layer":plan.target_label()}))
}

/// What a command that may leave or show conflicts says.
pub(super) fn render(command: &CliCommand, data: &Value) -> Option<String> {
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    let count = |conflicts: &Value| conflicts.as_array().map_or(0, Vec::len) as u64;
    let proposed = |step: &str| {
        let conflicts = count(&data["conflicts"]);
        format!("Proposed Step: {step}\n{conflicts} conflict(s).")
    };
    let (step, conflicts) = match command {
        CliCommand::Conflicts { .. } => {
            let conflicts = data["conflicts"].as_array().into_iter().flatten();
            let conflicts: Vec<_> = conflicts.map(listed).collect();
            return Some(if conflicts.is_empty() {
                "None.".into()
            } else {
                format!(
                    "{}\nKeep a version with `layrs resolve-term CONFLICT_ID TERM_ID --layer {}`.",
                    conflicts.join("\n"),
                    quoted(&text(&data["layer"]))
                )
            });
        }
        CliCommand::ResolveTerm { preview: true, .. }
        | CliCommand::ResolveFile { preview: true, .. } => {
            return Some(proposed(&text(&data["resultStep"]["stepId"])));
        }
        CliCommand::ResolveBlock { preview: true, .. } => {
            let step = text(&data["expectedStep"]);
            return Some(format!(
                "{}\nApply guards: --expected-operation {} --expected-step {step}",
                proposed(&step),
                text(&data["expectedOperation"])
            ));
        }
        CliCommand::ResolveTerm { .. }
        | CliCommand::ResolveFile { .. }
        | CliCommand::ResolveBlock { .. } => {
            let resolution = &data["resolution"];
            (&resolution["stepId"], count(&resolution["conflictIds"]))
        }
        CliCommand::Rewrite { .. } => {
            let conflicts = data["rewrite"]["conflictCount"].as_u64();
            (&data["stepId"], conflicts.unwrap_or(0))
        }
        _ => return None,
    };
    let step = text(step);
    if conflicts == 0 {
        return Some(format!("Done. {step}"));
    }
    let layer = data["layer"].as_str();
    let layer = layer.map_or_else(String::new, |layer| format!(" --layer {}", quoted(layer)));
    Some(format!(
        "{conflicts} conflict(s) in Step {step}. The files stay as they were until the last one is resolved: see them with `layrs weave conflicts{layer}`, or go back with `layrs undo`."
    ))
}

/// A conflict and its versions, with the ids that `resolve-term` takes.
fn listed(conflict: &Value) -> String {
    let document = &conflict["document"];
    let places = || document["placements"].as_array().into_iter().flatten();
    let paths = places().filter_map(|place| place["path"].as_str());
    let mut paths: Vec<_> = paths.collect();
    paths.sort_unstable();
    let mut output = format!(
        "{}  {}",
        paths.join(", "),
        conflict["conflictId"].as_str().unwrap_or("")
    );
    for terms in ["bases", "sides"] {
        for term in document[terms].as_array().into_iter().flatten() {
            let values = term["values"].as_array().into_iter().flatten();
            let absent = values.filter(|value| value["value"]["kind"] == "absent");
            let absent = absent.filter_map(|value| {
                let place = places().find(|place| place["placementId"] == value["placementId"]);
                place?["path"].as_str()
            });
            let mut absent: Vec<_> = absent.collect();
            absent.sort_unstable();
            output.push_str(&format!(
                "\n  {}  {}  from Step {}",
                term["termKind"].as_str().unwrap_or(""),
                term["termId"].as_str().unwrap_or(""),
                term["provenance"]["stepId"].as_str().unwrap_or("")
            ));
            if !absent.is_empty() {
                output.push_str(&format!("  without {}", absent.join(", ")));
            }
        }
    }
    output
}
