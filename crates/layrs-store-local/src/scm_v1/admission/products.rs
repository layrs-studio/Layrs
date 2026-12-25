//! Contextual receipt checks within the single native write transaction.
use super::*;
use closure::admission_dependencies;
use layrs_core::scm::Tree;
use layrs_graph::scm::Ancestry;
use layrs_store::scm::{CanonicalConflict, CanonicalProduct};
use layrs_sync::v3::{MergeBase, ProductEnvelope, WeaveReceiptRecord};
use layrs_weave::graph_merge::PlannedConflict;

/// The Weave receipts whose result closure this process walked and found as
/// declared, by batch, Product and Space. The walk depends only on the batch and
/// on Store facts never withdrawn (objects present, admissions): a
/// materialization validates its batch in its journal session and again when it
/// completes it, under the exclusive lock each time, and the second walk can
/// only find the same closure.
static WALKED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
const WALKED_KEPT: usize = 64;

fn rejected(reason: impl std::fmt::Display) -> StoreError {
    StoreError::Corruption {
        message: format!("Product admission: {reason}"),
    }
}

/// Whether the merge ran on the host that sandboxes Lenses.
fn runs_lenses(record: &WeaveReceiptRecord) -> bool {
    record.determinism_profile.host_policy.id == layrs_weave::wasm_host::HOST_ID
}

/// The merge ran on a host and with algorithms this Store knows, with no
/// ambient capability.
fn validate_execution(record: &WeaveReceiptRecord) -> Result<()> {
    let profile = &record.determinism_profile;
    if runs_lenses(record) {
        layrs_weave::wasm_host::validate_receipt_host(record).map_err(rejected)?;
    } else if profile.host_policy.id != "layrs.no-lens-execution"
        || !record.lens_executions.is_empty()
    {
        return Err(rejected("Lens executions require a supported sandbox host"));
    }
    let ambient = &profile.host_policy.ambient_capabilities;
    if profile.host_policy.version != "1"
        || profile.merge_algorithm.id != "layrs.native-tree-merge"
        || profile.merge_algorithm.version != "1"
        || profile.base_algorithm.id != "layrs.step-dag-bases"
        || profile.base_algorithm.version != "1"
        || ambient.network
        || ambient.wall_clock
        || ambient.randomness
        || ambient.locale
        || ambient.host_filesystem
        || ambient.environment
    {
        return Err(rejected("unsupported native execution profile"));
    }
    Ok(())
}

