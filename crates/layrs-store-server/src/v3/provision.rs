//! Creates Spaces for an authenticated local account. Existing Workspace
//! memberships and Space permissions are not widened by project creation;
//! the selected company context may grant the caller its baseline membership.
use super::transaction_policy::{PreparedPolicies, first_version, policy_set, unset_object_id};
use super::transaction_products::{
    PreparedProduct, insert_products, install_layer_definitions, product_root,
};
use super::transaction_store::insert_view;
use super::*;
use bytes::Bytes;
use layrs_core::scm::{
    Layer, LayerHeadSet, LayerId, LayerKind, LayerSettings, LayerStatus, Metadata, ObjectId,
    RepositoryView, SpaceId,
};
use layrs_sync::v3::*;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Row, Transaction};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProvisionSpaceRequest {
    #[serde(default)]
    pub context_id: Option<String>,
    pub workspace_slug: String,
    pub space_slug: String,
    pub name: String,
    /// Optional existing native Layer; its Space and Layer IDs remain authoritative.
    #[serde(default)]
    pub initial_layer: Option<Layer>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateProjectRequest {
    #[serde(default)]
    pub context_id: Option<String>,
    pub space_slug: String,
    pub name: String,
    /// Exact initial project pins and file associations. Without them the
    /// project has no Lens configuration until somebody chooses one.
    #[serde(default)]
    pub lens_configuration: Option<InitialLensConfig>,
}

/// A narrow, authenticated preflight for a native Space that may be published
/// into an existing project context. This is a hint, not a reservation.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CheckLocalProjectRequest {
    pub space_id: SpaceId,
    #[serde(default)]
    pub context_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckLocalProjectResponse {
    pub can_publish: bool,
    pub context_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProvisionSpaceResponse {
    pub workspace_id: String,
    pub space_id: SpaceId,
    pub layer_id: LayerId,
}

impl ProvisionSpaceRequest {
    pub fn validate(&self) -> V3StoreResult<()> {
        for slug in [&self.space_slug] {
            if slug.is_empty()
                || slug.len() > 63
                || !slug.as_bytes()[0].is_ascii_alphanumeric()
                || !slug
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            {
                return Err(V3StoreError::InvalidDescriptor(
                    "invalid workspace/Space slug".into(),
                ));
            }
        }
        if self.context_id.is_none() && !super::contexts::valid_slug(&self.workspace_slug) {
            return Err(V3StoreError::InvalidDescriptor(
                "invalid workspace slug".into(),
            ));
        }
        if self.name.trim().is_empty() || self.name.chars().count() > 255 {
            return Err(V3StoreError::InvalidDescriptor(
                "invalid display name".into(),
            ));
        }
        if self.initial_layer.as_ref().is_some_and(|layer| {
            !layer.parent_layer_ids().is_empty()
                || layer.kind() != LayerKind::Base
                || layer.status() != LayerStatus::Active
        }) {
            return Err(V3StoreError::InvalidDescriptor(
                "initial Layer must be an active base without parents".into(),
            ));
        }
        Ok(())
    }
}

impl PgV3Repository {
    /// Does not create a context or membership. A Space already present anywhere
    /// receives the same generic refusal as an unavailable destination context.
    pub async fn check_local_project(
        &self,
        principal: &PrincipalContext,
        request: &CheckLocalProjectRequest,
    ) -> V3StoreResult<CheckLocalProjectResponse> {
        let mut tx = self.pool().begin().await?;
        lock_account(&mut tx, principal).await?;
        let primary: Option<String> = if request.context_id.is_none() {
            sqlx::query_scalar::<_, Option<String>>("SELECT primary_workspace_id FROM layrs_collaboration.deployment_project_contexts WHERE deployment_id=$1")
                .bind(&principal.deployment_id)
                .fetch_optional(&mut *tx)
                .await?
                .flatten()
        } else {
            None
        };
        let context_id = request
            .context_id
            .clone()
            .or(primary)
            .ok_or(V3StoreError::InvalidCapability)?;
        if !context_id.starts_with("workspace:") || context_id.len() > 128 {
            return Err(V3StoreError::InvalidCapability);
        }
        lock_context_membership(&mut tx, principal, &context_id).await?;
        let occupied: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM spaces WHERE space_id=$1)")
                .bind(request.space_id.as_str())
                .fetch_one(&mut *tx)
                .await?;
        if occupied {
            return Err(V3StoreError::InvalidCapability);
        }
        tx.commit().await?;
        Ok(CheckLocalProjectResponse {
            can_publish: true,
            context_id,
        })
    }

    pub async fn create_project(
        &self,
        principal: &PrincipalContext,
        request: &CreateProjectRequest,
    ) -> V3StoreResult<ProvisionSpaceResponse> {
        let contexts = self.project_contexts(principal).await?;
        let target = match &request.context_id {
            Some(id) if id.starts_with("workspace:") && id.len() <= 128 => id,
            None => &contexts.default_context_id,
            Some(_) => {
                return Err(V3StoreError::InvalidDescriptor(
                    "select an available project context".into(),
                ));
            }
        };
        let provision = ProvisionSpaceRequest {
            context_id: None,
            workspace_slug: "selected".to_owned(),
            space_slug: request.space_slug.clone(),
            name: request.name.clone(),
            initial_layer: None,
        };
        self.provision_with_target(
            principal,
            &provision,
            target,
            request.lens_configuration.as_ref(),
        )
        .await
    }

    pub async fn provision_space(
        &self,
        principal: &PrincipalContext,
        request: &ProvisionSpaceRequest,
    ) -> V3StoreResult<ProvisionSpaceResponse> {
        let contexts = self.project_contexts(principal).await?;
        let selected = request
            .context_id
            .as_deref()
            .unwrap_or(&contexts.default_context_id);
        self.provision_with_target(principal, request, selected, None)
            .await
    }

    async fn provision_with_target(
        &self,
        principal: &PrincipalContext,
        request: &ProvisionSpaceRequest,
        workspace_id: &str,
        lens_configuration: Option<&InitialLensConfig>,
    ) -> V3StoreResult<ProvisionSpaceResponse> {
        request.validate()?;
        let seed = blake3::hash(format!("{workspace_id}/{}", request.space_slug).as_bytes());
        let seed = seed.to_hex();
        let first = self
            .first_records(principal, request.initial_layer.as_ref(), &seed)
            .await?;
        let _budget_writer = self.cas_budget_writer().await;
        let mut tx = self.pool().begin().await?;
        self.lock_cas_budget(&mut tx).await?;
        if lock_account(&mut tx, principal).await? != first.layer.object.store_id {
            return Err(V3StoreError::InvalidCapability);
        }
        // Serialize deterministic creation, then return the existing identity on an exact replay.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(workspace_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,5))")
            .bind(format!("product:{}", first.layer_id))
            .execute(&mut *tx)
            .await?;
        let used_elsewhere: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM products WHERE logical_id=$1 AND space_id<>$2)",
        )
        .bind(first.layer_id.as_str())
        .bind(first.space_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if used_elsewhere {
            return Err(bad("Layer ID already belongs to another Space"));
        }
        lock_context_membership(&mut tx, principal, workspace_id).await?;
        let project = Project {
            principal,
            request,
            workspace_id,
            lens_configuration,
        };
        if !project.exists(&mut tx, &first).await? {
            let catalog = PgCatalogStore::new(self.clone());
            project.create(&mut tx, &catalog, &first).await?;
        }
        tx.commit().await?;
        Ok(ProvisionSpaceResponse {
            workspace_id: workspace_id.to_owned(),
            space_id: first.space_id,
            layer_id: first.layer_id,
        })
    }

    async fn first_records(
        &self,
        principal: &PrincipalContext,
        initial_layer: Option<&Layer>,
        seed: &str,
    ) -> V3StoreResult<FirstRecords> {
        let layer = match initial_layer {
            Some(layer) => layer.clone(),
            None => main_layer(seed)?,
        };
        let (space_id, layer_id) = (layer.space_id().clone(), layer.id().clone());
        let cas = self.cas();
        let layer = ProductEnvelope::Layer {
            product_id: layer_id.clone(),
            product_object_id: unset_object_id(),
            depends_on_step_ids: vec![],
            depends_on_product_ids: vec![],
            previous_product_object_id: Nullable::null(),
            record: layer,
        };
        let layer = layer.identified().map_err(bad)?;
        let bytes = layer.canonical_bytes().map_err(bad)?;
        let object = cas
            .store_canonical(ObjectKind::Product, layer.object_id().clone(), bytes)
            .await?;
        let layer = PreparedProduct {
            root: product_root(&layer).expect("a Layer has a root"),
            envelope: layer,
            object,
            dependencies: vec![],
            availability: vec![],
            existing: false,
        };
        let owner = first_version(
            cas.as_ref(),
            &space_id,
            PolicyId::parse(format!("policy:{seed}:owner")).map_err(bad)?,
            PolicyVersionId::parse(format!("policy-version:{seed}:initial")).map_err(bad)?,
            &owner_rules(principal),
        )
        .await?;
        let set = policy_set(cas.as_ref(), &space_id, vec![owner.entry]).await?;
        let heads = LayerHeadSet::new(layer_id.clone(), vec![]).map_err(bad)?;
        let view = RepositoryView::new(space_id.clone(), vec![heads], vec![], vec![], vec![])
            .map_err(bad)?;
        let bytes = Bytes::from(serde_jcs::to_vec(&view).map_err(bad)?);
        let view_object = cas
            .prepare_generated(ObjectKind::RepositoryView, bytes)
            .await?;
        Ok(FirstRecords {
            space_id,
            layer_id,
            layer,
            rules: owner.rules,
            policy_set_id: set.0.policy_set_id.clone(),
            policies: PreparedPolicies {
                products: vec![owner.product],
                proposed: Some(set),
                ..Default::default()
            },
            view,
            view_object,
        })
    }
}

