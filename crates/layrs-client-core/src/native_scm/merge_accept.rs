use super::*;
use crate::native_scm::{
    prepare,
    projection::{proposed_projection, verify_changed_content},
    references::base_step,
    worktree_operations::{view_on_step, Frontier},
};
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, NoMaterializationFaults};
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

impl NativeWorkspace {
    /// Installs a zero-Lens Weave and its canonical receipt in one logical
    /// transaction. Semantic executions reject; explicitly request structural
    /// preview when no actually constrained semantic host is available.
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
        let product_id = product.id().clone();
        let worktree = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == self.worktree_id())
            .ok_or(NativeClientError::Missing("merge Worktree"))?;
        let active = worktree.active_layer_id() == Some(&preview.target_layer);
        let clean = receipt.conflict_ids.is_empty();
        let mut outcome = NativeAcceptedMerge {
            step_id: receipt.result_step_id.clone(),
            operation_id: receipt.operation_id.clone(),
            product_object_id: product_id.clone(),
            conflict_ids: receipt.conflict_ids.clone(),
            materialized: active && clean,
            already_accepted: false,
        };
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        // The preview owns a stable mutation stamp. A lost commit response is
        // recognized before stale-state checks and cannot install a second Weave.
        if let Some(existing) = reader.get_operation(&receipt.operation_id)? {
            if existing.kind() != OperationKind::Weave
                || existing.space_id() != source.space.id()
                || reader.get_product(&product_id)?.as_ref() != Some(&product)
            {
                return Err(NativeClientError::InvalidState(
                    "merge replay identity mismatch",
                ));
            }
            outcome.already_accepted = true;
            return Ok(outcome);
        }
        let frontier = Frontier::read(&reader, source)?;
        if active && worktree.status() != WorktreeStatus::Ready {
            return Err(NativeClientError::InvalidState(
                "merge requires a ready active Worktree",
            ));
        }
        // Like git's merge, the folder is not rescanned: only the paths the
        // result writes must still hold their base content, which the
        // materializer proves right before replacing each one; other working
        // changes stay as they are, unrecorded. A pending recovery refuses,
        // as a capture would.
        if active
            && layrs_store_local::scm_v1::materialize::recovery_pending(&store, self.worktree_id())?
        {
            return Err(NativeClientError::NeedsRepair);
        }
        // A conflicted result leaves the Worktree Conflicted, and resolving
        // it (or undoing the merge) needs the folder equal to its base: a
        // conflicting merge into a folder with working changes refuses
        // before writing anything.
        if active && !clean && self.is_dirty()? {
            return Err(NativeClientError::InvalidState(
                "this merge has conflicts, and the folder has changes that no Step holds: keep them with `layrs step` first",
            ));
        }
        let bundle = preview.plan.installation_bundle().map_err(merge_error)?;
        // Only a clean merge into the active checkout is materialized, from
        // metadata: the result Tree's projection (new Trees and resolved
        // files from the bundle, the rest admitted in the Store). Only the
        // paths it changes are then written, as a switch does.
        let transition = if active && clean {
            let base = base_step(source)?;
            let before = self.read_step_projection_once_with(&store, source.space.id(), &base)?;
            let after = proposed_projection(&reader, &bundle, &base, &before)?;
            Some((before, after))
        } else {
            None
        };
        let view = view_on_step(source, &preview.target_layer, preview.plan.step(), !clean)?;
        let operation = prepare::operation(
            &preview.stamp,
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            &view,
            OperationKind::Weave,
            "Accept structural native Weave",
        )?;
        let mut canonical = bundle_objects(bundle)?;
        canonical.push(CanonicalObject::Product(product));
        canonical.push(CanonicalObject::RepositoryView(view.clone()));
        // Only new objects, and no second form of a File the Space already
        // holds: a merge can result in an existing File.
        let canonical = prepare::new_objects(&reader, source.space.id(), canonical)?.in_one_form();
        let admissions = prepare::admissions(source.space.id(), &canonical);
        let batch = WriteBatch::new(
            preview.stamp.transaction_id.clone(),
            canonical,
            vec![EntityRecord::Operation(operation)],
            admissions,
            frontier.advance(&view, &receipt.operation_id)?,
        )?;
        let refs = reader.file_record_refs().ok();
        drop(reader);
        let Some((before, after)) = transition else {
            drop(store);
            // No files change: the folder keeps its bytes and its working
            // changes.
            self.client.repository().apply_batch(&batch)?;
            return Ok(outcome);
        };
        // Store copies of the base files this merge displaces are verified
        // before the journal, as for a switch.
        std::thread::scope(|scope| {
            // The result's projection, for the next command (derived data,
            // keyed by the result Tree; its own Tree id was checked above).
            scope.spawn(|| {
                let root = preview.plan.step().root_tree_id();
                let refs = refs.as_ref().map(|refs| refs as &dyn FileRefs);
                projection_cache::save(self.store_root(), root, root, &after, refs);
            });
            let reader = NativeScmReader::new(&store)?;
            verify_changed_content(&reader, &before, &after, &BTreeSet::new(), false)?;
            drop(reader);
            self.materialize_projection(&before, &after, &batch, faults, Some(store))
        })?;
        Ok(outcome)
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
