//! Immutable native policy admission. Policies are inert until an explicit root CAS.
use super::transaction_plan::{Checked, refuse};
use super::*;
use layrs_core::scm::{ObjectId, SpaceId};
use layrs_sync::v3::*;
use sqlx::{Postgres, Transaction};
use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
#[path = "transaction_policy_tests.rs"]
mod tests;

const MAX_POLICIES: usize = 32;
const MAX_OBJECT_BYTES: usize = 1024 * 1024;
const MAX_REQUEST_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct PreparedPolicies {
    pub products: Vec<(ProductEnvelope, PreparedCasObject)>,
    pub proposed: Option<(PolicySet, PreparedCasObject)>,
    pub availability: BTreeSet<ObjectId>,
    pub predecessors: BTreeSet<ObjectId>,
}
pub(crate) fn required(request: &SyncTransactionRequest) -> bool {
    request.policy_root_mutation.is_some()
        || request
            .products
            .iter()
            .any(|p| matches!(p, ProductEnvelope::Policy { .. }))
}
fn invalid() -> V3StoreError {
    V3StoreError::InvalidDescriptor("unsupported_or_invalid_policy_v1".into())
}
fn bad(e: impl std::fmt::Display) -> V3StoreError {
    V3StoreError::CorruptObject(e.to_string())
}
async fn object(
    repository: &PgV3Repository,
    space: &SpaceId,
    id: &ObjectId,
    kind: ObjectKind,
) -> V3StoreResult<Vec<u8>> {
    let descriptor = load_space_descriptor(repository.pool(), space, id).await?;
    if descriptor.kind != kind {
        return Err(V3StoreError::IdentityMismatch);
    }
    read_canonical_object(
        repository.cas().as_ref(),
        &descriptor,
        MAX_OBJECT_BYTES as u64,
    )
    .await
}

async fn validate_product(
    repository: &PgV3Repository,
    space: &SpaceId,
    product: &ProductEnvelope,
) -> V3StoreResult<Vec<ObjectId>> {
    product.validate_v3().map_err(bad)?;
    product.verify_identity().map_err(bad)?;
    let ProductEnvelope::Policy {
        record,
        depends_on_step_ids,
        depends_on_product_ids,
        previous_product_object_id,
        ..
    } = product
    else {
        return Err(invalid());
    };
    if record.space_id != *space || !depends_on_step_ids.is_empty() {
        return Err(invalid());
    }
    let mut dependencies = vec![record.rules_object_id.clone()];
    match previous_product_object_id.as_ref() {
        None if !depends_on_product_ids.is_empty() => return Err(invalid()),
        None => {}
        Some(previous) => {
            // A byte upload alone is insufficient: predecessor must be an already
            // admitted immutable Policy in this Space, never a same-batch claim.
            let admitted: Option<String> = sqlx::query_scalar("SELECT canonical_envelope_jcs FROM products WHERE space_id=$1 AND product_object_id=$2 AND product_kind='policy'")
                .bind(space.as_str()).bind(previous.as_str()).fetch_optional(repository.pool()).await?;
            let admitted = admitted.ok_or_else(invalid)?;
            let bytes = object(repository, space, previous, ObjectKind::Product).await?;
            if admitted.as_bytes() != bytes {
                return Err(V3StoreError::IdentityMismatch);
            }
            let parent: ProductEnvelope = serde_json::from_slice(&bytes).map_err(bad)?;
            validate_predecessor(product, &parent)?;
            dependencies.push(previous.clone());
        }
    }
    let bytes = object(
        repository,
        space,
        &record.rules_object_id,
        ObjectKind::Evidence,
    )
    .await?;
    let rules: NativePolicyRules = serde_json::from_slice(&bytes).map_err(bad)?;
    if serde_jcs::to_vec(&rules).map_err(bad)? != bytes {
        return Err(invalid());
    }
    // Evaluation validates every rule, including rules for unrelated principals/actions.
    rules
        .evaluate(
            &PrincipalId::parse("principal:policy-validation").expect("static principal"),
            "policy.administer",
        )
        .map_err(bad)?;
    dependencies.sort();
    dependencies.dedup();
    Ok(dependencies)
}

