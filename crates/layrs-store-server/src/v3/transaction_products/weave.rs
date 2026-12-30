//! Validate an authenticated publisher's receipt contract, not remote execution
//! attestation. Policy digests are opaque commitments: their preimage includes
//! the local worker binary and is deliberately not guessed by the server.
use super::*;
use crate::v3::closure::{conflicts::entry_at, verify_tree_closure};
use crate::v3::transaction_plan::Stop;
use layrs_core::scm::{ConflictId, RepoPath, TreeEntry, TreeEntryTarget};
use layrs_lens_sdk::LensPin;
use layrs_weave::{reconciliation::NativeLens, wasm_host};
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn invalid() -> V3StoreError {
    V3StoreError::InvalidDescriptor("unsupported or inconsistent native Weave contract".into())
}

fn mismatch(message: &str) -> Stop {
    refuse(RejectionCode::ImmutableObjectMismatch, message)
}

/// Checks a receipt against its exact result and the Step DAG. Returns the
/// objects of that result which are not in `closure`, that of the new Steps.
pub(super) async fn verify(
    repository: &PgV3Repository,
    product: &ProductEnvelope,
    record: &WeaveReceiptRecord,
    steps: &mut SpaceSteps,
    closure: &VerifiedClosure,
) -> Checked<Vec<ObjectId>> {
    let space = &record.space_id;
    let previously_admitted: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE space_id=$1 AND logical_id=$2 AND product_object_id=$3)")
        .bind(space.as_str()).bind(product.logical_id()).bind(product.object_id().as_str())
        .fetch_one(repository.pool()).await?;
    let root = steps.get(&record.result_step_id).await?.root_tree_id();
    let root = root.clone();
    let admitted = if steps.is_new(&record.result_step_id) {
        None
    } else {
        let root = ObjectId::parse(root.as_str()).expect("typed Tree ID");
        Some(verify_tree_closure(repository, space, vec![root], steps).await?)
    };
    let closure = admitted.as_ref().unwrap_or(closure);
    let conflicts = closure.conflicts_under(&root);
    if !conflicts.iter().copied().eq(&record.conflict_ids)
        || conflicts.is_empty() != (record.outcome == WeaveOutcome::Clean)
    {
        return Err(mismatch(
            "Weave outcome and conflicts differ from exact result closure",
        ));
    }
    let contract = Contract {
        repository,
        record,
        closure,
        conflicts,
        heads: (record.source_heads.iter())
            .chain(&record.target_heads_before)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        bases: (record.merge_bases.iter())
            .map(|base| match base {
                MergeBase::Step { step_id, .. } => Some(step_id.clone()),
                _ => None,
            })
            .collect(),
    };
    contract
        .check(steps, previously_admitted)
        .await
        .map_err(|error| match error {
            V3StoreError::NotFound
            | V3StoreError::IdentityMismatch
            | V3StoreError::CorruptObject(_)
            | V3StoreError::InvalidDescriptor(_)
            | V3StoreError::InvalidCapability => {
                mismatch("Weave host, Lens executions or origin contract failed verification")
            }
            error => error.into(),
        })?;
    contract.check_graph(product, steps).await?;
    let objects = admitted.map(|closure| closure.objects.into_keys().collect());
    Ok(objects.unwrap_or_default())
}

/// Whether a client ran one of the Lenses that every Layrs carries.
fn is_builtin(execution: &LensExecution) -> bool {
    [NativeLens::Text, NativeLens::Code]
        .into_iter()
        .any(|lens| {
            let pin = wasm_host::manifest(lens).pin().expect("built-in pin");
            pin.lens_id == execution.pin.lens_id
                && pin.version == execution.pin.version
                && pin.digest == execution.pin.digest.as_str()
                && execution.implementation_digest.as_str() == wasm_host::module_digest()
        })
}

fn lens_pin(execution: &LensExecution) -> V3StoreResult<LensPin> {
    let pin = &execution.pin;
    LensPin::try_new(&pin.lens_id, &pin.version, pin.digest.as_str()).map_err(|_| invalid())
}

/// The Lenses of a new receipt must still be those of the project at the
/// commit lock.
pub(super) async fn recheck_lenses(
    repository: &PgV3Repository,
    tx: &mut Transaction<'_, Postgres>,
    record: &WeaveReceiptRecord,
) -> Checked {
    let space = &record.space_id;
    for execution in &record.lens_executions {
        if is_builtin(execution) {
            repository
                .validate_builtin_execution_in(tx, space)
                .await
                .map_err(|error| match error {
                    V3StoreError::InvalidCapability => {
                        mismatch("A configured project requires its exact installed Lens pin")
                    }
                    error => error.into(),
                })?;
            continue;
        }
        let digest = execution.implementation_digest.as_str();
        repository
            .validate_installed_execution_in(tx, space, &lens_pin(execution)?, digest)
            .await
            .map_err(|error| match error {
                V3StoreError::InvalidCapability | V3StoreError::NotFound => {
                    mismatch("Weave Lens is no longer selected or its module identity changed")
                }
                error => error.into(),
            })?;
    }
    Ok(())
}

