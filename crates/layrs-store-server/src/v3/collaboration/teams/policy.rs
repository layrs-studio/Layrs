use super::*;
use crate::v3::transaction_policy::{self, PreparedPolicies, first_version, policy_set};
impl PgCollaborationStore {
    pub(crate) async fn install_team_policy(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        authority: &SpaceAuthority,
        team: &str,
        role: TeamRole,
        members: &[PrincipalId],
    ) -> V3StoreResult<(ObjectId, Option<ObjectId>)> {
        let space = &authority.space_id;
        super::super::super::policy_management::require_managed(
            &self.repository,
            tx,
            space,
            &authority.policy_set_id,
        )
        .await?;
        let logical: PolicyId = parse(format!("policy:{}", digest(&("space-team", space, team))?))?;
        let raw: String = sqlx::query_scalar(
            "SELECT canonical_record_jcs FROM policy_sets WHERE policy_set_id=$1 AND space_id=$2",
        )
        .bind(authority.policy_set_id.as_str())
        .bind(space.as_str())
        .fetch_one(&mut **tx)
        .await?;
        let current: PolicySet = serde_json::from_str(&raw).map_err(bad)?;
        if current.policy_set_id != authority.policy_set_id
            || current.computed_id().map_err(bad)? != authority.policy_set_id
        {
            return Err(V3StoreError::IdentityMismatch);
        }
        let cas = self.repository.cas();
        let catalog = PgCatalogStore::new(self.repository.clone());
        let mut versions = current.policy_versions;
        versions.retain(|entry| entry.policy_id != logical);
        let mut policies = PreparedPolicies::default();
        if !members.is_empty() {
            let rules = SpacePolicyRules {
                schema_version: SpacePolicyRulesVersion::V1,
                rules: vec![SpacePolicyRule {
                    effect: RuleEffect::Allow,
                    principal_ids: members.to_vec(),
                    actions: super::super::members::member_actions(role.member_role())
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                }],
            };
            let version: PolicyVersionId = parse(format!(
                "policy-version:{}",
                digest(&(team, authority.authorization_epoch, &rules))?
            ))?;
            let version = first_version(cas.as_ref(), space, logical, version, &rules).await?;
            catalog.install(tx, space, &[&version.rules]).await?;
            versions.push(version.entry);
            policies.products.push(version.product);
        }
        let product = (policies.products.first()).map(|(product, _)| product.object_id().clone());
        let (set, object) = policy_set(cas.as_ref(), space, versions).await?;
        let set_id = set.policy_set_id.clone();
        policies.proposed = Some((set, object));
        transaction_policy::install(tx, &catalog, space, &policies).await?;
        transaction_policy::set_root(tx, space, authority.authorization_epoch + 1, &set_id).await?;
        Ok((set_id, product))
    }
}