impl CompositeAdmissionResolver<'_> {
    pub(super) fn validate_product_context(
        &self,
        space: &SpaceId,
        product: &CanonicalProduct,
    ) -> Result<()> {
        product.validate_native_subset()?;
        let declared = match product.envelope() {
            ProductEnvelope::Layer { record, .. } => record.space_id(),
            ProductEnvelope::Marker { record, .. } => record.space_id(),
            ProductEnvelope::Release { record, .. } => record.space_id(),
            ProductEnvelope::Weave { record, .. } => &record.space_id,
            _ => return Err(rejected("unsupported native Product")),
        };
        if declared != space {
            return Err(rejected("Product belongs to another Space"));
        }
        let ProductEnvelope::Weave { record, .. } = product.envelope() else {
            return Ok(());
        };
        validate_execution(record)?;
        let Some(CanonicalObject::Step(result)) =
            self.object(&StoreObjectId::Step(record.result_step_id.clone()))?
        else {
            return Err(rejected("result Step missing"));
        };
        self.validate_reconciled_heads(record, &result)?;
        let walk = self.memo_scope().map(|scope| {
            let (batch, product) = (self.batch.request_digest(), product.id());
            format!("{scope}\n{batch}\n{product}\n{space}")
        });
        if let (Some(walk), Ok(walked)) = (&walk, WALKED.lock()) {
            if walked.contains(walk) {
                crate::perf::count("validate.weave_closure_known", 1);
                return Ok(());
            }
        }
        self.validate_weave_closure(space, record, result.root_tree_id())?;
        if let (Some(walk), Ok(mut walked)) = (walk, WALKED.lock()) {
            if walked.len() >= WALKED_KEPT {
                walked.clear();
            }
            walked.insert(walk);
        }
        Ok(())
    }

    /// The result's parents are the heads the receipt reconciles, neither side
    /// names a head below another, and the bases are those of the graph.
    fn validate_reconciled_heads(&self, record: &WeaveReceiptRecord, result: &Step) -> Result<()> {
        let heads: BTreeSet<_> = record
            .source_heads
            .iter()
            .chain(&record.target_heads_before)
            .cloned()
            .collect();
        let heads: Vec<_> = heads.into_iter().collect();
        if result.parent_step_ids() != heads {
            return Err(rejected("result parents do not equal reconciled heads"));
        }
        let bases = record
            .merge_bases
            .iter()
            .map(|base| match base {
                MergeBase::Step { step_id, .. } => Ok(step_id.clone()),
                _ => Err(rejected("virtual base unsupported by native admission")),
            })
            .collect::<Result<Vec<_>>>()?;
        let ancestry = Ancestry::read(&heads, |id| self.step_parents(id))?;
        if ancestry.merge_bases(|id| self.step_parents(id))? != bases {
            return Err(rejected("receipt bases differ from graph"));
        }
        for set in [&record.source_heads, &record.target_heads_before] {
            let related = |head| set.iter().any(|other| ancestry.precedes(head, other));
            if set.iter().any(related) {
                return Err(rejected("receipt head set is not antichain"));
            }
        }
        Ok(())
    }

    /// The Space holds all the result Tree names, variants of its Conflicts
    /// included, and these Conflicts are those of the receipt.
    fn validate_weave_closure(
        &self,
        space: &SpaceId,
        record: &WeaveReceiptRecord,
        root: &TreeId,
    ) -> Result<()> {
        let mut conflicts = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut pending = vec![StoreObjectId::Tree(root.clone())];
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            require_budget("Weave closure objects", seen.len(), MAX_ADMISSION_VISITS)?;
            if !self.object_admitted_result(&id, space)? {
                return Err(rejected("Weave closure outside Space"));
            }
            let object = self
                .object(&id)?
                .ok_or_else(|| rejected("Weave closure object missing"))?;
            match &object {
                CanonicalObject::Tree(tree) => {
                    self.close_tree_files(space, tree)?;
                    pending.extend(admission_dependencies(&object));
                }
                CanonicalObject::Conflict(conflict) => {
                    pending.extend(self.conflict_variants(space, record, conflict)?);
                    conflicts.insert(conflict.id().clone());
                }
                CanonicalObject::Symlink(_) | CanonicalObject::Tombstone(_) => {}
                _ => return Err(rejected("unexpected Weave closure kind")),
            }
            require_budget(
                "Weave closure pending",
                pending.len(),
                MAX_ADMISSION_EDGE_VISITS,
            )?;
        }
        if !conflicts.iter().eq(&record.conflict_ids) {
            return Err(rejected(
                "receipt Conflict IDs differ from transitive result closure",
            ));
        }
        Ok(())
    }

    /// Each File of `tree` is closed in `space`. A durably admitted Tree had
    /// them closed when it was admitted, and admissions are never withdrawn;
    /// beside an unreadable pack that proves nothing.
    fn close_tree_files(&self, space: &SpaceId, tree: &Tree) -> Result<()> {
        let id = StoreObjectId::Tree(tree.id().clone());
        if self.reader.durable_admission_proves_closure()?
            && self.overlay_object(&id).is_none()
            && self.reader.object_admitted_metadata(&id, space)?
        {
            return Ok(());
        }
        let files: Vec<&FileId> = tree
            .entries()
            .iter()
            .filter_map(|entry| entry.target().file_id())
            .filter(|file| !self.durably_closed(file, space))
            .collect();
        // One query for all of them, not two each.
        self.prefetch_admitted_manifests(&files, space)?;
        for file in files {
            self.admissible_manifest_for_file(file, space)?
                .ok_or_else(|| rejected("Weave File closure missing"))?;
        }
        Ok(())
    }

    /// The objects the bases and sides of `conflict` name, its Files and the
    /// Steps they come from proven closed. One a Lens left must be the outcome
    /// of one execution of the receipt.
    fn conflict_variants(
        &self,
        space: &SpaceId,
        record: &WeaveReceiptRecord,
        conflict: &CanonicalConflict,
    ) -> Result<Vec<StoreObjectId>> {
        let parsed =
            PlannedConflict::from_canonical_bytes(conflict.canonical_json()).map_err(rejected)?;
        let document = parsed.document();
        if !document["lensPin"].is_null() {
            let executions = record.lens_executions.iter().filter(|execution| {
                execution.conflict_id.as_ref() == Some(conflict.id())
                    && serde_json::to_value(&execution.pin).ok().as_ref()
                        == Some(&document["lensPin"])
            });
            if !runs_lenses(record) || executions.count() != 1 {
                return Err(rejected(
                    "Lens-derived Conflict has no matching sandbox execution",
                ));
            }
        }
        let mut variants = Vec::new();
        for role in ["bases", "sides"] {
            let terms = document[role]
                .as_array()
                .ok_or_else(|| rejected("Conflict terms"))?;
            for term in terms {
                let step = term["provenance"]["stepId"]
                    .as_str()
                    .ok_or_else(|| rejected("Conflict provenance"))?;
                let step = StepId::parse(step).map_err(rejected)?;
                self.validate_admission(space, &StoreObjectId::Step(step))?;
                let value = &term["values"][0]["value"];
                let named = |what: &str| {
                    let id = value["objectId"].as_str();
                    id.ok_or_else(|| rejected(format!("variant {what}")))
                };
                match value["kind"].as_str() {
                    Some("tree") => {
                        let id = TreeId::parse(named("Tree")?).map_err(rejected)?;
                        variants.push(StoreObjectId::Tree(id));
                    }
                    Some("symlink") => {
                        let id = SymlinkId::parse(named("Symlink")?).map_err(rejected)?;
                        variants.push(StoreObjectId::Symlink(id));
                    }
                    Some("file") => {
                        let id = FileId::parse(named("File")?).map_err(rejected)?;
                        self.admissible_manifest_for_file(&id, space)?
                            .ok_or_else(|| rejected("variant File closure"))?;
                    }
                    Some("absent") => {}
                    _ => return Err(rejected("unsupported Conflict variant")),
                }
            }
        }
        Ok(variants)
    }

    /// Each new Weave comes with its receipt and does what this one says. The
    /// receipt alone may travel: a remote one does not require its Operation.
    pub(super) fn validate_weave_operations(&self) -> Result<()> {
        for operation in self
            .new_operations
            .values()
            .filter(|operation| operation.kind() == OperationKind::Weave)
        {
            let (product, receipt) = self.weave_receipt(operation)?;
            {
                let _span = crate::perf::span("validate.weave_product_context");
                self.validate_product_context(operation.space_id(), product)?;
            }
            let product = StoreObjectId::Product(product.id().clone());
            if !self.admitted_by_batch(&product, operation.space_id()) {
                return Err(rejected(
                    "Weave receipt requires same-batch Space admission",
                ));
            }
            self.validate_weave_move(operation, receipt)?;
        }
        Ok(())
    }

    fn weave_receipt(
        &self,
        operation: &Operation,
    ) -> Result<(&CanonicalProduct, &WeaveReceiptRecord)> {
        let mut receipts = self.batch.canonical_objects().iter().filter_map(|object| {
            let CanonicalObject::Product(product) = object else {
                return None;
            };
            match product.envelope() {
                ProductEnvelope::Weave { record, .. } if record.operation_id == *operation.id() => {
                    Some((product, &**record))
                }
                _ => None,
            }
        });
        match (receipts.next(), receipts.next()) {
            (Some(receipt), None) => Ok(receipt),
            _ => Err(rejected(
                "Weave Operation requires exactly one receipt in the same batch",
            )),
        }
    }

    /// `operation` moves one Layer, from the target heads of its receipt to the
    /// result, and nothing else.
    fn validate_weave_move(
        &self,
        operation: &Operation,
        receipt: &WeaveReceiptRecord,
    ) -> Result<()> {
        let [parent] = operation.parent_operation_ids() else {
            return Err(rejected("native Weave requires one local parent Operation"));
        };
        let previous = self
            .operation(parent)?
            .ok_or_else(|| rejected("Weave parent Operation missing"))?;
        let before = self
            .view(previous.resulting_view_id())?
            .ok_or_else(|| rejected("Weave previous View missing"))?;
        let after = self
            .view(operation.resulting_view_id())?
            .ok_or_else(|| rejected("Weave resulting View missing"))?;
        if before.marker_ids() != after.marker_ids()
            || before.release_ids() != after.release_ids()
            || before.layer_heads().len() != after.layer_heads().len()
        {
            return Err(rejected("Weave changed unrelated references"));
        }
        let layers = before.layer_heads().iter().zip(after.layer_heads());
        let moved: Vec<_> = layers.filter(|(old, new)| old != new).collect();
        let [(old, new)] = moved[..] else {
            return Err(rejected("Weave must move exactly one Layer"));
        };
        if old.layer_id() != new.layer_id()
            || old.step_ids() != receipt.target_heads_before
            || new.step_ids() != [receipt.result_step_id.clone()]
        {
            return Err(rejected("Weave Layer transition differs from receipt"));
        }
        Ok(())
    }
}
