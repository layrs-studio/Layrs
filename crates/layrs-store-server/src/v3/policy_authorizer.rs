//! Bounded, explicit whole-Space authorization for native self-hosting.
use super::{
    AuthorizationCheck, AuthorizationDecision, AuthorizationTarget, CatalogedCas, PolicyAuthorizer,
    V3Action, V3StoreError, V3StoreResult, load_space_descriptor, read_canonical_object,
    service_io::load_policy_descriptors,
};
use async_trait::async_trait;
use layrs_core::scm::{ObjectId, SpaceId};
use layrs_sync::v3::{NativePolicyRules, RuleEffect};
use layrs_sync::v3::{ObjectDescriptor, ObjectKind, PolicySet, ProductEnvelope};
#[cfg(test)]
use layrs_sync::v3::{PrincipalId, SpacePolicyRule, SpacePolicyRules, SpacePolicyRulesVersion};
use sqlx::{PgPool, Row};
use std::{collections::BTreeMap, sync::Arc};
#[cfg(test)]
#[path = "policy_authorizer_scoped_tests.rs"]
mod scoped_tests;

#[derive(Clone)]
pub struct PgPolicyAuthorizer {
    pool: PgPool,
    cas: Arc<dyn CatalogedCas>,
}
impl PgPolicyAuthorizer {
    pub fn new(pool: PgPool, cas: Arc<dyn CatalogedCas>) -> Self {
        Self { pool, cas }
    }

    async fn rules(
        &self,
        descriptors: &BTreeMap<String, ObjectDescriptor>,
        space: &SpaceId,
        policy_set_id: &ObjectId,
    ) -> V3StoreResult<Vec<NativePolicyRules>> {
        let read = |id: &ObjectId, kind| {
            let descriptor = descriptors.get(id.as_str()).cloned();
            async move {
                let descriptor = descriptor.ok_or(V3StoreError::NotFound)?;
                if descriptor.kind != kind {
                    return Err(V3StoreError::IdentityMismatch);
                }
                read_canonical_object(self.cas.as_ref(), &descriptor, 1024 * 1024).await
            }
        };
        let bytes = read(policy_set_id, ObjectKind::PolicySet).await?;
        let set: PolicySet =
            serde_json::from_slice(&bytes).map_err(|_| V3StoreError::InvalidCapability)?;
        if set.space_id != *space
            || set.policy_set_id != *policy_set_id
            || set
                .computed_id()
                .map_err(|_| V3StoreError::IdentityMismatch)?
                != *policy_set_id
            || set.policy_versions.len() > 32
        {
            return Err(V3StoreError::IdentityMismatch);
        }
        let mut content_rules = Vec::new();
        for entry in set.policy_versions {
            let bytes = read(&entry.policy_product_object_id, ObjectKind::Product).await?;
            let product: ProductEnvelope =
                serde_json::from_slice(&bytes).map_err(|_| V3StoreError::InvalidCapability)?;
            let ProductEnvelope::Policy { record, .. } = product else {
                return Err(V3StoreError::InvalidCapability);
            };
            if record.space_id != *space
                || record.policy_id != entry.policy_id
                || record.version_id != entry.policy_version_id
                || !entry
                    .dependency_object_ids
                    .contains(&record.rules_object_id)
            {
                return Err(V3StoreError::InvalidCapability);
            }
            let bytes = read(&record.rules_object_id, ObjectKind::Evidence).await?;
            content_rules
                .push(serde_json::from_slice(&bytes).map_err(|_| V3StoreError::InvalidCapability)?);
        }
        Ok(content_rules)
    }

