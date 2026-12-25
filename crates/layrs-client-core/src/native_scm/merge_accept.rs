use super::*;
use crate::native_scm::{
    projection::proposed_projection,
    references::base_step,
    restore::{HeldSessionGuard, Transition},
    worktree_operations::{own_worktree, view_on_step},
};
use layrs_store_local::scm_v1::materialize::{
    recovery_pending, MaterializationFaults, NoMaterializationFaults,
};
use layrs_store_local::scm_v1::projection_cache::{self, FileRefs};
use layrs_sync::v3::{ProductEnvelope, WeaveLogicalId, WeaveReceiptRecord};
use layrs_weave::graph_merge::ReceiptContext;
use std::collections::BTreeSet;

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAcceptedMerge {
    pub step_id: StepId,
    pub operation_id: OperationId,
    pub product_object_id: ObjectId,
    pub conflict_ids: Vec<ConflictId>,
    pub materialized: bool,
    pub already_accepted: bool,
}

/// A planned Step to put on a Layer, and the Operation that does it.
pub(super) struct PlannedResult<'a> {
    pub source: &'a WorkspaceState,
    pub target: &'a LayerId,
    pub stamp: &'a crate::native_scm::MutationStamp,
    pub bundle: InstallationBundle,
    pub product: Option<CanonicalProduct>,
    pub kind: OperationKind,
    pub summary: &'static str,
}

impl NativeWorkspace {
    /// Records a merge and its receipt in one transaction, and moves a folder
    /// on the target Layer to a result without conflicts. The preview owns a
    /// stable stamp: accepting it again, after a lost answer, finds the merge.
    pub fn accept_merge(&self, preview: &NativeMergePreview) -> Result<NativeAcceptedMerge> {
        self.accept_merge_with_faults(preview, &NoMaterializationFaults)
    }

    pub fn accept_merge_with_faults(
        &self,
        preview: &NativeMergePreview,
        faults: &dyn MaterializationFaults,
    ) -> Result<NativeAcceptedMerge> {
        let source = &preview.state;
        if self.worktree_id() != source.worktree.id() {
            return Err(NativeClientError::InvalidState(
                "merge preview belongs to another Worktree",
            ));
        }
        let receipt = preview
            .plan
            .accepted_receipt(ReceiptContext {
                space_id: source.space.id().clone(),
                operation_id: preview.stamp.operation_id.clone(),
                created_at: preview.stamp.timestamp.clone(),
                gate_snapshot_id: None,
            })
            .map_err(merge_error)?;
        let product = weave_product(preview, &receipt)?;
        let active = own_worktree(source)?.active_layer_id() == Some(&preview.target_layer);
        let clean = receipt.conflict_ids.is_empty();
        let mut accepted = NativeAcceptedMerge {
            step_id: receipt.result_step_id,
            operation_id: receipt.operation_id,
            product_object_id: product.id().clone(),
            conflict_ids: receipt.conflict_ids,
            materialized: active && clean,
            already_accepted: false,
        };
        let _session = HeldSessionGuard::hold(self)?;
        if self.holds_weave(source, &accepted.operation_id, &product)? {
            accepted.already_accepted = true;
            return Ok(accepted);
        }
        if active {
            self.check_merge_folder(source, clean)?;
        }
        let result = PlannedResult {
            source,
            target: &preview.target_layer,
            stamp: &preview.stamp,
            bundle: preview.plan.installation_bundle().map_err(merge_error)?,
            product: Some(product),
            kind: OperationKind::Weave,
            summary: "Accept structural native Weave",
        };
        self.install_result(result, faults)?;
        Ok(accepted)
    }

    /// Whether `operation` already recorded this very `product`.
    fn holds_weave(
        &self,
        source: &WorkspaceState,
        operation: &OperationId,
        product: &CanonicalProduct,
    ) -> Result<bool> {
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let Some(existing) = reader.get_operation(operation)? else {
            return Ok(false);
        };
        if existing.kind() != OperationKind::Weave
            || existing.space_id() != source.space.id()
            || reader.get_product(product.id())?.as_ref() != Some(product)
        {
            return Err(NativeClientError::InvalidState(
                "merge replay identity mismatch",
            ));
        }
        Ok(true)
    }

