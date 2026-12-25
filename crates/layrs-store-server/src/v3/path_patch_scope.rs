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
        let mut decisions = Vec::new();
        for change in &self.source.changes {
            let decision = if epoch_matches {
                repo.authorizer()
                    .authorize(&AuthorizationCheck {
                        principal: principal.clone(),
                        action: V3Action::ScopedPathWrite,
                        target: AuthorizationTarget::ScopedPath {
                            space_id: self.source.space_id.clone(),
                            base_step_id: self.source.base_step_id.clone(),
                            root_tree_id: self.root.clone(),
                            repo_path: change.path.clone(),
                        },
                        policy_set_id: authority.policy_set_id.clone(),
                        authorization_epoch: authority.authorization_epoch,
                    })
                    .await?
            } else {
                super::AuthorizationDecision::deny("authorization_epoch_changed")
            };
            decisions.push(layrs_sync::v3::AuthorizationDecision {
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
            });
        }
        Ok(decisions)
    }
}