    async fn decide(
        &self,
        check: &AuthorizationCheck,
        content_rules: &[NativePolicyRules],
    ) -> V3StoreResult<AuthorizationDecision> {
        let allowed = match action_grants(check, content_rules)? {
            Some(RuleEffect::Deny) => {
                return Ok(AuthorizationDecision::deny("explicit_policy_deny"));
            }
            Some(RuleEffect::Allow) => true,
            None => false,
        };
        let restricted = content_rules
            .iter()
            .any(|r| r.restricted(&check.principal.principal_id));
        // New scoped entrypoints never inherit an unscoped transaction grant.
        // This shape/path check also applies to unrestricted principals.
        if !scoped_target_allowed(check, content_rules) {
            let mut decision = AuthorizationDecision::deny("scoped_path_access_denied");
            decision.content_restricted = restricted;
            return Ok(decision);
        }
        if restricted {
            let content_allowed = match check.action {
                V3Action::ReadProjection
                | V3Action::ScopedPathWrite
                | V3Action::ScopedReviewRead
                | V3Action::ScopedReviewWrite
                | V3Action::ScopedReviewApprove => true,
                V3Action::Bootstrap | V3Action::PlanFetch | V3Action::ReadEvents => true,
                V3Action::FetchObject => match &check.target {
                    AuthorizationTarget::Space(_) => true, // Envelope check only; no bytes.
                    AuthorizationTarget::ContentPath { repo_path, .. } => content_rules
                        .iter()
                        .all(|r| r.content_allowed(&check.principal.principal_id, repo_path)),
                    AuthorizationTarget::Object { .. } if !allowed => true,
                    AuthorizationTarget::Object { object_id, .. } => {
                        let descriptor =
                            load_space_descriptor(&self.pool, check.target.space_id(), object_id)
                                .await?;
                        matches!(
                            descriptor.kind,
                            ObjectKind::Step
                                | ObjectKind::Tree
                                | ObjectKind::RepositoryView
                                | ObjectKind::PolicySet
                        )
                    }
                    _ => false,
                },
                _ => false,
            };
            if !content_allowed {
                let mut decision = AuthorizationDecision::deny("content_access_restricted");
                decision.content_restricted = true;
                return Ok(decision);
            }
        }
        let mut decision = if allowed {
            AuthorizationDecision::allow("explicit_policy_allow")
        } else {
            AuthorizationDecision::deny("no_policy_grant")
        };
        decision.content_restricted = restricted;
        Ok(decision)
    }
}

#[async_trait]
impl PolicyAuthorizer for PgPolicyAuthorizer {
    async fn authorize(&self, check: &AuthorizationCheck) -> V3StoreResult<AuthorizationDecision> {
        let checks = std::slice::from_ref(check);
        Ok(self.authorize_all(checks).await?.remove(0))
    }

