//! Unforgeable in-process proof produced only by canonical patch preparation.
use super::*;
use layrs_core::scm::{ObjectId, TreeId};
use layrs_sync::v3::*;

pub(crate) struct ScopedPatch {
    pub(super) source: ScopedPathPatchRequest,
    pub(super) identity: PatchIdentity,
    pub(super) root: TreeId,
    pub(super) transaction_digest: ObjectId,
    /// Set for a patch that only proposes its Step for a review.
    pub(super) candidate_id: Option<String>,
    pub(super) integration: Option<ScopedIntegrationBinding>,
}

/// What the transaction of a patch is recorded under.
#[derive(Clone)]
pub(super) struct PatchIdentity {
    pub client_id: ClientId,
    pub idempotency_key: IdempotencyKey,
}

pub(crate) struct ScopedIntegrationBinding {
    pub review_id: String,
    pub candidate_id: String,
    pub step_id: layrs_core::scm::StepId,
    pub layer_id: layrs_core::scm::LayerId,
}

impl ScopedPatch {
    pub(crate) async fn decisions(
        &self,
        repo: &PgV3Repository,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        request: &SyncTransactionRequest,
        versions: &[PolicyVersionId],
    ) -> V3StoreResult<Vec<layrs_sync::v3::AuthorizationDecision>> {
        if request.request_digest != self.transaction_digest
            || request.space_id != self.source.space_id
            || request.client_id != self.identity.client_id
            || request.idempotency_key != self.identity.idempotency_key
        {
            return Err(V3StoreError::InvalidCapability);
        }
        let epoch_matches = authority.policy_set_id == self.source.expected_policy_set_id
            && authority.authorization_epoch == self.source.expected_authorization_epoch;
        let paths = self.source.changes.iter().map(|change| &change.path);
        let decided = if epoch_matches {
            let base = (&self.source.base_step_id, &self.root);
            let write = V3Action::ScopedPathWrite;
            let checks = paths.map(|path| authority.check_path(principal, write, base, path));
            let checks: Vec<_> = checks.collect();
            repo.authorizer().authorize_all(&checks).await?
        } else {
            paths
                .map(|_| super::AuthorizationDecision::deny("authorization_epoch_changed"))
                .collect()
        };
        let decisions = self.source.changes.iter().zip(decided);
        Ok(decisions
            .map(|(change, decision)| layrs_sync::v3::AuthorizationDecision {
                action: "transaction.apply".into(),
                scope: AuthorizationScope::Path {
                    root: AuthorizationRoot::Step {
                        step_id: self.source.base_step_id.clone(),
                    },
                    repo_path: change.path.clone(),
                },
                allowed: decision.allowed,
                policy_version_ids: versions.to_vec(),
                reason_code: decision.reason_code,
            })
            .collect())
    }
}
