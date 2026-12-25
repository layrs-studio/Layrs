use super::*;
use crate::v3::transaction_policy::{self, PreparedPolicies, first_version, policy_set};
use layrs_sync::v3::*;
use types::invalid;

pub(super) struct PreparedMemberGrant {
    authority: SpaceAuthority,
    request: GrantMemberRequest,
    rules_object: PreparedCasObject,
    policies: PreparedPolicies,
}
impl PgCollaborationStore {
    pub async fn grant_member(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
        request: GrantMemberRequest,
    ) -> V3StoreResult<serde_json::Value> {
        let prepared = self.prepare_member_grant(principal, space, request).await?;
        let mut tx = self.lock_member_grant(principal, space, &prepared).await?;
        let result = self
            .install_member_grant(&mut tx, principal, space, &prepared)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
    pub(super) async fn prepare_member_grant(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
        request: GrantMemberRequest,
    ) -> V3StoreResult<PreparedMemberGrant> {
        let authority = self
            .authority(principal, space, V3Action::AdministerPolicy)
            .await?;
        self.require_shared_team_context(space).await?;
        if request.principal_id == principal.principal_id
            && !matches!(request.role, MemberRole::ReleaseManager)
        {
            return Err(invalid("cannot_change_own_membership"));
        }
        let policy_id: PolicyId = parse(key_id(
            "policy",
            principal,
            space,
            request.principal_id.as_str(),
        ))?;
        let rules = SpacePolicyRules {
            schema_version: SpacePolicyRulesVersion::V1,
            rules: vec![SpacePolicyRule {
                effect: if matches!(request.role, MemberRole::Revoked) {
                    RuleEffect::Deny
                } else {
                    RuleEffect::Allow
                },
                principal_ids: vec![request.principal_id.clone()],
                actions: member_actions(request.role)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            }],
        };
        let version_id: PolicyVersionId = parse(format!(
            "policy-version:{}",
            digest(&(space, &request, authority.authorization_epoch))?
        ))?;
        let cas = self.repository.cas();
        let version =
            first_version(cas.as_ref(), space, policy_id.clone(), version_id, &rules).await?;
        let original: String = sqlx::query_scalar(
            "SELECT canonical_record_jcs FROM policy_sets WHERE policy_set_id=$1",
        )
        .bind(authority.policy_set_id.as_str())
        .fetch_one(self.repository.pool())
        .await?;
        let original: PolicySet = serde_json::from_str(&original).map_err(bad)?;
        let mut versions = original.policy_versions;
        versions.retain(|entry| entry.policy_id != policy_id);
        versions.push(version.entry);
        let set = policy_set(cas.as_ref(), space, versions).await?;
        Ok(PreparedMemberGrant {
            authority,
            request,
            rules_object: version.rules,
            policies: PreparedPolicies {
                products: vec![version.product],
                proposed: Some(set),
                ..Default::default()
            },
        })
    }
    pub(super) async fn lock_member_grant<'a>(
        &'a self,
        principal: &PrincipalContext,
        space: &SpaceId,
        prepared: &PreparedMemberGrant,
    ) -> V3StoreResult<Transaction<'a, Postgres>> {
        let PreparedMemberGrant {
            authority, request, ..
        } = prepared;
        // Match transaction lock order: Principal/membership before Space.
        let _budget_writer = self.repository.cas_budget_writer().await;
        let mut tx = self.repository.pool().begin().await?;
        self.repository.lock_cas_budget(&mut tx).await?;
        let kind:Option<String>=sqlx::query_scalar("SELECT principal_kind FROM principals WHERE principal_id=$1 AND deployment_id=$2 AND status='active' FOR SHARE").bind(request.principal_id.as_str()).bind(&principal.deployment_id).fetch_optional(&mut *tx).await?;
        let kind = kind.ok_or(V3StoreError::NotFound)?;
        if matches!(request.role, MemberRole::Automation) && kind != "service"
            || matches!(request.role, MemberRole::Member) && kind == "service"
        {
            return Err(invalid("membership_role_kind_mismatch"));
        }
        super::super::transaction_store::lock_identity(&mut tx, principal, space).await?;
        sqlx::query("SELECT m.principal_id FROM workspace_memberships m JOIN spaces s USING(workspace_id) WHERE s.space_id=$1 AND m.principal_id=$2 FOR UPDATE OF m").bind(space.as_str()).bind(request.principal_id.as_str()).fetch_optional(&mut *tx).await?;
        let row=sqlx::query("SELECT workspace_id,current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1 FOR UPDATE").bind(space.as_str()).fetch_one(&mut *tx).await?;
        if row.get::<String, _>("current_policy_set_id") != authority.policy_set_id.as_str()
            || row.get::<i64, _>("authorization_epoch") != authority.authorization_epoch as i64
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        let workspace: String = row.get("workspace_id");
        if !super::super::space_access::workspace_administrator(&mut *tx, principal, space).await? {
            return Err(V3StoreError::InvalidCapability);
        }
        super::super::policy_management::require_managed(
            &self.repository,
            &mut tx,
            space,
            &authority.policy_set_id,
        )
        .await?;
        let owner:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspace_memberships WHERE workspace_id=$1 AND principal_id=$2 AND role='owner')").bind(&workspace).bind(request.principal_id.as_str()).fetch_one(&mut *tx).await?;
        if owner
            && !(request.principal_id == principal.principal_id
                && matches!(request.role, MemberRole::ReleaseManager))
        {
            return Err(invalid("cannot_change_workspace_owner"));
        }
        // This API changes one Space policy. Never revoke or reactivate a
        // workspace-wide membership as a side effect of a per-Space grant.
        let membership: Option<String> = sqlx::query_scalar(
            "SELECT state FROM workspace_memberships WHERE workspace_id=$1 AND principal_id=$2",
        )
        .bind(&workspace)
        .bind(request.principal_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        if membership.as_deref().is_some_and(|state| state != "active")
            && !matches!(request.role, MemberRole::Revoked)
        {
            return Err(invalid("workspace_membership_not_active"));
        }
        if membership.is_none() && !matches!(request.role, MemberRole::Revoked) {
            sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) VALUES($1,$2,'member','active')").bind(&workspace).bind(request.principal_id.as_str()).execute(&mut *tx).await?;
        }
        Ok(tx)
    }
    pub(super) async fn install_member_grant(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        principal: &PrincipalContext,
        space: &SpaceId,
        prepared: &PreparedMemberGrant,
    ) -> V3StoreResult<serde_json::Value> {
        let PreparedMemberGrant {
            authority,
            request,
            rules_object,
            policies,
        } = prepared;
        super::super::policy_management::require_managed(
            &self.repository,
            tx,
            space,
            &authority.policy_set_id,
        )
        .await?;
        let (set, _) = policies.proposed.as_ref().expect("a grant proposes a set");
        let epoch = authority.authorization_epoch + 1;
        let catalog = PgCatalogStore::new(self.repository.clone());
        catalog.install(tx, space, &[rules_object]).await?;
        transaction_policy::install(tx, &catalog, space, policies).await?;
        transaction_policy::set_root(tx, space, epoch, &set.policy_set_id).await?;
        self.notify(
            tx,
            principal,
            space,
            "membership.changed",
            request.principal_id.as_str(),
            &rules_object.descriptor.object_id,
        )
        .await?;

        Ok(
            serde_json::json!({"principalId":request.principal_id,"role":request.role,"policySetId":set.policy_set_id,"authorizationEpoch":epoch}),
        )
    }
}