    async fn authorize_all(
        &self,
        checks: &[AuthorizationCheck],
    ) -> V3StoreResult<Vec<AuthorizationDecision>> {
        let Some(check) = checks.first() else {
            return Ok(Vec::new());
        };
        let space = check.target.space_id();
        if checks.iter().any(|other| {
            other.target.space_id() != space
                || other.principal != check.principal
                || other.policy_set_id != check.policy_set_id
                || other.authorization_epoch != check.authorization_epoch
        }) {
            return Err(V3StoreError::InvalidCapability);
        }
        let deny_all = |reason| vec![AuthorizationDecision::deny(reason); checks.len()];
        let mut db = self.pool.acquire().await?;
        let row=sqlx::query("SELECT s.authorization_epoch,s.current_policy_set_id,p.status AS principal_status,wm.state AS membership_state,s.lifecycle_state,d.status AS deployment_status,c.kind AS context_kind,c.owner_principal_id AS context_owner,w.workspace_id,dc.multi_organisation_enabled,dc.personal_projects_enabled,dc.primary_workspace_id FROM principals p JOIN spaces s ON s.space_id=$2 JOIN workspaces w ON w.workspace_id=s.workspace_id AND w.deployment_id=p.deployment_id LEFT JOIN layrs_collaboration.workspace_contexts c ON c.workspace_id=w.workspace_id JOIN deployments d ON d.deployment_id=p.deployment_id JOIN layrs_collaboration.deployment_project_contexts dc ON dc.deployment_id=d.deployment_id JOIN workspace_memberships wm ON wm.workspace_id=w.workspace_id AND wm.principal_id=p.principal_id WHERE p.principal_id=$1 AND p.actor_id=$3 AND p.deployment_id=$4 AND p.subject_digest=$5")
            .bind(check.principal.principal_id.as_str()).bind(space.as_str()).bind(check.principal.actor_id.as_str()).bind(&check.principal.deployment_id).bind(&check.principal.subject_digest).fetch_optional(&mut *db).await?;
        let Some(row) = row else {
            return Ok(deny_all("membership_not_active"));
        };
        if row.get::<i64, _>("authorization_epoch")
            != i64::try_from(check.authorization_epoch)
                .map_err(|_| V3StoreError::InvalidCapability)?
            || row.get::<String, _>("current_policy_set_id") != check.policy_set_id.as_str()
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        if row.get::<String, _>("principal_status") != "active"
            || row.get::<String, _>("membership_state") != "active"
            || row.get::<String, _>("lifecycle_state") != "ready"
            || row.get::<String, _>("deployment_status") != "ready"
        {
            return Ok(deny_all("identity_or_space_inactive"));
        }
        if row.get::<Option<String>, _>("context_kind").as_deref() == Some("personal")
            && row.get::<Option<String>, _>("context_owner").as_deref()
                != Some(check.principal.principal_id.as_str())
        {
            return Ok(deny_all("personal_owner_only"));
        }
        let kind: Option<String> = row.get("context_kind");
        let workspace_id: String = row.get("workspace_id");
        let visible = if kind.as_deref() == Some("personal") {
            row.get::<bool, _>("personal_projects_enabled")
        } else {
            row.get::<bool, _>("multi_organisation_enabled")
                || row
                    .get::<Option<String>, _>("primary_workspace_id")
                    .as_deref()
                    == Some(workspace_id.as_str())
        };
        if !visible {
            return Ok(deny_all("organisation_hidden"));
        }
        let descriptors = load_policy_descriptors(&mut *db, space, &check.policy_set_id).await?;
        drop(db);
        let content_rules = self
            .rules(&descriptors, space, &check.policy_set_id)
            .await?;
        let mut decisions = Vec::with_capacity(checks.len());
        for check in checks {
            decisions.push(self.decide(check, &content_rules).await?);
        }
        Ok(decisions)
    }

    async fn read_visibility_fingerprint(
        &self,
        check: &AuthorizationCheck,
    ) -> V3StoreResult<Option<String>> {
        let decision = self.authorize(check).await?;
        if !decision.allowed || !decision.content_restricted {
            return Ok(None);
        }
        let (space, policy_set_id) = (check.target.space_id(), &check.policy_set_id);
        let descriptors = load_policy_descriptors(&self.pool, space, policy_set_id).await?;
        let rules = self.rules(&descriptors, space, policy_set_id).await?;
        Ok(read_visibility_fingerprint(
            &rules,
            &check.principal.principal_id,
        ))
    }
}

fn read_visibility_fingerprint(
    rules: &[NativePolicyRules],
    principal: &layrs_sync::v3::PrincipalId,
) -> Option<String> {
    let mut footprints = Vec::new();
    for rule in rules {
        match rule {
            NativePolicyRules::V1(_) => {}
            NativePolicyRules::V2(policy) => {
                for entry in &policy.content_policies {
                    if entry.principal_ids.contains(principal) {
                        footprints.push(serde_json::json!({"kind":"v2", "default":entry.default, "rules":entry.rules}));
                    }
                }
            }
            NativePolicyRules::V3(policy) => {
                for entry in &policy.path_policies {
                    if entry.principal_ids.contains(principal) {
                        footprints.push(serde_json::json!({"kind":"v3", "read":entry.read}));
                    }
                }
            }
        }
    }
    if footprints.is_empty() {
        return None;
    }
    let mut canonical: Vec<Vec<u8>> = footprints
        .iter()
        .map(|footprint| serde_jcs::to_vec(footprint).ok())
        .collect::<Option<_>>()?;
    canonical.sort();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-scoped-review-read-footprint-v1\0");
    for item in canonical {
        hasher.update(&(item.len() as u64).to_be_bytes());
        hasher.update(&item);
    }
    Some(format!("blake3:{}", hasher.finalize().to_hex()))
}

