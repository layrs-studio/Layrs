use super::*;
use crate::native_scm::{prepare, projection::verify_changed_content, references::base_step};
use layrs_store_local::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use layrs_store_local::scm_v1::materialize::{MaterializationFaults, NoMaterializationFaults};
use layrs_store_local::scm_v1::projection_cache::{self, FileRefs};
use layrs_sync::v3::{ProductEnvelope, WeaveLogicalId};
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
        let mut deps = receipt
            .source_heads
            .iter()
            .chain(&receipt.target_heads_before)
            .cloned()
            .collect::<BTreeSet<_>>();
        deps.extend(preview.plan.merge_bases().iter().cloned());
        deps.insert(receipt.result_step_id.clone());
        let mut envelope = ProductEnvelope::Weave {
            product_id: WeaveLogicalId::parse(format!("weave:{}", receipt.weave_id))
                .map_err(merge_error)?,
            product_object_id: receipt.weave_id.clone(),
            depends_on_step_ids: deps.into_iter().collect(),
            depends_on_product_ids: vec![],
            record: Box::new(receipt.clone()),
        };
        let product_id = envelope.computed_object_id().map_err(merge_error)?;
        if let ProductEnvelope::Weave {
            product_object_id, ..
        } = &mut envelope
        {
            *product_object_id = product_id.clone();
        }
        let product = CanonicalProduct::from_envelope(envelope)?;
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
        let current = reader
            .current_repository_view(source.space.id())?
            .ok_or(NativeClientError::Missing("current View"))?;
        let heads = reader.operation_heads(source.space.id())?;
        if reader
            .worktree_active_operation(self.worktree_id())?
            .as_ref()
            != Some(source.operation.id())
        {
            return Err(NativeClientError::StaleCapture);
        }
        if active && worktree.status() != WorktreeStatus::Ready {
            return Err(NativeClientError::InvalidState(
                "merge requires a ready active Worktree",
            ));
        }
        // The folder is not rescanned (council s10, Q2: git's merge): only the
        // paths the result writes must still hold their base content, which
        // the materializer proves right before replacing each one; other
        // working changes stay as they are, unrecorded. A pending recovery
        // refuses, as a capture would have.
        if active
            && layrs_store_local::scm_v1::materialize::recovery_pending(&store, self.worktree_id())?
        {
            return Err(NativeClientError::NeedsRepair);
        }
        // A conflicted result leaves the Worktree Conflicted, and resolving
        // it (or undoing the merge) needs the folder equal to its base: a
        // conflicting merge into a folder with working changes refuses
        // before writing anything (council s11 r2).
        if active && !clean && self.is_dirty()? {
            return Err(NativeClientError::InvalidState(
                "this merge has conflicts: capture or discard working changes first",
            ));
        }
        let bundle = preview.plan.installation_bundle().map_err(merge_error)?;
        // Only a clean merge into the active checkout is materialized, from
        // metadata: the result Tree's projection (new Trees and resolved
        // files from the bundle, the rest admitted in the Store). Only the
        // paths it changes are then written, as a switch does.
        let (before, after) = if active && clean {
            let base = base_step(source)?;
            let before = self.read_step_projection_once_with(&store, source.space.id(), &base)?;
            let root = preview.plan.step().root_tree_id();
            let after = result_projection(&reader, &bundle, &before, root)?;
            (before, after)
        } else {
            (vec![], vec![])
        };
        if active
            && clean
            && &layrs_store_local::scm_v1::checkout::projection_tree_id(&after)?
                != preview.plan.step().root_tree_id()
        {
            return Err(NativeClientError::InvalidState(
                "clean merge Tree cannot be represented by checkout",
            ));
        }
        let states = source
            .view
            .worktrees()
            .iter()
            .map(|state| {
                if state.worktree_id() != self.worktree_id() || !active {
                    return state.clone();
                }
                if clean {
                    WorktreeViewState::new(
                        state.worktree_id().clone(),
                        state.active_layer_id().cloned(),
                        Some(receipt.result_step_id.clone()),
                        Some(preview.plan.step().root_tree_id().clone()),
                        WorktreeStatus::Ready,
                    )
                } else {
                    WorktreeViewState::new(
                        state.worktree_id().clone(),
                        state.active_layer_id().cloned(),
                        state.base_step_id().cloned(),
                        state.materialized_tree_id().cloned(),
                        WorktreeStatus::Conflicted,
                    )
                }
            })
            .collect();
        let layers = source
            .view
            .layer_heads()
            .iter()
            .map(|heads| {
                if heads.layer_id() == &preview.target_layer {
                    LayerHeadSet::new(
                        heads.layer_id().clone(),
                        vec![receipt.result_step_id.clone()],
                    )
                } else {
                    Ok(heads.clone())
                }
            })
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let view = RepositoryView::new(
            source.space.id().clone(),
            layers,
            source.view.marker_ids().to_vec(),
            source.view.release_ids().to_vec(),
            states,
        )?;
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
        // holds: a merge whose result is an existing File (council s16 r3).
        let canonical = prepare::new_objects(&reader, source.space.id(), canonical)?.in_one_form();
        let admissions = prepare::admissions(source.space.id(), &canonical);
        let batch = WriteBatch::new(
            preview.stamp.transaction_id.clone(),
            canonical,
            vec![EntityRecord::Operation(operation)],
            admissions,
            vec![
                StoreMutation::RepositoryView(RepositoryViewCas::new(
                    source.space.id().clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    view.id().clone(),
                )?),
                StoreMutation::OperationHeads(OperationHeadsCas::new(
                    source.space.id().clone(),
                    heads.clone(),
                    receipt.operation_id.clone(),
                    super::super::worktree_operations::advance_heads(
                        &heads,
                        source.operation.id(),
                        &receipt.operation_id,
                    ),
                )?),
                StoreMutation::WorktreeActiveOperation(WorktreeActiveOperationCas::new(
                    self.worktree_id().clone(),
                    source.operation.id().clone(),
                    receipt.operation_id.clone(),
                )?),
            ],
        )?;
        let refs = reader.file_record_refs().ok().flatten();
        drop(reader);
        if active {
            if clean {
                // Store copies of the base files this merge displaces are
                // verified before the journal, as for a switch.
                std::thread::scope(|scope| {
                    // The result's projection, for the next command (derived
                    // data, keyed by the result Tree; its own Tree id was
                    // checked above).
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
            } else {
                drop(store);
                // No files change: the folder keeps its bytes and its working
                // changes (council s10, Q2), and the View retains the old
                // projection with the Worktree marked Conflicted.
                self.client.repository().apply_batch(&batch)?;
            }
        } else {
            drop(store);
            self.client.repository().apply_batch(&batch)?;
        }
        Ok(outcome)
    }
}