struct Contract<'a> {
    repository: &'a PgV3Repository,
    record: &'a WeaveReceiptRecord,
    closure: &'a VerifiedClosure,
    /// Those of the result.
    conflicts: BTreeSet<&'a ConflictId>,
    heads: Vec<StepId>,
    /// None when one of the merge bases is not a Step.
    bases: Option<Vec<StepId>>,
}

impl Contract<'_> {
    async fn check(&self, steps: &mut SpaceSteps, previously_admitted: bool) -> V3StoreResult<()> {
        let executions = &self.record.lens_executions;
        let profile = &self.record.determinism_profile;
        let limits = &profile.limits;
        check_profile(profile)?;
        let documents = &self.closure.conflict_documents;
        let pinned: BTreeSet<_> = (self.conflicts.iter().copied())
            .filter(|id| !documents[*id].document()["lensPin"].is_null())
            .collect();
        if profile.host_policy.id == "layrs.no-lens-execution" {
            if !executions.is_empty()
                || !pinned.is_empty()
                || limits.max_memory_bytes != 1
                || limits.max_execution_ms != 1
                || limits.max_fuel.is_some()
            {
                return Err(invalid());
            }
            return Ok(());
        }
        wasm_host::validate_receipt_host(self.record).map_err(|_| invalid())?;
        for execution in executions {
            self.check_lens(execution, previously_admitted)
                .await
                .map_err(|_| invalid())?;
        }
        let bases = self.bases.as_ref().ok_or_else(invalid)?;
        // The supported text/code executor operates on exactly three real terms.
        if !executions.is_empty() && (self.heads.len() != 2 || bases.len() != 1) {
            return Err(invalid());
        }
        let mut paths = BTreeSet::new();
        let mut generated = BTreeSet::new();
        for execution in executions {
            if !paths.insert(&execution.path) || paths.len() as u64 > limits.max_paths {
                return Err(invalid());
            }
            if self.term_roles(bases, &execution.path, steps).await? != execution.term_roles {
                return Err(invalid());
            }
            self.check_result(execution, steps).await?;
            if let Some(id) = execution.conflict_id.as_ref() {
                if !generated.insert(id) {
                    return Err(invalid());
                }
            }
        }
        if generated != pinned {
            return Err(invalid());
        }
        Ok(())
    }

    /// An admitted receipt needs only a Lens that the project once had.
    async fn check_lens(
        &self,
        execution: &LensExecution,
        previously_admitted: bool,
    ) -> V3StoreResult<()> {
        let (repository, space) = (self.repository, &self.record.space_id);
        let digest = execution.implementation_digest.as_str();
        match (is_builtin(execution), previously_admitted) {
            (true, true) => Ok(()),
            (true, false) => repository.validate_builtin_execution(space).await,
            (false, true) => {
                let pin = lens_pin(execution)?;
                repository
                    .validate_historical_execution(space, &pin, digest)
                    .await
            }
            (false, false) => {
                let pin = lens_pin(execution)?;
                repository
                    .validate_installed_execution(space, &pin, digest)
                    .await
            }
        }
    }

    /// The terms that the bases and the heads give at `path`.
    async fn term_roles(
        &self,
        bases: &[StepId],
        path: &RepoPath,
        steps: &mut SpaceSteps,
    ) -> V3StoreResult<Vec<TermRole>> {
        let bases = bases.iter().map(|id| ("base", TermRoleKind::Base, id));
        let sides = [TermRoleKind::Existing, TermRoleKind::Incoming].into_iter();
        let heads = sides.zip(&self.heads).map(|(role, id)| ("side", role, id));
        let mut roles = Vec::new();
        for (kind, role, id) in bases.chain(heads) {
            let step = steps.get(id).await?;
            let entry =
                entry_at(self.repository, &self.record.space_id, step, path.as_str()).await?;
            let term_id = term_id(kind, id, path.as_str(), entry.as_ref())?;
            roles.push(TermRole { term_id, role });
        }
        roles.sort_by(|a, b| (&a.term_id, a.role).cmp(&(&b.term_id, b.role)));
        Ok(roles)
    }

    /// The result has a file where the Lens resolved, and else the conflict
    /// that it describes.
    async fn check_result(
        &self,
        execution: &LensExecution,
        steps: &mut SpaceSteps,
    ) -> V3StoreResult<()> {
        let path = execution.path.as_str();
        let result = steps.get(&self.record.result_step_id).await?;
        let entry = entry_at(self.repository, &self.record.space_id, result, path).await?;
        let target = entry.as_ref().map(TreeEntry::target);
        let Some(id) = execution.conflict_id.as_ref() else {
            if execution.result != LensExecutionResult::AutoResolved
                || target.and_then(TreeEntryTarget::file_id).is_none()
            {
                return Err(invalid());
            }
            return Ok(());
        };
        if !matches!(
            execution.result,
            LensExecutionResult::Conflicted | LensExecutionResult::StructuralFallback
        ) || target.and_then(TreeEntryTarget::conflict_id) != Some(id)
        {
            return Err(invalid());
        }
        let conflict = self.closure.conflict_documents.get(id);
        let document = conflict.ok_or_else(invalid)?.document();
        let list = |key: &str| document[key].as_array().expect("validated conflict");
        let terms: BTreeSet<_> = (list("bases").iter())
            .chain(list("sides"))
            .map(|term| term["termId"].as_str().expect("validated term"))
            .collect();
        let expected = execution
            .term_roles
            .iter()
            .map(|role| role.term_id.as_str());
        let limits = &self.record.determinism_profile.limits;
        if document["lensPin"] != serde_json::to_value(&execution.pin).map_err(|_| invalid())?
            || document["lensImplementationDigest"] != execution.implementation_digest.as_str()
            || document["placements"][0]["path"] != path
            || document["resolutionState"] != "unresolved"
            || terms != expected.collect()
            || list("blocks").len() as u64 > limits.max_blocks
            || list("segments").len() as u64 > limits.max_segments
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn check_graph(&self, product: &ProductEnvelope, steps: &mut SpaceSteps) -> Checked {
        let ancestry = steps.ancestry(&self.heads).await?;
        for heads in [&self.record.source_heads, &self.record.target_heads_before] {
            if (heads.iter()).any(|a| heads.iter().any(|b| ancestry.precedes(a, b))) {
                return Err(mismatch("Weave head set is not an antichain"));
            }
        }
        let result = steps.get(&self.record.result_step_id).await?;
        if layrs_store::scm::CanonicalProduct::from_envelope(product.clone()).is_err()
            || result.parent_step_ids() != self.heads
            || Some(steps.merge_bases(&self.heads).await?) != self.bases
        {
            return Err(mismatch(
                "Weave receipt identity, result parents or merge bases disagree with the admitted DAG",
            ));
        }
        Ok(())
    }
}

