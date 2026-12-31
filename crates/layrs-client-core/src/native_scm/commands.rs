//! Serializable local application contract shared by interactive surfaces.
use super::{NativeClientError, NativeResolutionPreview, NativeWorkspace, Result};
use layrs_core::scm::{CaptureReason, ConflictId, MarkerId, ObjectId, OperationId, StepId};
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::NativeScmReader;
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};
#[path = "worktree_commands.rs"]
mod worktrees;

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkspaceAction {
    LocalIdentity,
    ConfigureIdentity {
        identity: super::LocalIdentity,
    },
    Diagnose,
    ConflictBlockVariant {
        layer: String,
        conflict: ConflictId,
        block: ObjectId,
        term: ObjectId,
    },
    PreviewBlockResolution {
        layer: String,
        conflict: ConflictId,
        block: ObjectId,
        choice: super::BlockResolutionChoice,
    },
    ApplyBlockResolution {
        layer: String,
        conflict: ConflictId,
        block: ObjectId,
        choice: super::BlockResolutionChoice,
        expected_operation: OperationId,
        expected_step: StepId,
    },
    ConflictVariant {
        layer: String,
        conflict: ConflictId,
        term: ObjectId,
    },
    CompareConflictVariants {
        layer: String,
        conflict: ConflictId,
        before: ObjectId,
        after: ObjectId,
    },
    PreviewReplacement {
        layer: String,
        conflict: ConflictId,
        text: String,
        executable: bool,
    },
    ApplyReplacement {
        layer: String,
        conflict: ConflictId,
        text: String,
        executable: bool,
        expected_operation: OperationId,
        expected_step: StepId,
    },
    PreviewWeave {
        source: String,
        target: String,
    },
    ApplyWeave {
        source: String,
        target: String,
        expected_operation: OperationId,
        expected_step: StepId,
    },
    Conflicts {
        layer: String,
    },
    PreviewResolution {
        layer: String,
        choices: BTreeMap<ConflictId, ObjectId>,
    },
    ApplyResolution {
        layer: String,
        choices: BTreeMap<ConflictId, ObjectId>,
        expected_operation: OperationId,
        expected_step: StepId,
    },
    Initialize {
        name: String,
    },
    /// With `known`, the answer carries a `digest` of itself; when it equals
    /// `known`, only `{"unchanged":true,"digest":…}` is returned.
    Status {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        known: Option<String>,
    },
    ListWorktrees,
    CreateWorktree {
        path: String,
        layer: String,
        step: String,
    },
    OpenWorktree {
        path: String,
    },
    ResumeWorktreeCreation,
    Capture,
    CaptureAutomatic,
    StepDiff {
        step: StepId,
        parent: Option<StepId>,
    },
    StepHistory {
        selector: String,
        cursor: Option<super::StepHistoryCursor>,
        limit: usize,
        path: Option<String>,
        #[serde(default)]
        filter: super::StepHistoryFilter,
    },
    OperationHistory {
        cursor: Option<super::OperationHistoryCursor>,
        limit: usize,
        search: String,
        #[serde(default)]
        filter: super::OperationHistoryFilter,
    },
    CreateLayer {
        name: String,
    },
    SwitchLayer {
        layer: String,
    },
    Restore {
        step: StepId,
        path: Option<String>,
    },
    RestoreView {
        operation: OperationId,
    },
    ApplyRestore {
        step: StepId,
        path: Option<String>,
        expected: super::RestoreExpectation,
    },
    ApplyView {
        operation: OperationId,
        expected: super::RestoreExpectation,
    },
    Undo,
    Redo {
        operation: Option<OperationId>,
    },
    Recover,
    CreateMarker {
        name: String,
        notes: String,
    },
    HideMarker {
        id: MarkerId,
    },
    ShowMarker {
        id: MarkerId,
    },
    CreateRelease {
        version: String,
        notes: String,
    },
    PreviewRestore {
        step: StepId,
        path: Option<String>,
    },
    PreviewView {
        operation: OperationId,
    },
    PreviewRewrite {
        kind: String,
        source: String,
        mainline: Option<String>,
    },
    ApplyRewrite {
        kind: String,
        source: String,
        mainline: Option<String>,
        expected_operation: OperationId,
        expected_step: StepId,
    },
}