/// What a Space starts with, durable but not admitted yet.
struct FirstRecords {
    space_id: SpaceId,
    layer_id: LayerId,
    layer: PreparedProduct,
    rules: PreparedCasObject,
    policies: PreparedPolicies,
    policy_set_id: ObjectId,
    view: RepositoryView,
    view_object: PreparedCasObject,
}

struct Project<'a> {
    principal: &'a PrincipalContext,
    request: &'a ProvisionSpaceRequest,
    workspace_id: &'a str,
    lens_configuration: Option<&'a InitialLensConfig>,
}

impl Project<'_> {
    /// Whether an equal request created this Space already.
    async fn exists(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        first: &FirstRecords,
    ) -> V3StoreResult<bool> {
        let request = self.request;
        let space = first.space_id.as_str();
        let existing = sqlx::query(
            "SELECT display_name,created_by_principal_id,workspace_id,slug FROM spaces WHERE space_id=$1",
        )
        .bind(space)
        .fetch_optional(&mut **tx)
        .await?;
        let Some(existing) = existing else {
            return Ok(false);
        };
        if existing.get::<String, _>("display_name") != request.name
            || existing.get::<String, _>("workspace_id") != self.workspace_id
            || existing.get::<String, _>("slug") != request.space_slug
            || existing.get::<String, _>("created_by_principal_id")
                != self.principal.principal_id.as_str()
        {
            return Err(bad("Space already exists with different parameters"));
        }
        let layer: String = sqlx::query_scalar("SELECT current_product_object_id FROM current_layer_definitions WHERE space_id=$1 AND layer_id=$2")
            .bind(space).bind(first.layer_id.as_str()).fetch_one(&mut **tx).await?;
        if request.initial_layer.is_some() && layer != first.layer.envelope.object_id().as_str() {
            return Err(bad("Space exists with different Layer definition"));
        }
        if let Some(config) = self.lens_configuration {
            if !initial_lens_config_matches(tx, &first.space_id, config).await? {
                return Err(bad("project already exists with different lenses"));
            }
        }
        Ok(true)
    }

    async fn create(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        catalog: &PgCatalogStore,
        first: &FirstRecords,
    ) -> V3StoreResult<()> {
        let space = &first.space_id;
        let slug = &self.request.space_slug;
        let occupied: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM spaces WHERE workspace_id=$1 AND slug=$2)",
        )
        .bind(self.workspace_id)
        .bind(slug)
        .fetch_one(&mut **tx)
        .await?;
        if occupied {
            return Err(bad("project slug already exists"));
        }
        sqlx::query("INSERT INTO spaces(space_id,workspace_id,slug,display_name,lifecycle_state,current_repository_view_id,current_policy_set_id,created_by_principal_id) VALUES($1,$2,$3,$4,'provisioning',$5,$6,$7)")
            .bind(space.as_str()).bind(self.workspace_id).bind(slug).bind(&self.request.name).bind(first.view.id().as_str()).bind(first.policy_set_id.as_str()).bind(self.principal.principal_id.as_str()).execute(&mut **tx).await?;
        if let Some(config) = self.lens_configuration {
            validate_and_insert_initial_lens_config(tx, space, config).await?;
        }
        let layer = std::slice::from_ref(&first.layer);
        insert_products(tx, catalog, space, layer).await?;
        install_layer_definitions(tx, space, layer, None).await?;
        catalog.install(tx, space, &[&first.rules]).await?;
        transaction_policy::install(tx, catalog, space, &first.policies).await?;
        transaction_policy::set_root(tx, space, 1, &first.policy_set_id).await?;
        insert_view(tx, catalog, &first.view, &first.view_object).await?;
        sqlx::query("INSERT INTO repository_view_history(space_id,generation,repository_view_id) VALUES($1,0,$2)")
            .bind(space.as_str()).bind(first.view.id().as_str()).execute(&mut **tx).await?;
        sqlx::query("UPDATE spaces SET lifecycle_state='ready' WHERE space_id=$1")
            .bind(space.as_str())
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
}

