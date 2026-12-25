//! What a transaction checks again under its locks.
use super::prepare::{Content, Prepared};
use super::*;
use crate::v3::collaboration::{PgCollaborationStore, gates};
use crate::v3::observations::assertions;
use crate::v3::{space_access, transaction_products};

impl PgTransactionStore {
    /// Refuses content that another transaction made invalid, and holds every
    /// object it needs until the transaction ends.
    pub(super) async fn recheck(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        submission: Submission<'_>,
        reviewers: &BTreeSet<String>,
        prepared: &mut Prepared,
    ) -> V3StoreResult<()> {
        let space = &submission.request.space_id;
        if let Ok(content) = &mut prepared.content {
            let checked = self
                .recheck_content(tx, submission, reviewers, &prepared.authority, content)
                .await;
            if let Err(rejection) = decided(checked)? {
                prepared.content = Err(rejection);
            }
        }
        let mut policy_objects = BTreeSet::from([&prepared.authority.policy_set_id]);
        for entry in &prepared.policy.policy_versions {
            policy_objects.insert(&entry.policy_product_object_id);
            policy_objects.extend(&entry.dependency_object_ids);
        }
        if !lock_available(tx, space, policy_objects).await? {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        if let Ok(content) = &prepared.content {
            if !lock_available(tx, space, content.closure.objects.keys()).await? {
                return Err(V3StoreError::NotFound);
            }
        }
        Ok(())
    }

    async fn recheck_content(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        submission: Submission<'_>,
        reviewers: &BTreeSet<String>,
        authority: &SpaceAuthority,
        content: &mut Content,
    ) -> Checked {
        let Submission {
            principal,
            request,
            scope,
        } = submission;
        let space = &request.space_id;
        check_administrator(tx, principal, request).await?;
        assertions::recheck(tx, principal, space, &mut content.assertions).await?;
        transaction_products::recheck_products(&self.repository, tx, space, &mut content.products)
            .await?;
        transaction_policy::recheck(tx, space, &content.policies).await?;
        let cas = self.repository.cas();
        if let Some(view) = &content.view {
            let layers = &view.planned.layers;
            if let Some(binding) = scope.and_then(|scope| scope.integration.as_ref()) {
                if layers.len() != 1 {
                    return Err(V3StoreError::InvalidCapability.into());
                }
                gates::enforce_conflicts(tx, authority, &binding.layer_id, &binding.step_id)
                    .await?;
                PgCollaborationStore::new(self.repository.clone())
                    .enforce_scoped_candidate_gates(tx, authority, binding, reviewers)
                    .await?;
            } else {
                gates::enforce(cas.as_ref(), tx, authority, layers, reviewers).await?;
            }
        }
        for product in content.products.iter().filter(|product| !product.existing) {
            if let ProductEnvelope::Release { record, .. } = &product.envelope {
                let target = record.target_step_id();
                gates::enforce_release(cas.as_ref(), tx, authority, target, reviewers).await?;
            }
        }
        Ok(())
    }
}

async fn check_administrator(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    request: &SyncTransactionRequest,
) -> Checked {
    let permitted = if transaction_choose::required(request) {
        transaction_choose::administrator(tx, principal, &request.space_id).await?
    } else if transaction_policy::required(request) {
        space_access::workspace_administrator(&mut **tx, principal, &request.space_id).await?
    } else {
        true
    };
    if !permitted {
        return Err(refuse(
            RejectionCode::PermissionDenied,
            "administrative transaction requires the active project administrator role",
        ));
    }
    Ok(())
}

/// Holds distinct objects verified and available until the transaction ends;
/// false if one of them is not.
async fn lock_available<'a>(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    objects: impl IntoIterator<Item = &'a ObjectId>,
) -> V3StoreResult<bool> {
    let objects: Vec<_> = objects.into_iter().map(ObjectId::as_str).collect();
    let locked = sqlx::query("SELECT a.object_id FROM space_object_availability a JOIN canonical_objects o ON o.object_id=a.object_id WHERE a.space_id=$1 AND a.object_id=ANY($2) AND a.availability_state='available' AND o.verification_state='verified' ORDER BY a.object_id FOR SHARE OF a,o")
        .bind(space.as_str()).bind(&objects).fetch_all(&mut **tx).await?;
    Ok(locked.len() == objects.len())
}