pub fn execute_workspace(root: impl AsRef<Path>, action: WorkspaceAction) -> Result<Value> {
    let workspace = match &action {
        WorkspaceAction::OpenWorktree { path } => {
            return worktrees::describe(&NativeWorkspace::open(path)?);
        }
        WorkspaceAction::ResumeWorktreeCreation => {
            return worktrees::describe(&NativeWorkspace::resume_worktree(&root)?);
        }
        WorkspaceAction::Diagnose => return super::diagnose_checkout(root),
        WorkspaceAction::Initialize { name } => NativeWorkspace::initialize(&root, name)?,
        _ => NativeWorkspace::open(&root)?,
    };
    if let WorkspaceAction::Status { known } = action {
        return status(&workspace, known);
    }
    match run(&workspace, action)? {
        Some(answer) => Ok(answer),
        None => status(&workspace, None),
    }
}

/// Runs `action`. A query has an answer of its own; a change has none, and is
/// answered by the status after it.
fn run(workspace: &NativeWorkspace, action: WorkspaceAction) -> Result<Option<Value>> {
    let layer = |name: &str| workspace.layer_named(name);
    let answer = match action {
        WorkspaceAction::OpenWorktree { .. }
        | WorkspaceAction::ResumeWorktreeCreation
        | WorkspaceAction::Diagnose
        | WorkspaceAction::Status { .. } => unreachable!("handled by `execute_workspace`"),
        WorkspaceAction::Initialize { .. } => return Ok(None),
        WorkspaceAction::ListWorktrees => {
            json!({"worktrees":workspace.list_worktrees()?,"currentWorktreeId":workspace.worktree_id()})
        }
        WorkspaceAction::CreateWorktree { path, layer, step } => {
            let layer = worktrees::resolve_layer(workspace, &layer)?;
            super::rooms::check_no_room_on(&workspace.rooms()?, &layer)?;
            let step = workspace.resolve_step_name(&step)?.step_id;
            worktrees::describe(&workspace.create_worktree(path, &layer, &step)?)?
        }
        WorkspaceAction::LocalIdentity => json!({"identity": workspace.local_identity()?}),
        WorkspaceAction::ConfigureIdentity { identity } => {
            json!({"identity": workspace.configure_identity(identity)?})
        }
        WorkspaceAction::Conflicts { layer: name } => {
            json!({"conflicts":workspace.layer_conflicts(&layer(&name)?)?})
        }
        WorkspaceAction::ConflictVariant {
            layer: name,
            conflict,
            term,
        } => workspace.conflict_variant(&layer(&name)?, &conflict, &term)?,
        WorkspaceAction::ConflictBlockVariant {
            layer: name,
            conflict,
            block,
            term,
        } => workspace.conflict_block_variant(&layer(&name)?, &conflict, &block, &term)?,
        WorkspaceAction::CompareConflictVariants {
            layer: name,
            conflict,
            before,
            after,
        } => workspace.compare_conflict_variants(&layer(&name)?, &conflict, &before, &after)?,
        WorkspaceAction::PreviewBlockResolution {
            layer,
            conflict,
            block,
            choice,
        } => resolution(&workspace.preview_block_resolution(&layer, conflict, block, choice)?),
        WorkspaceAction::ApplyBlockResolution {
            layer,
            conflict,
            block,
            choice,
            expected_operation,
            expected_step,
        } => {
            let resolve = || workspace.preview_block_resolution(&layer, conflict, block, choice);
            return apply_resolution(workspace, &expected_operation, &expected_step, resolve);
        }
        WorkspaceAction::PreviewReplacement {
            layer,
            conflict,
            text,
            executable,
        } => resolution(&replacement(workspace, &layer, conflict, text, executable)?),
        WorkspaceAction::ApplyReplacement {
            layer,
            conflict,
            text,
            executable,
            expected_operation,
            expected_step,
        } => {
            let resolve = || replacement(workspace, &layer, conflict, text, executable);
            return apply_resolution(workspace, &expected_operation, &expected_step, resolve);
        }
        WorkspaceAction::PreviewResolution {
            layer: name,
            choices,
        } => resolution(&workspace.preview_conflict_resolution(
            &layer(&name)?,
            &choices,
            Default::default(),
        )?),
        WorkspaceAction::ApplyResolution {
            layer: name,
            choices,
            expected_operation,
            expected_step,
        } => {
            let resolve = || {
                workspace.preview_conflict_resolution(&layer(&name)?, &choices, Default::default())
            };
            return apply_resolution(workspace, &expected_operation, &expected_step, resolve);
        }
        WorkspaceAction::PreviewWeave { source, target } => {
            let merge = workspace.preview_named_weave(&source, &target)?;
            let plan = merge.plan();
            json!({"expectedOperation":merge.expected_state().operation.id(),"expectedStep":plan.step().id(),"conflicts":plan.open_conflicts(),"sourceHeads":plan.source_heads(),"targetHeads":plan.target_heads()})
        }
        WorkspaceAction::ApplyWeave {
            source,
            target,
            expected_operation,
            expected_step,
        } => {
            unless_stale(workspace.state()?.operation.id() == &expected_operation)?;
            let merge = workspace.preview_named_weave(&source, &target)?;
            unless_stale(
                merge.expected_state().operation.id() == &expected_operation
                    && merge.plan().step().id() == &expected_step,
            )?;
            return changed(workspace.accept_merge(&merge));
        }
        WorkspaceAction::PreviewRewrite {
            kind,
            source,
            mainline,
        } => {
            let plan = prepare_rewrite(workspace, &kind, &source, mainline.as_deref())?;
            json!({"rewrite":plan.summary(),"conflicts":plan.conflicts()})
        }
        WorkspaceAction::ApplyRewrite {
            kind,
            source,
            mainline,
            expected_operation,
            expected_step,
        } => {
            unless_stale(workspace.state()?.operation.id() == &expected_operation)?;
            let plan = prepare_rewrite(workspace, &kind, &source, mainline.as_deref())?;
            let summary = plan.summary();
            unless_stale(
                summary.expected_operation_id == expected_operation
                    && summary.proposed_step.id() == &expected_step,
            )?;
            return changed(workspace.apply_rewrite(&plan));
        }
        WorkspaceAction::StepDiff { step, parent } => {
            json!({"stepId":step,"changes":workspace.step_diff(&step, parent.as_ref())?})
        }
        WorkspaceAction::StepHistory {
            selector,
            cursor,
            limit,
            path,
            filter,
        } => {
            let cursor = cursor.as_ref();
            json!(workspace.step_history(&selector, cursor, limit, path.as_deref(), &filter)?)
        }
        WorkspaceAction::OperationHistory {
            cursor,
            limit,
            search,
            filter,
        } => json!(workspace.operation_history(cursor.as_ref(), limit, &search, &filter)?),
        WorkspaceAction::PreviewRestore { step, path } => {
            json!(workspace.preview_restore_step(&step, path.as_deref())?)
        }
        WorkspaceAction::PreviewView { operation } => preview_view(workspace, &operation)?,
        WorkspaceAction::Capture => return changed(workspace.capture()),
        WorkspaceAction::CaptureAutomatic => {
            return changed(workspace.capture_with_reason(CaptureReason::AutomaticIdle));
        }
        WorkspaceAction::CreateLayer { name } => return changed(workspace.create_layer(&name)),
        WorkspaceAction::SwitchLayer { layer } => return changed(workspace.switch_layer(&layer)),
        WorkspaceAction::Restore { step, path } => {
            return changed(workspace.restore_step(&step, path.as_deref()));
        }
        WorkspaceAction::RestoreView { operation } => {
            return changed(workspace.restore_operation(&operation));
        }
        WorkspaceAction::ApplyRestore {
            step,
            path,
            expected,
        } => return changed(workspace.restore_step_guarded(&step, path.as_deref(), &expected)),
        WorkspaceAction::ApplyView {
            operation,
            expected,
        } => return changed(workspace.restore_operation_guarded(&operation, &expected)),
        WorkspaceAction::Undo => return changed(workspace.undo()),
        WorkspaceAction::Redo { operation } => return changed(workspace.redo(operation.as_ref())),
        WorkspaceAction::Recover => return changed(workspace.recover()),
        WorkspaceAction::CreateMarker { name, notes } => {
            return changed(workspace.create_marker(&name, &notes));
        }
        WorkspaceAction::HideMarker { id } => return changed(workspace.hide_marker(&id)),
        WorkspaceAction::ShowMarker { id } => return changed(workspace.show_marker(&id)),
        WorkspaceAction::CreateRelease { version, notes } => {
            return changed(workspace.create_release(&version, &notes));
        }
    };
    Ok(Some(answer))
}

