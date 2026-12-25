//! The conflicts of a Layer: listed, compared and resolved as whole files.
use super::*;
use crate::input::read_bounded;
use layrs_client_core::native_scm::{ConflictReplacement, NativeResolutionPreview};
use layrs_core::scm::{ConflictId, LayerId, ObjectId};
use std::collections::BTreeMap;

fn layer_named(workspace: &NativeWorkspace, name: &str) -> Result<LayerId, CliError> {
    workspace.layer_named(name).map_err(error)
}

pub(super) fn list(workspace: &NativeWorkspace) -> Result<Value, CliError> {
    let state = workspace.state().map_err(error)?;
    let layer = state
        .view
        .worktrees()
        .iter()
        .find(|w| w.worktree_id() == workspace.worktree_id())
        .and_then(|w| w.active_layer_id())
        .ok_or_else(|| CliError::runtime("No active Layer"))?;
    let conflicts = workspace.layer_conflicts(layer).map_err(error)?;
    Ok(json!({"layerId":layer,"conflicts":conflicts}))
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
pub(super) fn resolved(
    workspace: &NativeWorkspace,
    plan: &NativeResolutionPreview,
    preview: bool,
) -> Result<Value, CliError> {
    if preview {
        let bundle = plan.bundle();
        return Ok(json!({"resultStep":bundle.step,"conflicts":bundle.conflicts}));
    }
    let accepted = workspace.accept_conflict_resolution(plan).map_err(error)?;
    Ok(json!({"resolution":accepted}))
}
