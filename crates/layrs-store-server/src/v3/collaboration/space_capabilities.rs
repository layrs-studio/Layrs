//! UI capability summary for one Space.
//!
//! This is a presentation hint, never an authorization: every mutation still
//! runs its own check and the answer can be stale as soon as it is returned.
//! Each flag is computed from the predicates the corresponding handler uses
//! (`authority`/`scoped_authority` decisions, `space_access` and
//! `policy_management::managed`), so the hint cannot silently diverge.
//! Conditions that depend on the target object (review version, candidate
//! paths, Layer protection gates, trusted runners) are evaluated only when the
//! action runs and are not represented here.
use super::*;
use crate::v3::space_access::{
    full_access, human_principal, service_principal, workspace_administrator,
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceCapabilities {
    pub schema_version: &'static str,
    pub space_id: SpaceId,
    pub context_id: String,
    pub context_kind: String,
    /// Flags are valid for this epoch; any policy change increments it.
    pub authorization_epoch: u64,
    pub access: SpaceAccess,
    pub capabilities: SpaceCapabilityFlags,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceCapabilityFlags {
    /// `GET bootstrap`: `space.bootstrap` granted (restricted principals pass).
    pub open: bool,
    /// Projection pages: `ReadProjection` granted at Space level.
    pub browse_files: bool,
    /// Whole-Space transactions (publication, integration): `transaction.apply`, full access.
    pub apply_changes: bool,
    /// Review list/detail/notifications: `review.read`, full access.
    pub read_reviews: bool,
    /// Propose a review or a new version, comment: `review.write`, full access.
    pub propose_reviews: bool,
    /// Approve/request changes: `review.approve`, full access, human principal.
    pub decide_reviews: bool,
    /// Integrating an approved review is a transaction: same predicate as
    /// `apply_changes`; Layer protection gates are evaluated at integration.
    pub integrate_reviews: bool,
    /// Scoped (path-bound) reviews: Space-level grant only; candidate paths
    /// are checked per review.
    pub read_scoped_reviews: bool,
    pub propose_scoped_reviews: bool,
    /// Scoped approve/request changes: `review.approve` grant, human principal.
    pub decide_scoped_reviews: bool,
    /// Scoped integration target: `review.write` grant; path writes checked then.
    pub integrate_scoped_reviews: bool,
    /// Grant/revoke members: `policy.administer` full access, Workspace
    /// owner/administrator and a managed policy root.
    pub manage_members: bool,
    /// Create/edit/archive Teams: same predicate as `manage_members`.
    pub manage_teams: bool,
    /// Create/revoke invitations: same predicate as `manage_members`.
    pub manage_invitations: bool,
    /// Policy management state and policy transactions: `policy.administer`
    /// full access and Workspace owner/administrator or project creator.
    pub manage_policy: bool,
    /// Webhooks: `policy.administer`, full access.
    pub manage_webhooks: bool,
    /// Layer protection configuration: `policy.administer`, full access.
    pub configure_protection: bool,
    pub read_releases: bool,
    pub publish_releases: bool,
    pub revoke_releases: bool,
    /// Run list/detail: `space.bootstrap`, full access.
    pub read_runs: bool,
    /// Register/execute proof runs: `proof.run`, full access, service principal.
    pub run_proofs: bool,
}

impl PgCollaborationStore {
    /// Returns `NotFound` both for a missing Space and for a Space the caller
    /// cannot open, so the endpoint is not an existence oracle.
    pub async fn space_capabilities(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
    ) -> V3StoreResult<SpaceCapabilities> {
        let current = self.current_authority(space).await?;
        let authority = &current;
        let open = self
            .decide(principal, authority, V3Action::Bootstrap)
            .await?;
        if !open.allowed {
            return Err(V3StoreError::NotFound);
        }
        let access = SpaceAccess::from_open_decision(&open);
        let full = full_access(&open);
        let actions = [
            V3Action::ApplyTransaction,
            V3Action::AdministerPolicy,
            V3Action::ReadProjection,
            V3Action::ReadReviews,
            V3Action::WriteReviews,
            V3Action::ApproveReview,
            V3Action::ScopedReviewRead,
            V3Action::ScopedReviewWrite,
            V3Action::ScopedReviewApprove,
            V3Action::ReadReleases,
            V3Action::PublishRelease,
            V3Action::RevokeRelease,
            V3Action::RunProof,
        ];
        let checks = actions.map(|action| authority.check(principal, action));
        let decisions = self.repository.authorizer().authorize_all(&checks).await?;
        let [
            apply_changes,
            administer,
            browse_files,
            read_reviews,
            propose_reviews,
            decide_reviews,
            read_scoped_reviews,
            propose_scoped_reviews,
            decide_scoped_reviews,
            read_releases,
            publish_releases,
            revoke_releases,
            run_proofs,
        ] = decisions.as_slice()
        else {
            return Err(V3StoreError::InvalidCapability);
        };
        let (apply_changes, administer) = (full_access(apply_changes), full_access(administer));
        let mut tx = self.repository.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await?;
        let human = human_principal(&mut *tx, principal).await?;
        let service = service_principal(&mut *tx, principal).await?;
        let context = sqlx::query("SELECT w.workspace_id,COALESCE(c.kind,'organisation') AS kind FROM spaces s JOIN workspaces w USING(workspace_id) LEFT JOIN layrs_collaboration.workspace_contexts c USING(workspace_id) WHERE s.space_id=$1")
            .bind(space.as_str()).fetch_one(&mut *tx).await?;
        let context_id: String = context.get("workspace_id");
        let context_kind: String = context.get("kind");
        let administrator =
            administer && workspace_administrator(&mut *tx, principal, space).await?;
        let managed = administrator
            && super::super::policy_management::managed(
                &self.repository,
                &mut tx,
                space,
                &authority.policy_set_id,
            )
            .await?;
        tx.commit().await?;
        let capabilities = SpaceCapabilityFlags {
            open: true,
            browse_files: browse_files.allowed,
            apply_changes,
            read_reviews: full_access(read_reviews),
            propose_reviews: full_access(propose_reviews),
            decide_reviews: human && full_access(decide_reviews),
            integrate_reviews: apply_changes,
            read_scoped_reviews: read_scoped_reviews.allowed,
            propose_scoped_reviews: propose_scoped_reviews.allowed,
            decide_scoped_reviews: human && decide_scoped_reviews.allowed,
            integrate_scoped_reviews: propose_scoped_reviews.allowed,
            manage_members: managed && context_kind != "personal",
            manage_teams: managed && context_kind != "personal",
            manage_invitations: managed && context_kind != "personal",
            manage_policy: administrator,
            manage_webhooks: administer,
            configure_protection: administer,
            read_releases: full_access(read_releases),
            publish_releases: full_access(publish_releases),
            revoke_releases: full_access(revoke_releases),
            read_runs: full,
            run_proofs: service && full_access(run_proofs),
        };
        Ok(SpaceCapabilities {
            schema_version: "layrs.space-capabilities.v1",
            space_id: space.clone(),
            context_id,
            context_kind,
            authorization_epoch: authority.authorization_epoch,
            access,
            capabilities,
        })
    }
}
