//! The conflicts of a Layer: listed, compared and resolved as whole files.
use super::*;
use crate::{input::read_bounded, render::quoted};
use layrs_client_core::native_scm::{
    ConflictReplacement, NativeClientError, NativeResolutionPreview,
};
use layrs_core::scm::{ConflictId, LayerId, ObjectId};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Write,
};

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
    let documents = conflicts.iter().map(|conflict| &conflict["document"]);
    let names = workspace.conflict_side_names(&id, documents);
    Ok(json!({
        "layerId": id,
        "layer": state.layer_label(&id),
        "conflicts": conflicts,
        "sideNames": names.map_err(error)?,
    }))
}

/// The merged text of a file, with its open blocks between markers: in the new
/// file `output` when there is one.
pub(super) fn merged_text(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: &str,
    output: Option<&Path>,
) -> Result<Value, CliError> {
    let layer = layer_named(workspace, layer)?;
    let conflict = ConflictId::parse(conflict).map_err(error)?;
    let mut data = workspace.conflict_text(&layer, &conflict).map_err(error)?;
    if let Some(output) = output {
        let text = data["text"].take();
        let text = text.as_str().unwrap_or("").as_bytes();
        save(workspace, output, |file| Ok(file.write_all(text)?))?;
        data["output"] = json!(output);
    }
    Ok(data)
}

/// Makes the new file `output` of what `write` puts in it, or none.
fn save(
    workspace: &NativeWorkspace,
    output: &Path,
    write: impl FnOnce(&mut File) -> Result<(), NativeClientError>,
) -> Result<(), CliError> {
    let failed = |cause: NativeClientError| {
        CliError::runtime(format!("write {}: {cause}", output.display()))
    };
    let folder = output.parent().filter(|folder| *folder != Path::new(""));
    let folder = folder.unwrap_or(Path::new(".")).canonicalize();
    let folder = folder.map_err(|cause| failed(cause.into()))?;
    let own = workspace.checkout_root().map_err(error)?.canonicalize();
    if folder.starts_with(own.map_err(error)?) {
        return Err(CliError::usage(
            "give a FILE outside of this folder, where it would stop the resolution",
        ));
    }
    let mut file = File::create_new(output).map_err(|cause| failed(cause.into()))?;
    let written = write(&mut file);
    if written.is_err() {
        drop(file);
        let _ = std::fs::remove_file(output);
    }
    written.map_err(failed)
}