/// The checkout projection of a merge result Tree: new Trees and resolved
/// file lengths come from the bundle, those of the base's files from its
/// projection, everything else from admitted Store metadata. A clean result
/// has only files, directories and symlinks.
fn result_projection(
    reader: &NativeScmReader,
    bundle: &layrs_weave::graph_merge::InstallationBundle,
    base: &[CheckoutProjectionEntry],
    root: &TreeId,
) -> Result<Vec<CheckoutProjectionEntry>> {
    let trees: std::collections::BTreeMap<&TreeId, &Tree> =
        bundle.trees.iter().map(|tree| (tree.id(), tree)).collect();
    let mut lengths: std::collections::HashMap<&FileId, u64> = bundle
        .file_manifests
        .iter()
        .map(|manifest| (manifest.file_id(), manifest.byte_length()))
        .collect();
    lengths.extend(base.iter().filter_map(|entry| match &entry.content {
        CheckoutProjectionContent::File {
            file_id,
            byte_length,
            ..
        } => Some((file_id, *byte_length)),
        _ => None,
    }));
    let mut stored_lengths = std::collections::BTreeMap::<FileId, u64>::new();
    let mut entries = Vec::new();
    let mut pending = vec![(String::new(), root.clone(), 0usize)];
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth > 128 || entries.len() + pending.len() >= layrs_core::scm::MAX_CHECKOUT_ENTRIES {
            return Err(NativeClientError::InvalidState(
                "merge result exceeds checkout limits",
            ));
        }
        let stored;
        let tree = match trees.get(&id) {
            Some(tree) => *tree,
            None => {
                stored = reader
                    .get_tree(&id)?
                    .ok_or(NativeClientError::Missing("merge result Tree"))?;
                &stored
            }
        };
        // Recorded lengths of this Tree's stored Files, one batched query.
        let unknown: Vec<&FileId> = tree
            .entries()
            .iter()
            .filter_map(|entry| entry.target().file_id())
            .filter(|file| !lengths.contains_key(file) && !stored_lengths.contains_key(*file))
            .collect();
        if !unknown.is_empty() {
            stored_lengths.extend(reader.file_lengths_metadata(unknown)?);
        }
        for entry in tree.entries() {
            let path = if prefix.is_empty() {
                entry.name().as_str().to_owned()
            } else {
                format!("{prefix}/{}", entry.name().as_str())
            };
            let content = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => {
                    pending.push((path, tree_id.clone(), depth + 1));
                    continue;
                }
                TreeEntryTarget::File { file_id } => CheckoutProjectionContent::File {
                    byte_length: match lengths.get(file_id) {
                        Some(length) => *length,
                        None => *stored_lengths
                            .get(file_id)
                            .ok_or(NativeClientError::Missing("merge result File"))?,
                    },
                    file_id: file_id.clone(),
                    executable: entry.executable(),
                },
                TreeEntryTarget::Symlink { symlink_id } => CheckoutProjectionContent::Symlink {
                    target: reader
                        .get_symlink(symlink_id)?
                        .ok_or(NativeClientError::Missing("merge result Symlink"))?
                        .target()
                        .to_owned(),
                },
                _ => {
                    return Err(NativeClientError::InvalidState(
                        "clean merge Tree cannot be represented by checkout",
                    ))
                }
            };
            entries.push(CheckoutProjectionEntry { path, content });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}