pub(super) fn member_actions(role: MemberRole) -> Vec<&'static str> {
    match role {
        MemberRole::Member => vec![
            "space.bootstrap",
            "object.plan_upload",
            "object.complete_upload",
            "object.plan_fetch",
            "object.fetch",
            "event.read",
            "transaction.apply",
            "review.read",
            "review.write",
            "review.approve",
            "release.read",
        ],
        MemberRole::Auditor => vec![
            "release.read",
            "space.bootstrap",
            "object.plan_fetch",
            "object.fetch",
            "event.read",
            "review.read",
        ],
        MemberRole::Automation => vec![
            "release.read",
            "space.bootstrap",
            "object.plan_fetch",
            "object.fetch",
            "event.read",
            "proof.run",
        ],
        MemberRole::ReleaseManager => vec![
            "space.bootstrap",
            "object.plan_fetch",
            "object.fetch",
            "event.read",
            "release.read",
            "release.publish",
            "release.revoke",
        ],
        MemberRole::Revoked => vec![
            "space.bootstrap",
            "object.plan_upload",
            "object.complete_upload",
            "object.plan_fetch",
            "object.fetch",
            "event.read",
            "transaction.apply",
            "review.read",
            "review.write",
            "review.approve",
            "proof.run",
            "policy.administer",
            "audit.read_evidence",
            "release.read",
            "release.publish",
            "release.revoke",
        ],
    }
}