fn changed<T>(change: Result<T>) -> Result<Option<Value>> {
    change.map(|_| None)
}

fn unless_stale(as_previewed: bool) -> Result<()> {
    if as_previewed {
        Ok(())
    } else {
        Err(NativeClientError::StaleCapture)
    }
}

fn resolution(plan: &NativeResolutionPreview) -> Value {
    json!({"expectedOperation":plan.expected_state().operation.id(),"expectedStep":plan.bundle().step.id(),"conflicts":plan.bundle().open_conflicts()})
}

/// Makes a resolution again and accepts it if it is still the one previewed.
fn apply_resolution(
    workspace: &NativeWorkspace,
    operation: &OperationId,
    step: &StepId,
    resolve: impl FnOnce() -> Result<NativeResolutionPreview>,
) -> Result<Option<Value>> {
    unless_stale(workspace.state()?.operation.id() == operation)?;
    let plan = resolve()?;
    unless_stale(
        plan.expected_state().operation.id() == operation && plan.bundle().step.id() == step,
    )?;
    changed(workspace.accept_conflict_resolution(&plan))
}

fn preview_view(workspace: &NativeWorkspace, operation: &OperationId) -> Result<Value> {
    let state = workspace.state()?;
    let store = workspace.open_store()?;
    let reader = NativeScmReader::new(&store)?;
    let operation = reader
        .get_operation(operation)?
        .ok_or(NativeClientError::Missing("Operation"))?;
    if operation.space_id() != state.space.id() {
        return Err(NativeClientError::InvalidState(
            "Operation belongs to another Space",
        ));
    }
    let view = reader
        .get_repository_view(operation.resulting_view_id())?
        .ok_or(NativeClientError::Missing("View"))?;
    let mut preview = json!(workspace.preview_restore_operation(operation.id())?);
    preview["operationId"] = json!(operation.id());
    preview["layerHeads"] = json!(view.layer_heads());
    preview["markerIds"] = json!(view.marker_ids());
    preview["releaseIds"] = json!(view.release_ids());
    Ok(preview)
}