fn validate_predecessor(product: &ProductEnvelope, parent: &ProductEnvelope) -> V3StoreResult<()> {
    parent.validate_v3().map_err(bad)?;
    parent.verify_identity().map_err(bad)?;
    let (
        ProductEnvelope::Policy {
            record,
            previous_product_object_id,
            depends_on_product_ids,
            ..
        },
        ProductEnvelope::Policy { record: old, .. },
    ) = (product, parent)
    else {
        return Err(invalid());
    };
    let expected_logical = ProductLogicalId::parse(old.policy_id.as_str()).map_err(bad)?;
    if previous_product_object_id.as_ref() != Some(parent.object_id())
        || parent.object_id() == product.object_id()
        || record.space_id != old.space_id
        || record.policy_id != old.policy_id
        || record.version_id == old.version_id
        || depends_on_product_ids != &[expected_logical]
    {
        return Err(invalid());
    }
    Ok(())
}

/// A Policy without a predecessor, durable but not admitted yet.
pub(crate) struct FirstVersion {
    pub rules: PreparedCasObject,
    pub product: (ProductEnvelope, PreparedCasObject),
    pub entry: PolicyVersionEntry,
}

pub(crate) async fn first_version(
    cas: &dyn CatalogedCas,
    space: &SpaceId,
    policy_id: PolicyId,
    version_id: PolicyVersionId,
    rules: &SpacePolicyRules,
) -> V3StoreResult<FirstVersion> {
    let bytes = serde_jcs::to_vec(rules).map_err(bad)?;
    let rules_id = evidence_object_id(&bytes);
    let rules = cas
        .store_canonical(ObjectKind::Evidence, rules_id.clone(), bytes)
        .await?;
    let product = ProductEnvelope::Policy {
        product_id: policy_id.clone(),
        product_object_id: unset_object_id(),
        depends_on_step_ids: vec![],
        depends_on_product_ids: vec![],
        previous_product_object_id: Nullable::null(),
        record: PolicyRecord {
            schema_version: PolicySchemaVersion::V1,
            policy_id: policy_id.clone(),
            version_id: version_id.clone(),
            space_id: space.clone(),
            rules_object_id: rules_id.clone(),
            created_at: collaboration::now()?,
        },
    };
    let product = product.identified().map_err(bad)?;
    product.validate_v3().map_err(bad)?;
    let id = product.object_id().clone();
    let bytes = product.canonical_bytes().map_err(bad)?;
    let object = cas
        .store_canonical(ObjectKind::Product, id.clone(), bytes)
        .await?;
    Ok(FirstVersion {
        rules,
        product: (product, object),
        entry: PolicyVersionEntry {
            policy_id,
            policy_version_id: version_id,
            policy_product_object_id: id,
            dependency_object_ids: vec![rules_id],
        },
    })
}

/// The set of `versions`, durable but not admitted yet.
pub(crate) async fn policy_set(
    cas: &dyn CatalogedCas,
    space: &SpaceId,
    mut versions: Vec<PolicyVersionEntry>,
) -> V3StoreResult<(PolicySet, PreparedCasObject)> {
    versions.sort_by(|a, b| a.policy_id.as_str().cmp(b.policy_id.as_str()));
    if versions.len() > MAX_POLICIES {
        return Err(V3StoreError::InvalidDescriptor(
            "policy_member_limit".into(),
        ));
    }
    let mut set = PolicySet {
        schema_version: PolicySetSchemaVersion::V1,
        policy_set_id: unset_object_id(),
        space_id: space.clone(),
        policy_versions: versions,
    };
    set.policy_set_id = set.computed_id().map_err(bad)?;
    let bytes = serde_jcs::to_vec(&set).map_err(bad)?;
    let object = cas
        .store_canonical(ObjectKind::PolicySet, set.policy_set_id.clone(), bytes)
        .await?;
    Ok((set, object))
}