/// Holds an active human account of a ready deployment. Returns the Store of
/// that deployment.
async fn lock_account(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
) -> V3StoreResult<String> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,18))")
        .bind(&principal.deployment_id)
        .execute(&mut **tx)
        .await?;
    let store: Option<String> = sqlx::query_scalar("SELECT d.store_id FROM principals p JOIN deployments d ON d.deployment_id=p.deployment_id WHERE p.principal_id=$1 AND p.actor_id=$2 AND p.subject_digest=$3 AND p.deployment_id=$4 AND p.status='active' AND p.principal_kind IN ('account','bootstrap_admin') AND d.status='ready' FOR SHARE OF p,d")
        .bind(principal.principal_id.as_str()).bind(principal.actor_id.as_str()).bind(&principal.subject_digest).bind(&principal.deployment_id).fetch_optional(&mut **tx).await?;
    store.ok_or(V3StoreError::InvalidCapability)
}

/// Holds the membership that lets an account create projects in a context.
async fn lock_context_membership(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    workspace_id: &str,
) -> V3StoreResult<()> {
    let allowed: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspaces w LEFT JOIN layrs_collaboration.workspace_contexts c ON c.workspace_id=w.workspace_id JOIN workspace_memberships m ON m.workspace_id=w.workspace_id JOIN deployments d ON d.deployment_id=w.deployment_id JOIN layrs_collaboration.deployment_project_contexts dc ON dc.deployment_id=d.deployment_id WHERE w.workspace_id=$1 AND w.deployment_id=$2 AND m.principal_id=$3 AND m.state='active' AND ((c.kind='personal' AND dc.personal_projects_enabled AND c.owner_principal_id=$3 AND m.role='owner') OR (COALESCE(c.kind,'organisation')<>'personal' AND (dc.multi_organisation_enabled OR dc.primary_workspace_id=w.workspace_id) AND (c.kind='company' AND m.role IN ('owner','administrator','member') OR COALESCE(c.kind,'organisation')='organisation' AND m.role IN ('owner','administrator')))) FOR SHARE OF m,d)")
        .bind(workspace_id).bind(&principal.deployment_id).bind(principal.principal_id.as_str()).fetch_one(&mut **tx).await?;
    if !allowed {
        return Err(V3StoreError::InvalidCapability);
    }
    Ok(())
}

