use super::*;
use crate::native_scm::{
    prepare,
    projection::{proposed_projection, verify_changed_content},
    references::base_step,
    worktree_operations::{view_on_step, Frontier},
    SnapshotLimits,
};
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, NoMaterializationFaults};
use std::collections::BTreeSet;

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
        self.accept_conflict_resolution_with_faults(preview, &NoMaterializationFaults)
    }
    pub fn accept_conflict_resolution_with_faults(
        &self,
        preview: &NativeResolutionPreview,
        faults: &dyn MaterializationFaults,
    ) -> Result<NativeAcceptedResolution> {
        let source = &preview.state;
        if self.worktree_id() != source.worktree.id() {
            return Err(NativeClientError::InvalidState(
                "resolution preview belongs to another Worktree",
            ));
        }
        let worktree = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("resolution Worktree"))?;
        let active = worktree.active_layer_id() == Some(&preview.target_layer);
        let conflict_ids = preview
            .bundle
            .conflicts
            .iter()
            .map(PlannedConflict::id)
            .collect::<Vec<_>>();
        let clean = conflict_ids.is_empty();
        let result = &preview.bundle.step;
        let mut outcome = NativeAcceptedResolution {
            step_id: result.id().clone(),
            operation_id: preview.stamp.operation_id.clone(),
            conflict_ids,
            materialized: active && clean,
            already_accepted: false,
        };
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        if let Some(operation) = reader.get_operation(&preview.stamp.operation_id)? {
            let view = reader
                .get_repository_view(operation.resulting_view_id())?
                .ok_or(NativeClientError::Missing("resolution View"))?;
            if operation.kind() != OperationKind::ResolveConflict
                || operation.space_id() != source.space.id()
                || !view.layer_heads().iter().any(|h| {
                    h.layer_id() == &preview.target_layer && h.step_ids() == [result.id().clone()]
                })
            {
                return Err(NativeClientError::InvalidState(
                    "resolution replay identity mismatch",
                ));
            }
            outcome.already_accepted = true;
            return Ok(outcome);
        }
        let frontier = Frontier::read(&reader, source)?;
        if active
            && !matches!(
                worktree.status(),
                WorktreeStatus::Ready | WorktreeStatus::Conflicted
            )
        {
            return Err(NativeClientError::InvalidState(
                "resolution requires Ready or Conflicted Worktree",
            ));
        }
        // From metadata: only the paths the resolution changes are read and
        // written, whatever the size of the checkout.
        let transition = if active && clean {
            let base = base_step(source)?;
            let before = self.read_step_projection_once_with(&store, source.space.id(), &base)?;
            let after = proposed_projection(&reader, &preview.bundle, &base, &before)?;
            Some((before, after))
        } else {
            None
        };
        if active {
            let captured =
                self.capture_projection_streaming(source, SnapshotLimits::streaming())?;
            if worktree.materialized_tree_id() != Some(captured.root_tree_id()) {
                return Err(NativeClientError::StaleCapture);
            }
        }
        let view = view_on_step(source, &preview.target_layer, result, !clean)?;
        let operation = prepare::operation(
            &preview.stamp,
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            &view,
            OperationKind::ResolveConflict,
            "Resolve canonical conflicts",
        )?;
        let mut canonical = bundle_objects(preview.bundle.clone())?;
        canonical.push(CanonicalObject::RepositoryView(view.clone()));
        // Only new objects, and no second form of a File the Space already
        // holds: a resolution taking one side rebuilds that side's File.
        let canonical = prepare::new_objects(&reader, source.space.id(), canonical)?.in_one_form();
        let admissions = prepare::admissions(source.space.id(), &canonical);
        let batch = WriteBatch::new(
            preview.stamp.transaction_id.clone(),
            canonical,
            vec![EntityRecord::Operation(operation)],
            admissions,
            frontier.advance(&view, &preview.stamp.operation_id)?,
        )?;
        if let Some((before, after)) = &transition {
            verify_changed_content(&reader, before, after, &BTreeSet::new(), false)?;
        }
        drop(reader);
        match transition {
            Some((before, after)) => {
                self.materialize_projection(&before, &after, &batch, faults, Some(store))?
            }
            None => {
                drop(store);
                self.client.repository().apply_batch(&batch)?;
            }
        }
        Ok(outcome)
    }
}