/// What a record holds until its identity is computed.
pub(crate) fn unset_object_id() -> ObjectId {
    ObjectId::parse(format!("blake3:{}", "0".repeat(64))).expect("typed ObjectId")
}

impl PreparedPolicies {
    async fn validate(
        &mut self,
        repository: &PgV3Repository,
        space: &SpaceId,
        product: &ProductEnvelope,
    ) -> V3StoreResult<Vec<ObjectId>> {
        let dependencies = validate_product(repository, space, product).await?;
        self.availability.extend(dependencies.iter().cloned());
        if let ProductEnvelope::Policy {
            previous_product_object_id,
            ..
        } = product
        {
            self.predecessors
                .extend(previous_product_object_id.as_ref().cloned());
        }
        Ok(dependencies)
    }

    /// The Product of a set entry: one of this request, or a stored one, which
    /// is admitted with the set.
    async fn entry_product(
        &mut self,
        repository: &PgV3Repository,
        space: &SpaceId,
        id: &ObjectId,
        total: &mut usize,
    ) -> V3StoreResult<ProductEnvelope> {
        if let Some((product, _)) = self.products.iter().find(|(p, _)| p.object_id() == id) {
            return Ok(product.clone());
        }
        let descriptor = load_space_descriptor(repository.pool(), space, id).await?;
        let bytes = object(repository, space, id, ObjectKind::Product).await?;
        *total += bytes.len();
        if *total > MAX_REQUEST_BYTES {
            return Err(invalid());
        }
        let product: ProductEnvelope = serde_json::from_slice(&bytes).map_err(bad)?;
        if product.object_id() != id {
            return Err(V3StoreError::IdentityMismatch);
        }
        self.availability.insert(id.clone());
        let prepared = repository.cas().verify_existing(&descriptor).await?;
        self.products.push((product.clone(), prepared));
        Ok(product)
    }
}

pub(crate) async fn prepare(
    repository: &PgV3Repository,
    request: &SyncTransactionRequest,
) -> V3StoreResult<PreparedPolicies> {
    let space = &request.space_id;
    let mut result = PreparedPolicies::default();
    let mut total = 0usize;
    for product in &request.products {
        if !matches!(product, ProductEnvelope::Policy { .. }) {
            continue;
        }
        if result.products.len() >= MAX_POLICIES {
            return Err(invalid());
        }
        result.validate(repository, space, product).await?;
        let bytes = product.canonical_bytes().map_err(bad)?;
        total += bytes.len();
        if bytes.len() > MAX_OBJECT_BYTES || total > MAX_REQUEST_BYTES {
            return Err(invalid());
        }
        let prepared = repository
            .cas()
            .store_canonical(ObjectKind::Product, product.object_id().clone(), bytes)
            .await?;
        result.products.push((product.clone(), prepared));
    }
    if let Some(mutation) = &request.policy_root_mutation {
        let set = proposed_set(repository, space, mutation, &mut result).await?;
        for entry in &set.policy_versions {
            let id = &entry.policy_product_object_id;
            let product = result
                .entry_product(repository, space, id, &mut total)
                .await?;
            let dependencies = result.validate(repository, space, &product).await?;
            let ProductEnvelope::Policy { record, .. } = &product else {
                return Err(invalid());
            };
            if record.policy_id != entry.policy_id
                || record.version_id != entry.policy_version_id
                || entry.dependency_object_ids != dependencies
            {
                return Err(invalid());
            }
        }
        let bytes = serde_jcs::to_vec(&set).map_err(bad)?;
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(invalid());
        }
        let prepared = repository
            .cas()
            .store_canonical(ObjectKind::PolicySet, set.policy_set_id.clone(), bytes)
            .await?;
        result.proposed = Some((set, prepared));
    }
    let products = &mut result.products;
    products.sort_by(|a, b| a.0.object_id().cmp(b.0.object_id()));
    products.dedup_by(|a, b| a.0.object_id() == b.0.object_id());
    Ok(result)
}