    /// Like git's merge, the folder is not rescanned: only the paths the result
    /// writes must still hold their base content, which the materializer proves
    /// right before replacing each one; other working changes stay as they are,
    /// unrecorded. A pending recovery refuses, as a capture would.
    fn check_merge_folder(&self, source: &WorkspaceState, clean: bool) -> Result<()> {
        if own_worktree(source)?.status() != WorktreeStatus::Ready {
            return Err(NativeClientError::InvalidState(
                "merge requires a ready active Worktree",
            ));
        }
        if recovery_pending(&*self.session_store()?, self.worktree_id())? {
            return Err(NativeClientError::NeedsRepair);
        }
        if clean {
            return Ok(());
        }
        // A conflicted result leaves the Worktree Conflicted, and resolving it
        // (or undoing the merge) needs the folder equal to its base: with
        // working changes it refuses before writing anything.
        self.release_session();
        if self.is_dirty()? {
            return Err(NativeClientError::InvalidState(
                "this merge has conflicts, and the folder has changes that no Step holds: keep them with `layrs step` first",
            ));
        }
        Ok(())
    }

    /// Puts `result` on its Layer. A folder on that Layer moves to it, unless it
    /// has conflicts: planned from metadata, only the paths it changes are read
    /// and written, whatever the size of the checkout.
    pub(super) fn install_result(
        &self,
        result: PlannedResult<'_>,
        faults: &dyn MaterializationFaults,
    ) -> Result<()> {
        let PlannedResult {
            source,
            target,
            stamp,
            bundle,
            product,
            kind,
            summary,
        } = result;
        self.hold_session()?;
        let root = bundle.step.root_tree_id().clone();
        let conflicted = !bundle.conflicts.is_empty();
        let view = view_on_step(source, target, &bundle.step, conflicted)?;
        let moves = !conflicted && own_worktree(source)?.active_layer_id() == Some(target);
        let files = moves
            .then(|| {
                let store = self.session_store()?;
                let base = base_step(source)?;
                let before =
                    self.read_step_projection_once_with(&store, source.space.id(), &base)?;
                let reader = NativeScmReader::new(&store)?.with_positive_evidence();
                let after = proposed_projection(&reader, &bundle, &base, &before)?;
                Ok::<_, NativeClientError>((before, after, reader.file_record_refs().ok()))
            })
            .transpose()?;
        let mut created = bundle_objects(bundle)?;
        created.extend(product.map(CanonicalObject::Product));
        let transition = Transition {
            stamp: stamp.clone(),
            files: files
                .as_ref()
                .map(|(before, after, _)| (before.as_slice(), after.as_slice())),
            view,
            created,
            kind,
            summary,
            rewrite_map: vec![],
        };
        std::thread::scope(|scope| {
            // The result's projection, for the next command (derived data, keyed
            // by the result Tree; its own Tree id was checked above).
            if let Some((_, after, refs)) = &files {
                let refs = refs.as_ref().map(|refs| refs as &dyn FileRefs);
                scope.spawn(move || {
                    projection_cache::save(self.store_root(), &root, &root, after, refs)
                });
            }
            self.apply_transition(source, transition, faults)
        })
    }
}

/// The product that records the accepted Weave, with the Steps it stands on.
fn weave_product(
    preview: &NativeMergePreview,
    receipt: &WeaveReceiptRecord,
) -> Result<CanonicalProduct> {
    let mut depends_on: BTreeSet<_> = [&receipt.source_heads, &receipt.target_heads_before]
        .into_iter()
        .flatten()
        .cloned()
        .collect();
    depends_on.extend(preview.plan.merge_bases().iter().cloned());
    depends_on.insert(receipt.result_step_id.clone());
    let mut envelope = ProductEnvelope::Weave {
        product_id: WeaveLogicalId::parse(format!("weave:{}", receipt.weave_id))
            .map_err(merge_error)?,
        product_object_id: receipt.weave_id.clone(),
        depends_on_step_ids: depends_on.into_iter().collect(),
        depends_on_product_ids: vec![],
        record: Box::new(receipt.clone()),
    };
    let computed = envelope.computed_object_id().map_err(merge_error)?;
    if let ProductEnvelope::Weave {
        product_object_id, ..
    } = &mut envelope
    {
        *product_object_id = computed;
    }
    Ok(CanonicalProduct::from_envelope(envelope)?)
}