/// The state of the folder and its history. With `known`, only that nothing
/// changed since the status of that digest, if so.
fn status(workspace: &NativeWorkspace, known: Option<String>) -> Result<Value> {
    let needs_repair = workspace.needs_repair()?;
    let state = workspace.state()?;
    let changed = if needs_repair {
        None
    } else {
        workspace.changed_folder(true)?
    };
    let targets = workspace.undo_targets()?;
    let can_undo = targets.undo.is_some() || (changed.is_some() && !state.conflicted());
    let markers = workspace.markers()?;
    let releases = workspace.releases()?;
    let mut answer = json!({"state":state,"needsRepair":needs_repair,"changes":null,"canUndo":can_undo,"canRedo":targets.redo.is_some(),"markers":markers,"releases":releases});
    let digest = known
        .is_some()
        .then(|| status_digest(&answer, changed.as_ref()))
        .transpose()?;
    if digest.is_some() && digest == known {
        answer = json!({"unchanged":true,"digest":digest});
    } else {
        if let Some(folder) = &changed {
            answer["changes"] = json!(workspace.describe_changes(folder)?);
        } else if !needs_repair {
            answer["changes"] = json!([]);
        }
        if let Some(digest) = digest {
            answer["digest"] = json!(digest);
        }
    }
    if workspace.state()?.operation.id() != state.operation.id() {
        return Err(NativeClientError::StaleCapture);
    }
    Ok(answer)
}

/// Identifies a whole status answer (its state names the Worktree) before the
/// changes are described: their summary decides their description.
fn status_digest(answer: &Value, changed: Option<&super::diff::ChangedFolder>) -> Result<String> {
    let bytes = serde_json::to_vec(&(answer, changed.map(|folder| folder.summary())))
        .map_err(|_| NativeClientError::InvalidState("status serialization failed"))?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

fn replacement(
    workspace: &NativeWorkspace,
    layer: &str,
    conflict: ConflictId,
    text: String,
    executable: bool,
) -> Result<NativeResolutionPreview> {
    if text.len() > 1024 * 1024 {
        return Err(NativeClientError::InvalidState(
            "manual text exceeds 1 MiB; use CLI exact file replacement",
        ));
    }
    let choices = BTreeMap::from([(
        conflict,
        super::ConflictReplacement {
            bytes: text.into_bytes(),
            executable: Some(executable),
        },
    )]);
    workspace.preview_conflict_replacements(
        &workspace.layer_named(layer)?,
        &choices,
        Default::default(),
    )
}

fn prepare_rewrite(
    workspace: &NativeWorkspace,
    kind: &str,
    source: &str,
    mainline: Option<&str>,
) -> Result<super::NativeRewritePlan> {
    let source = workspace.resolve_step_name(source)?.step_id;
    let mainline = mainline
        .map(|id| workspace.resolve_step_name(id).map(|r| r.step_id))
        .transpose()?;
    match kind {
        "replay" => workspace.preview_replay(&source, mainline.as_ref()),
        "revert" => workspace.preview_revert(&source, mainline.as_ref()),
        "squash" if mainline.is_none() => workspace.preview_squash(&source),
        _ => Err(NativeClientError::InvalidState(
            "invalid rewrite action or parameters",
        )),
    }
}