async fn proposed_set(
    repository: &PgV3Repository,
    space: &SpaceId,
    mutation: &PolicyRootMutation,
    result: &mut PreparedPolicies,
) -> V3StoreResult<PolicySet> {
    let set = match &mutation.proposed_policy_set {
        ProposedPolicySet::Inline { policy_set } => policy_set.clone(),
        ProposedPolicySet::Stored { policy_set_id } => {
            let bytes = object(repository, space, policy_set_id, ObjectKind::PolicySet).await?;
            let set: PolicySet = serde_json::from_slice(&bytes).map_err(bad)?;
            if set.policy_set_id != *policy_set_id {
                return Err(V3StoreError::IdentityMismatch);
            }
            result.availability.insert(policy_set_id.clone());
            set
        }
    };
    set.validate_v3().map_err(bad)?;
    if set.space_id != *space
        || set.computed_id().map_err(bad)? != set.policy_set_id
        || set.policy_versions.len() > MAX_POLICIES
    {
        return Err(invalid());
    }
    Ok(set)
}

pub(crate) async fn recheck(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    prepared: &PreparedPolicies,
) -> Checked {
    let logical: BTreeSet<_> = prepared
        .products
        .iter()
        .map(|(p, _)| p.logical_id())
        .collect();
    for id in logical {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,5))")
            .bind(format!("product:{id}"))
            .execute(&mut **tx)
            .await?;
        let wrong: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE logical_id=$1 AND (space_id<>$2 OR product_kind<>'policy'))").bind(id).bind(space.as_str()).fetch_one(&mut **tx).await?;
        if wrong {
            return Err(refuse(
                RejectionCode::DuplicateIdentity,
                "Policy logical identity belongs to another Space or kind",
            ));
        }
    }
    for id in &prepared.availability {
        let found: Option<String> = sqlx::query_scalar("SELECT a.object_id FROM space_object_availability a JOIN canonical_objects o USING(object_id) WHERE a.space_id=$1 AND a.object_id=$2 AND a.availability_state='available' AND o.verification_state='verified' FOR SHARE OF a,o").bind(space.as_str()).bind(id.as_str()).fetch_optional(&mut **tx).await?;
        if found.is_none() {
            return Err(refuse(
                RejectionCode::MissingObject,
                "Policy dependency became unavailable",
            ));
        }
    }
    for id in &prepared.predecessors {
        // Products are immutable to the runtime role. The surrounding CAS budget
        // lock excludes GC, and the dependency FK protects insertion atomically.
        // FOR SHARE would require granting UPDATE on immutable Product rows.
        let found: Option<String> = sqlx::query_scalar("SELECT product_object_id FROM products WHERE space_id=$1 AND product_object_id=$2 AND product_kind='policy'")
            .bind(space.as_str()).bind(id.as_str()).fetch_optional(&mut **tx).await?;
        if found.is_none() {
            return Err(refuse(
                RejectionCode::MissingObject,
                "Policy predecessor is no longer admitted",
            ));
        }
    }
    let mut versions = BTreeMap::new();
    for (product, _) in &prepared.products {
        let ProductEnvelope::Policy { record, .. } = product else {
            return Err(invalid().into());
        };
        let key = (record.policy_id.clone(), record.version_id.clone());
        if versions
            .insert(key, product.object_id())
            .is_some_and(|old| old != product.object_id())
        {
            return Err(refuse(
                RejectionCode::DuplicateIdentity,
                "Policy version is bound to two immutable Products",
            ));
        }
        let conflict: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM products WHERE space_id=$1 AND product_kind='policy' AND logical_id=$2 AND product_object_id<>$3 AND canonical_envelope_jcs::jsonb->'record'->>'versionId'=$4)").bind(space.as_str()).bind(record.policy_id.as_str()).bind(product.object_id().as_str()).bind(record.version_id.as_str()).fetch_one(&mut **tx).await?;
        if conflict {
            return Err(refuse(
                RejectionCode::DuplicateIdentity,
                "Policy version already identifies another immutable Product",
            ));
        }
    }
    Ok(())
}