fn action_grants(
    check: &AuthorizationCheck,
    rules: &[NativePolicyRules],
) -> V3StoreResult<Option<RuleEffect>> {
    let required: &[&str] = match (&check.action, &check.target) {
        (V3Action::ReadProjection, AuthorizationTarget::ScopedPath { .. }) => {
            &["space.bootstrap", "object.plan_fetch", "object.fetch"]
        }
        (V3Action::ScopedPathWrite, _) => &[
            "space.bootstrap",
            "object.plan_fetch",
            "object.fetch",
            "transaction.apply",
        ],
        _ => &[check.action.as_policy_action()],
    };
    let mut all_allowed = true;
    for action in required {
        let mut granted = false;
        for policy in rules {
            match policy
                .evaluate(&check.principal.principal_id, action)
                .map_err(|_| V3StoreError::InvalidCapability)?
            {
                Some(RuleEffect::Deny) => return Ok(Some(RuleEffect::Deny)),
                Some(RuleEffect::Allow) => granted = true,
                None => {}
            }
        }
        all_allowed &= granted;
    }
    Ok(all_allowed.then_some(RuleEffect::Allow))
}

fn scoped_target_allowed(check: &AuthorizationCheck, rules: &[NativePolicyRules]) -> bool {
    match (&check.action, &check.target) {
        (V3Action::ReadProjection, AuthorizationTarget::Space(_)) => true,
        (V3Action::ReadProjection, AuthorizationTarget::ScopedPath { repo_path, .. }) => rules
            .iter()
            .all(|r| r.content_allowed(&check.principal.principal_id, repo_path)),
        (V3Action::ScopedPathWrite, AuthorizationTarget::ScopedPath { repo_path, .. }) => rules
            .iter()
            .all(|r| r.write_allowed(&check.principal.principal_id, repo_path)),
        (V3Action::ReadProjection | V3Action::ScopedPathWrite, _) => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn principal() -> PrincipalId {
        PrincipalId::parse("principal:alice").unwrap()
    }
    fn rule(effect: RuleEffect) -> SpacePolicyRule {
        SpacePolicyRule {
            effect,
            principal_ids: vec![principal()],
            actions: vec!["transaction.apply".into()],
        }
    }
    #[test]
    fn empty_and_unrelated_rules_grant_nothing() {
        let policy = SpacePolicyRules {
            schema_version: SpacePolicyRulesVersion::V1,
            rules: vec![],
        };
        assert_eq!(
            policy.evaluate(&principal(), "transaction.apply").unwrap(),
            None
        );
        let policy = SpacePolicyRules {
            rules: vec![rule(RuleEffect::Allow)],
            ..policy
        };
        assert_eq!(policy.evaluate(&principal(), "object.fetch").unwrap(), None);
        assert_eq!(
            policy
                .evaluate(
                    &PrincipalId::parse("principal:bob").unwrap(),
                    "transaction.apply"
                )
                .unwrap(),
            None
        );
    }
    #[test]
    fn deny_overrides_allow_in_every_order() {
        for rules in [
            vec![rule(RuleEffect::Allow), rule(RuleEffect::Deny)],
            vec![rule(RuleEffect::Deny), rule(RuleEffect::Allow)],
        ] {
            assert_eq!(
                SpacePolicyRules {
                    schema_version: SpacePolicyRulesVersion::V1,
                    rules
                }
                .evaluate(&principal(), "transaction.apply")
                .unwrap(),
                Some(RuleEffect::Deny)
            );
        }
    }
    #[test]
    fn unknown_versions_actions_and_fields_fail_closed() {
        assert!(
            serde_json::from_str::<SpacePolicyRules>(r#"{"schemaVersion":"future","rules":[]}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<SpacePolicyRules>(
                r#"{"schemaVersion":"layrs.space-policy-rules.v1","rules":[],"allowEveryone":true}"#
            )
            .is_err()
        );
        let mut bad = rule(RuleEffect::Allow);
        bad.actions = vec!["*".into()];
        assert!(
            SpacePolicyRules {
                schema_version: SpacePolicyRulesVersion::V1,
                rules: vec![bad]
            }
            .evaluate(&principal(), "transaction.apply")
            .is_err()
        );
    }
}