fn main_layer(seed: &str) -> V3StoreResult<Layer> {
    Layer::new(
        LayerId::parse(format!("layer:{seed}:main")).map_err(bad)?,
        SpaceId::parse(format!("space:{seed}")).map_err(bad)?,
        "main",
        LayerKind::Base,
        LayerStatus::Active,
        vec![],
        LayerSettings::new(true, 1000).map_err(bad)?,
        collaboration::now()?,
        Metadata::empty(),
    )
    .map_err(bad)
}

fn owner_rules(principal: &PrincipalContext) -> SpacePolicyRules {
    let actions = [
        "space.bootstrap",
        "object.plan_upload",
        "object.complete_upload",
        "object.plan_fetch",
        "object.fetch",
        "event.read",
        "transaction.apply",
        "policy.administer",
        "audit.read_evidence",
        "review.read",
        "review.write",
        "review.approve",
        "proof.run",
        "release.read",
        "release.publish",
        "release.revoke",
    ];
    SpacePolicyRules {
        schema_version: SpacePolicyRulesVersion::V1,
        rules: vec![SpacePolicyRule {
            effect: RuleEffect::Allow,
            principal_ids: vec![principal.principal_id.clone()],
            actions: actions.map(str::to_owned).to_vec(),
        }],
    }
}

fn bad(error: impl std::fmt::Display) -> V3StoreError {
    V3StoreError::InvalidDescriptor(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn provisioning_rejects_invalid_names_and_slugs() {
        for slug in ["", "../escape", "UPPER", "-leading", "with space"] {
            assert!(
                ProvisionSpaceRequest {
                    context_id: None,
                    workspace_slug: slug.into(),
                    space_slug: "project".into(),
                    name: "Project".into(),
                    initial_layer: None
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            ProvisionSpaceRequest {
                context_id: None,
                workspace_slug: "team".into(),
                space_slug: "project".into(),
                name: " ".into(),
                initial_layer: None
            }
            .validate()
            .is_err()
        );
    }
}
