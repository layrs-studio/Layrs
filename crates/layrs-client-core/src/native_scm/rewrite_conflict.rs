//! A conflicted rewrite is a real descendant; the old physical projection stays
//! explicit until canonical term resolution can install a complete result.
use super::Result;
use super::*;
use crate::native_scm::worktree_operations::{view_on_step, Frontier};
use layrs_store::scm::*;
impl NativeWorkspace {
    pub(super) fn apply_conflicted_rewrite(&self, plan: &NativeRewritePlan) -> Result<StepId> {
        let source = &plan.state;
        let snapshot = self.capture_projection_streaming(source, SnapshotLimits::streaming())?;
        let active = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("rewrite Worktree"))?;
        if active.status() != WorktreeStatus::Ready
            || active.materialized_tree_id() != Some(snapshot.root_tree_id())
        {
            return Err(NativeClientError::StaleCapture);
        }
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let frontier = Frontier::read(&reader, source)?;
        let result = &plan.summary.proposed_step;
        let view = view_on_step(source, &plan.summary.target_layer_id, result, true)?;
        let stamp = MutationStamp::fresh()?;
        let kind = match plan.summary.kind {
            NativeRewriteKind::Revert => OperationKind::Revert,
            _ => OperationKind::RewriteSteps,
        };
        let operation = Operation::new(
            stamp.operation_id.clone(),
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            view.id().clone(),
            kind,
            &plan.description,
            plan.summary.rewrite_map.clone(),
            None,
            None,
            stamp.timestamp,
            Metadata::empty(),
        )?;
        let mut canonical = merge::bundle_objects(plan.bundle.clone())?;
        canonical.push(CanonicalObject::RepositoryView(view.clone()));
        let admissions = prepare::admissions(source.space.id(), &canonical);
        let batch = WriteBatch::new(
            stamp.transaction_id,
            canonical,
            vec![EntityRecord::Operation(operation)],
            admissions,
            frontier.advance(&view, &stamp.operation_id)?,
        )?;
        drop(reader);
        // No file changes, but the folder must still be the one captured.
        self.materialize_projection(
            &plan.before,
            &plan.before,
            &batch,
            &NoMaterializationFaults,
            Some(store),
        )?;
        Ok(result.id().clone())
    }
}