pub(crate) async fn install(
    tx: &mut Transaction<'_, Postgres>,
    catalog: &PgCatalogStore,
    space: &SpaceId,
    prepared: &PreparedPolicies,
) -> V3StoreResult<Vec<ProductRoot>> {
    let mut accepted = Vec::new();
    for (product, object) in &prepared.products {
        catalog.install(tx, space, &[object]).await?;
        let inserted = sqlx::query("INSERT INTO products(product_object_id,space_id,product_kind,logical_id,canonical_envelope_jcs) VALUES($1,$2,'policy',$3,$4) ON CONFLICT DO NOTHING").bind(product.object_id().as_str()).bind(space.as_str()).bind(product.logical_id()).bind(serde_jcs::to_string(product).map_err(bad)?).execute(&mut **tx).await?.rows_affected() == 1;
        let ProductEnvelope::Policy {
            product_id,
            record,
            previous_product_object_id,
            ..
        } = product
        else {
            return Err(invalid());
        };
        sqlx::query("INSERT INTO canonical_object_edges(source_object_id,ordinal,edge_kind,target_object_id) VALUES($1,0,'policy_dependency',$2) ON CONFLICT DO NOTHING").bind(product.object_id().as_str()).bind(record.rules_object_id.as_str()).execute(&mut **tx).await?;
        if let Some(previous) = previous_product_object_id.as_ref() {
            sqlx::query("INSERT INTO canonical_object_edges(source_object_id,ordinal,edge_kind,target_object_id) VALUES($1,1,'policy_dependency',$2) ON CONFLICT DO NOTHING")
                .bind(product.object_id().as_str()).bind(previous.as_str()).execute(&mut **tx).await?;
            sqlx::query("INSERT INTO product_dependencies(space_id,product_object_id,ordinal,dependency_product_object_id) VALUES($1,$2,0,$3) ON CONFLICT DO NOTHING")
                .bind(space.as_str()).bind(product.object_id().as_str()).bind(previous.as_str()).execute(&mut **tx).await?;
        }
        if inserted {
            accepted.push(ProductRoot::Policy {
                logical_id: product_id.clone(),
                object_id: product.object_id().clone(),
            });
        }
    }
    if let Some((set, object)) = &prepared.proposed {
        catalog.install(tx, space, &[object]).await?;
        sqlx::query("INSERT INTO policy_sets(policy_set_id,space_id,canonical_record_jcs) VALUES($1,$2,$3) ON CONFLICT DO NOTHING").bind(set.policy_set_id.as_str()).bind(space.as_str()).bind(serde_jcs::to_string(set).map_err(bad)?).execute(&mut **tx).await?;
        for (ordinal, entry) in set.policy_versions.iter().enumerate() {
            sqlx::query("INSERT INTO policy_set_entries(space_id,policy_set_id,ordinal,policy_id,policy_version_id,policy_product_object_id,dependency_object_ids_jcs) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING").bind(space.as_str()).bind(set.policy_set_id.as_str()).bind(ordinal as i32).bind(entry.policy_id.as_str()).bind(entry.policy_version_id.as_str()).bind(entry.policy_product_object_id.as_str()).bind(serde_jcs::to_string(&entry.dependency_object_ids).map_err(bad)?).execute(&mut **tx).await?;
        }
    }
    accepted.sort();
    Ok(accepted)
}

/// Puts the Space under an admitted `set`, from `epoch` on.
pub(crate) async fn set_root(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    epoch: u64,
    set: &ObjectId,
) -> V3StoreResult<()> {
    let epoch = i64_from_u64(epoch)?;
    sqlx::query("INSERT INTO policy_root_history(space_id,authorization_epoch,policy_set_id) VALUES($1,$2,$3)")
        .bind(space.as_str()).bind(epoch).bind(set.as_str()).execute(&mut **tx).await?;
    sqlx::query(
        "UPDATE spaces SET current_policy_set_id=$2,authorization_epoch=$3 WHERE space_id=$1",
    )
    .bind(space.as_str())
    .bind(set.as_str())
    .bind(epoch)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