/// One version of a conflict, in the new file `output` when there is one, or its
/// difference from the version `against`.
pub(super) fn variant(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: &str,
    term: &str,
    against: Option<&str>,
    output: Option<&Path>,
) -> Result<Value, CliError> {
    let layer = layer_named(workspace, layer)?;
    let conflict = ConflictId::parse(conflict).map_err(error)?;
    let term = ObjectId::parse(term).map_err(error)?;
    if let Some(output) = output {
        save(workspace, output, |file| {
            workspace.write_conflict_file(&layer, &conflict, &term, file)
        })?;
        return Ok(json!({"conflictId":conflict, "termId":term, "output":output}));
    }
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
    executable: Option<bool>,
    preview: bool,
) -> Result<Value, CliError> {
    // What a merge can write, once encoded and with room for the folders of the file.
    let bytes = read_bounded(file, 188 * 1024 * 1024, "replacement exceeds 188 MiB")?;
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
            let conflicts: Vec<_> = conflicts.collect();
            if conflicts.is_empty() {
                return Some("None.".into());
            }
            let mut lines: Vec<_> = (conflicts.iter())
                .map(|conflict| listed(conflict, &data["sideNames"]))
                .collect();
            let layer = quoted(&text(&data["layer"]));
            let has_blocks = |conflict: &&Value| count(&conflict["document"]["blocks"]) > 0;
            if conflicts.iter().any(has_blocks) {
                lines.push(format!(
                    "The rest of a file with blocks is merged.\n\
                     Keep a version of a block with `layrs resolve-block CONFLICT_ID BLOCK_ID --term TERM_ID --layer {layer}`.\n\
                     Or edit the merged text, in a FILE outside of this folder: `layrs conflict-variant CONFLICT_ID --output FILE --layer {layer}`, then `layrs resolve-file CONFLICT_ID FILE --layer {layer}`."
                ));
            }
            let is_whole = |conflict: &&Value| {
                let kind = conflict["document"]["kind"].as_str();
                matches!(kind, Some("binary" | "content")) && !has_blocks(conflict)
            };
            if conflicts.iter().any(is_whole) {
                let reason = "A file without blocks is in conflict as a whole: it is not a UTF-8 text, it is too large, more than two sides changed it, they do not agree whether it is executable, or a merge would drop what one of them chose.";
                lines.push(format!(
                    "{reason}\n\
                     Each version is the one of its side alone: to keep one drops what the others changed in the file. See it with `layrs conflict-variant CONFLICT_ID TERM_ID --against OTHER_TERM_ID --layer {layer}`."
                ));
            }
            lines.push(format!(
                "Keep a version of a whole file or folder with `layrs resolve-term CONFLICT_ID TERM_ID --layer {layer}`."
            ));
            let paths = |conflict: &&Value| count(&conflict["document"]["placements"]);
            let takes_file = |conflict: &&Value| {
                let sides = conflict["document"]["sides"].as_array();
                let mut sides = sides.into_iter().flatten();
                let is_file = |side: &Value| side["values"][0]["value"]["kind"] == "file";
                paths(conflict) == 1 && sides.any(is_file)
            };
            if conflicts.iter().any(takes_file) {
                let moved = conflicts.iter().any(|conflict| paths(conflict) > 1);
                let but = if moved { ", unless it was moved," } else { "" };
                lines.push(format!(
                    "Or give the file to keep{but} with `layrs resolve-file CONFLICT_ID FILE --layer {layer}`; `layrs conflict-variant CONFLICT_ID TERM_ID --output FILE --layer {layer}` writes a version of it to a new FILE outside of this folder."
                ));
            }
            return Some(lines.join("\n"));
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

/// A conflict, its versions and its open blocks in the order of the text, with
/// the ids that `resolve-term` and `resolve-block` take.
fn listed(conflict: &Value, names: &Value) -> String {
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
    let mut bases = document["bases"].as_array().into_iter().flatten();
    let has_file = |base: &Value| base["values"][0]["value"]["kind"] != "absent";
    let was_there = paths.len() == 1 && bases.any(has_file);
    for terms in ["bases", "sides"] {
        for term in document[terms].as_array().into_iter().flatten() {
            let values = || term["values"].as_array().into_iter().flatten();
            let absent = values().filter(|value| value["value"]["kind"] == "absent");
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
                // The file of a conflict on more paths may have moved.
                let is_deleted = was_there && terms == "sides";
                let verb = if is_deleted { "deleted" } else { "without" };
                output.push_str(&format!("  {verb} {}", absent.join(", ")));
            }
            let mut values = values();
            if values.clone().any(|value| value["value"]["kind"] == "tree") {
                output.push_str("  a folder");
            }
            if values.any(|value| value["value"]["executable"] == true) {
                output.push_str("  executable");
            }
            let name = term["termId"].as_str().map(|id| &names[id]);
            if let Some(name) = name.and_then(Value::as_str) {
                output.push_str(&format!("  ({name})"));
            }
        }
    }
    let blocks = document["blocks"].as_array().into_iter().flatten();
    let open = blocks.filter(|block| block["resolution"].is_null());
    let open: BTreeSet<_> = open.filter_map(|block| block["blockId"].as_str()).collect();
    let segments = document["segments"].as_array().into_iter().flatten();
    for block in segments.filter_map(|segment| segment["blockId"].as_str()) {
        if open.contains(block) {
            output.push_str(&format!("\n  block  {block}"));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_is_asked_for_where_a_version_is_one() {
        let side = |kind: &str| json!({"termId": kind, "values": [{"value": {"kind": kind}}]});
        for (kind, is_asked) in [("tree", false), ("symlink", false), ("file", true)] {
            let sides = [side("tree"), side(kind), side("absent")];
            let placements = [json!({"path": "path"})];
            let document = json!({"sides": sides, "placements": placements});
            let data = json!({"conflicts": [{"document": document}], "layer": "main"});
            let text = render(&CliCommand::Conflicts { layer: None }, &data).unwrap();
            assert!(text.contains("resolve-term"), "{text}");
            assert_eq!(text.contains("resolve-file"), is_asked, "{text}");
        }
    }
}