fn check_profile(profile: &DeterminismProfile) -> V3StoreResult<()> {
    let ambient = &profile.host_policy.ambient_capabilities;
    let resolution = &profile.resolution_policy;
    let limits = &profile.limits;
    if profile.content_hash.version != "1"
        || profile.merge_algorithm.id != "layrs.native-tree-merge"
        || profile.merge_algorithm.version != "1"
        || profile.base_algorithm.id != "layrs.step-dag-bases"
        || profile.base_algorithm.version != "1"
        || profile.host_policy.version != "1"
        || ambient.network
        || ambient.wall_clock
        || ambient.randomness
        || ambient.locale
        || ambient.host_filesystem
        || ambient.environment
        || resolution.id != "layrs.structural"
        || resolution.version != "1"
        || resolution.digest != profile.host_policy.digest
        || resolution.allowed_methods != [ResolutionMethod::SelectTerm]
        || resolution.automatic_side_selection
        || resolution.combine_order != CombineOrder::TermIdAscii
        || resolution.manual_input != PermissionToggle::Forbidden
        || resolution.rename_resolution != PermissionToggle::Forbidden
        || [
            resolution.on_unavailable_lens,
            resolution.on_timeout,
            resolution.on_invalid_signature,
            resolution.on_digest_mismatch,
        ]
        .iter()
        .any(|action| *action != ResolutionFailureAction::Reject)
        || !(1..=256 * 1024 * 1024).contains(&limits.max_input_bytes)
        || !(1..=256 * 1024 * 1024).contains(&limits.max_output_bytes)
        || !(1..=100_000).contains(&limits.max_paths)
        || !(1..=128).contains(&limits.max_recursion_depth)
        || !(1..=100_000).contains(&limits.max_blocks)
        || !(1..=200_000).contains(&limits.max_segments)
    {
        return Err(invalid());
    }
    Ok(())
}

fn digest(domain: &str, value: &Value) -> V3StoreResult<ObjectId> {
    let bytes = serde_jcs::to_vec(value).map_err(|_| invalid())?;
    let mut hash = blake3::Hasher::new();
    hash.update(domain.as_bytes());
    hash.update(&[0]);
    hash.update(&bytes);
    ObjectId::parse(format!("blake3:{}", hash.finalize())).map_err(|_| invalid())
}
fn term_id(
    kind: &str,
    step: &StepId,
    path: &str,
    entry: Option<&TreeEntry>,
) -> V3StoreResult<ObjectId> {
    let placement = digest(
        "layrs-conflict-placement-v1",
        &json!({"path":path,"role":"primary"}),
    )?;
    let value = match entry {
        None => json!({"kind":"absent"}),
        Some(entry) => match entry.target() {
            TreeEntryTarget::File { file_id } => {
                json!({"kind":"file","objectId":file_id,"executable":entry.executable()})
            }
            _ => return Err(invalid()),
        },
    };
    digest(
        "layrs-conflict-term-v1",
        &json!({"termKind":kind,"provenance":{"kind":"step","stepId":step},"values":[{"placementId":placement,"value":value}]}),
    )
}
