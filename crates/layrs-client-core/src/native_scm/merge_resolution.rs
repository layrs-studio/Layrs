use super::accept::PlannedResult;
use super::*;
use crate::native_scm::{
    restore::HeldSessionGuard,
    worktree_operations::{own_worktree, EDITS_ON_A_CONFLICT},
    SnapshotLimits,
};
use layrs_store_local::scm_v1::materialize::NoMaterializationFaults;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAcceptedResolution {
    pub step_id: StepId,
    pub operation_id: OperationId,
    pub conflict_ids: Vec<ConflictId>,
    pub materialized: bool,
    pub already_accepted: bool,
}

impl NativeWorkspace {
    /// Resolves selected canonical terms in a descendant Step. This is a
    /// ResolveConflict Operation, not a new reconciliation/Weave receipt.
    pub fn accept_conflict_resolution(
        &self,
        preview: &NativeResolutionPreview,
    ) -> Result<NativeAcceptedResolution> {
        let source = &preview.state;
        if self.worktree_id() != source.worktree.id() {
            return Err(NativeClientError::InvalidState(
                "resolution preview belongs to another Worktree",
            ));
        }
        let active = own_worktree(source)?.active_layer_id() == Some(&preview.target_layer);
        let conflicts = preview.bundle.conflicts.iter();
        let conflict_ids = conflicts.map(PlannedConflict::id).collect::<Vec<_>>();
        let mut accepted = NativeAcceptedResolution {
            step_id: preview.bundle.step.id().clone(),
            operation_id: preview.stamp.operation_id.clone(),
            materialized: active && conflict_ids.is_empty(),
            conflict_ids,
            already_accepted: false,
        };
        let _session = HeldSessionGuard::hold(self)?;
        if self.holds_resolution(preview)? {
            accepted.already_accepted = true;
            return Ok(accepted);
        }
        self.release_session();
        self.check_resolution(preview)?;
        let result = PlannedResult {
            source,
            target: &preview.target_layer,
            stamp: &preview.stamp,
            bundle: preview.bundle.clone(),
            product: None,
            kind: OperationKind::ResolveConflict,
            summary: "Resolve canonical conflicts",
        };
        self.install_result(result, &NoMaterializationFaults)?;
        Ok(accepted)
    }

    /// Whether the preview's Operation already put this very Step on the Layer.
    fn holds_resolution(&self, preview: &NativeResolutionPreview) -> Result<bool> {
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let Some(operation) = reader.get_operation(&preview.stamp.operation_id)? else {
            return Ok(false);
        };
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("resolution View"))?;
        let step = preview.bundle.step.id();
        if operation.kind() != OperationKind::ResolveConflict
            || operation.space_id() != preview.state.space.id()
            || !view.layer_heads().iter().any(|heads| {
                heads.layer_id() == &preview.target_layer && heads.step_ids() == [step.clone()]
            })
        {
            return Err(NativeClientError::InvalidState(
                "resolution replay identity mismatch",
            ));
        }
        Ok(true)
    }

    /// A folder that `preview` would write must still hold the files the
    /// conflict left in it.
    pub fn check_resolution(&self, preview: &NativeResolutionPreview) -> Result<()> {
        let source = &preview.state;
        let worktree = own_worktree(source)?;
        if worktree.active_layer_id() != Some(&preview.target_layer) {
            return Ok(());
        }
        if !matches!(
            worktree.status(),
            WorktreeStatus::Ready | WorktreeStatus::Conflicted
        ) {
            return Err(NativeClientError::InvalidState(
                "resolution requires Ready or Conflicted Worktree",
            ));
        }
        let folder = self.capture_projection_streaming(source, SnapshotLimits::streaming())?;
        if worktree.materialized_tree_id() != Some(folder.root_tree_id()) {
            return Err(NativeClientError::Refused(EDITS_ON_A_CONFLICT.into()));
        }
        Ok(())
    }
}
