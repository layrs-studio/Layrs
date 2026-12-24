mod chunks;
mod content_acl;
mod reachable;
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use layrs_core::scm::{FileManifestId, ObjectId, SpaceId};
use layrs_sync::v3::{AuthorizationRoot, Compression, ObjectDescriptor, ObjectKind};
use reachable::{PathClaim, rooted_reachable, rooted_reachable_paths};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

use super::{
    AuditPurpose, AuthorizationCheck, AuthorizationTarget, CapabilityActor, ClaimResolution,
    DeniedCode, FetchClaim, FileManifestSelection, PgV3Repository, PreparedCasObject,
    PrincipalContext, RootedFetchAvailability, SpaceObjectAvailability, V3Action, V3StoreError,
    V3StoreResult, require_allowed,
};

#[derive(Debug, Clone)]
pub struct CompleteUploadRequest {
    pub principal: PrincipalContext,
    pub actor: CapabilityActor,
    pub descriptor: ObjectDescriptor,
    pub capability_token: String,
    pub now_unix_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompleteUploadOutcome {
    Admitted,
    AlreadyAdmitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogInstallOutcome {
    Installed,
    AlreadyInstalled,
}

#[derive(Clone)]
pub struct PgCatalogStore {
    repository: PgV3Repository,
}

impl PgCatalogStore {
    pub fn new(repository: PgV3Repository) -> Self {
        Self { repository }
    }

    pub fn repository(&self) -> &PgV3Repository {
        &self.repository
    }

    /// Transaction-engine primitive: catalogues an already prepared CAS
    /// object without granting Space reachability. The caller owns the SQL
    /// transaction and may then insert typed projections before availability.
    pub async fn install_prepared(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        prepared: &PreparedCasObject,
    ) -> V3StoreResult<CatalogInstallOutcome> {
        if prepared.store_id.is_empty() || prepared.storage_key.is_empty() {
            return Err(V3StoreError::InvalidDescriptor(
                "CAS catalog binding is incomplete".into(),
            ));
        }
        let descriptor = &prepared.descriptor;
        self.repository
            .check_cas_budget(tx, None, std::slice::from_ref(descriptor))
            .await?;
        let inserted = sqlx::query(
            r#"
            INSERT INTO canonical_objects (
                object_id, store_id, object_kind, canonical_byte_length,
                encoded_byte_length, compression, storage_key,
                verification_state, verified_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,'verified',transaction_timestamp())
            ON CONFLICT (object_id) DO NOTHING
            "#,
        )
        .bind(descriptor.object_id.as_str())
        .bind(&prepared.store_id)
        .bind(object_kind(descriptor.kind))
        .bind(i64_from_u64(descriptor.canonical_byte_len)?)
        .bind(i64_from_u64(descriptor.encoded_byte_len)?)
        .bind(compression(descriptor.compression))
        .bind(&prepared.storage_key)
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1;
        let exact: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (
                SELECT 1 FROM canonical_objects
                WHERE object_id=$1 AND store_id=$2 AND object_kind=$3
                  AND canonical_byte_length=$4 AND encoded_byte_length=$5
                  AND compression=$6 AND storage_key=$7 AND verification_state='verified'
            )
            "#,
        )
        .bind(descriptor.object_id.as_str())
        .bind(&prepared.store_id)
        .bind(object_kind(descriptor.kind))
        .bind(i64_from_u64(descriptor.canonical_byte_len)?)
        .bind(i64_from_u64(descriptor.encoded_byte_len)?)
        .bind(compression(descriptor.compression))
        .bind(&prepared.storage_key)
        .fetch_one(&mut **tx)
        .await?;
        if !exact {
            return Err(V3StoreError::CorruptObject(
                "ObjectId is already catalogued with different metadata".into(),
            ));
        }
        if descriptor.kind == ObjectKind::Chunk {
            sqlx::query(
                r#"
                INSERT INTO chunks (chunk_id, raw_byte_length, backend_etag)
                VALUES ($1,$2,$3) ON CONFLICT (chunk_id) DO NOTHING
                "#,
            )
            .bind(descriptor.object_id.as_str())
            .bind(i64_from_u64(descriptor.canonical_byte_len)?)
            .bind(&prepared.backend_etag)
            .execute(&mut **tx)
            .await?;
            let exact_chunk: bool = sqlx::query_scalar(
                r#"
                SELECT EXISTS (
                    SELECT 1 FROM chunks
                    WHERE chunk_id=$1 AND raw_byte_length=$2
                      AND backend_etag IS NOT DISTINCT FROM $3
                )
                "#,
            )
            .bind(descriptor.object_id.as_str())
            .bind(i64_from_u64(descriptor.canonical_byte_len)?)
            .bind(&prepared.backend_etag)
            .fetch_one(&mut **tx)
            .await?;
            if !exact_chunk {
                return Err(V3StoreError::CorruptObject(
                    "Chunk is already catalogued with different metadata".into(),
                ));
            }
        }
        Ok(if inserted {
            CatalogInstallOutcome::Installed
        } else {
            CatalogInstallOutcome::AlreadyInstalled
        })
    }

    pub async fn make_available(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        space_id: &SpaceId,
        object_id: &ObjectId,
    ) -> V3StoreResult<bool> {
        if self.repository.quotas().max_space_bytes.is_some()
            || self.repository.quotas().max_space_objects.is_some()
        {
            let row = sqlx::query("SELECT object_id, object_kind, canonical_byte_length, encoded_byte_length, compression FROM canonical_objects WHERE object_id=$1")
                .bind(object_id.as_str()).fetch_one(&mut **tx).await?;
            let descriptor = super::plan_store::descriptor_from_row(&row)?;
            self.repository
                .check_cas_budget(tx, Some(space_id), &[descriptor])
                .await?;
        }
        Ok(sqlx::query(
            r#"
            INSERT INTO space_object_availability (space_id, object_id, availability_state)
            VALUES ($1,$2,'available')
            ON CONFLICT (space_id, object_id) DO NOTHING
            "#,
        )
        .bind(space_id.as_str())
        .bind(object_id.as_str())
        .execute(&mut **tx)
        .await?
        .rows_affected()
            == 1)
    }

    /// Bridges a fully verified CAS object into PostgreSQL. All failures that
    /// could reveal global CAS or cross-Space state collapse to capability
    /// failure; canonical metadata is installed before Space availability.
    pub async fn complete_upload(
        &self,
        request: CompleteUploadRequest,
    ) -> V3StoreResult<CompleteUploadOutcome> {
        if request.principal.principal_id != request.actor.principal_id {
            return Err(V3StoreError::InvalidCapability);
        }
        let descriptor_digest =
            super::capability::digest_json("layrs.sync.v3/descriptor", &request.descriptor)?;
        let token_digest = token_digest(&request.capability_token);
        let _budget_writer = self.repository.cas_budget_writer().await;
        let mut tx = self.repository.pool().begin().await?;
        self.repository.lock_cas_budget(&mut tx).await?;
        super::transaction_store::lock_identity(
            &mut tx,
            &request.principal,
            &request.actor.space_id,
        )
        .await?;
        sqlx::query("SELECT space_id FROM spaces WHERE space_id=$1 FOR UPDATE")
            .bind(request.actor.space_id.as_str())
            .execute(&mut *tx)
            .await?;

        let binding = sqlx::query(
            r#"
            SELECT p.status AS principal_status,
                   s.lifecycle_state,
                   s.authorization_epoch,
                   s.current_policy_set_id,
                   d.store_id AS expected_store_id,
                   op.expires_at > to_timestamp($10) AS unexpired,
                   uc.expires_at > to_timestamp($10) AS capability_unexpired,
                   op.expires_at = uc.expires_at AS expiry_matches,
                   op.plan_state,
                   uc.token_digest,
                   opi.object_kind,
                   opi.canonical_byte_length,
                   opi.encoded_byte_length,
                   opi.compression,
                   wm.state AS membership_state,
                   soa.object_id IS NOT NULL AS already_admitted
            FROM object_plans op
            JOIN object_plan_items opi
              ON opi.plan_id = op.plan_id
             AND opi.object_id = $7
             AND opi.disposition = 'missing'
            JOIN upload_capabilities uc
              ON uc.plan_id = op.plan_id
             AND uc.item_ordinal = opi.ordinal
             AND uc.object_id = opi.object_id
            JOIN spaces s ON s.space_id = op.space_id
            JOIN workspaces w ON w.workspace_id = s.workspace_id
            JOIN deployments d ON d.deployment_id = w.deployment_id
            JOIN principals p ON p.principal_id = op.principal_id
            JOIN workspace_memberships wm
              ON wm.workspace_id = s.workspace_id
             AND wm.principal_id = p.principal_id
            LEFT JOIN space_object_availability soa
              ON soa.space_id = op.space_id
             AND soa.object_id = opi.object_id
             AND soa.availability_state = 'available'
            WHERE op.plan_id = $1
              AND op.space_id = $2
              AND op.client_id = $3
              AND op.request_id = $4
              AND op.principal_id = $5
              AND op.authorization_epoch = $6
              AND opi.descriptor_digest = $8
              AND uc.token_digest = $9
            FOR UPDATE OF op, uc
            "#,
        )
        .bind(request.actor.plan_id.as_str())
        .bind(request.actor.space_id.as_str())
        .bind(request.actor.client_id.as_str())
        .bind(request.actor.request_id.as_str())
        .bind(request.actor.principal_id.as_str())
        .bind(i64_from_u64(request.actor.authorization_epoch)?)
        .bind(request.descriptor.object_id.as_str())
        .bind(descriptor_digest.as_str())
        .bind(&token_digest)
        .bind(i64_from_u64(request.now_unix_seconds)?)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(binding) = binding else {
            return Err(V3StoreError::InvalidCapability);
        };
        let epoch: i64 = binding.get("authorization_epoch");
        if epoch != i64_from_u64(request.actor.authorization_epoch)? {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        if binding.get::<String, _>("principal_status") != "active"
            || binding.get::<String, _>("lifecycle_state") != "ready"
            || binding.get::<String, _>("plan_state") != "finalized"
            || !binding.get::<bool, _>("unexpired")
            || !binding.get::<bool, _>("capability_unexpired")
            || !binding.get::<bool, _>("expiry_matches")
            || binding.get::<String, _>("membership_state") != "active"
        {
            return Err(V3StoreError::InvalidCapability);
        }
        verify_stored_descriptor(&binding, &request.descriptor)?;
        self.repository.capabilities().verify_upload(
            &request.capability_token,
            &request.actor,
            &request.descriptor,
            u64::try_from(epoch).map_err(|_| V3StoreError::InvalidCapability)?,
            request.now_unix_seconds,
        )?;

        let policy_set_id = ObjectId::parse(binding.get::<String, _>("current_policy_set_id"))
            .map_err(|_| V3StoreError::InvalidCapability)?;
        require_allowed(
            self.repository
                .authorizer()
                .authorize(&AuthorizationCheck {
                    principal: request.principal.clone(),
                    action: V3Action::CompleteUpload,
                    target: AuthorizationTarget::Object {
                        space_id: request.actor.space_id.clone(),
                        object_id: request.descriptor.object_id.clone(),
                    },
                    policy_set_id,
                    authorization_epoch: request.actor.authorization_epoch,
                })
                .await?,
        )?;

        self.repository
            .check_cas_budget(&mut tx, None, std::slice::from_ref(&request.descriptor))
            .await?;
        self.repository
            .check_cas_budget(
                &mut tx,
                Some(&request.actor.space_id),
                std::slice::from_ref(&request.descriptor),
            )
            .await?;
        let prepared = self
            .repository
            .cas()
            .verify_existing(&request.descriptor)
            .await?;
        if prepared.descriptor != request.descriptor
            || prepared.store_id.is_empty()
            || prepared.storage_key.is_empty()
            || prepared.store_id != binding.get::<String, _>("expected_store_id")
        {
            return Err(V3StoreError::InvalidCapability);
        }

        let store_id = prepared.store_id;
        let storage_key = prepared.storage_key;
        sqlx::query(
            r#"
            INSERT INTO canonical_objects (
                object_id, store_id, object_kind, canonical_byte_length,
                encoded_byte_length, compression, storage_key,
                verification_state, verified_at
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, 'verified', transaction_timestamp())
            ON CONFLICT (object_id) DO NOTHING
            "#,
        )
        .bind(request.descriptor.object_id.as_str())
        .bind(&store_id)
        .bind(object_kind(request.descriptor.kind))
        .bind(i64_from_u64(request.descriptor.canonical_byte_len)?)
        .bind(i64_from_u64(request.descriptor.encoded_byte_len)?)
        .bind(compression(request.descriptor.compression))
        .bind(&storage_key)
        .execute(&mut *tx)
        .await?;

        let exact: bool = sqlx::query_scalar(
            r#"
            SELECT EXISTS (
                SELECT 1 FROM canonical_objects
                WHERE object_id = $1 AND store_id = $2 AND object_kind = $3
                  AND canonical_byte_length = $4 AND encoded_byte_length = $5
                  AND compression = $6 AND storage_key = $7
                  AND verification_state = 'verified'
            )
            "#,
        )
        .bind(request.descriptor.object_id.as_str())
        .bind(&store_id)
        .bind(object_kind(request.descriptor.kind))
        .bind(i64_from_u64(request.descriptor.canonical_byte_len)?)
        .bind(i64_from_u64(request.descriptor.encoded_byte_len)?)
        .bind(compression(request.descriptor.compression))
        .bind(&storage_key)
        .fetch_one(&mut *tx)
        .await?;
        if !exact {
            return Err(V3StoreError::InvalidCapability);
        }

        if request.descriptor.kind == ObjectKind::Chunk {
            sqlx::query(
                r#"
                INSERT INTO chunks (chunk_id, raw_byte_length, backend_etag)
                VALUES ($1, $2, $3)
                ON CONFLICT (chunk_id) DO NOTHING
                "#,
            )
            .bind(request.descriptor.object_id.as_str())
            .bind(i64_from_u64(request.descriptor.canonical_byte_len)?)
            .bind(&prepared.backend_etag)
            .execute(&mut *tx)
            .await?;
            let exact_chunk: bool = sqlx::query_scalar(
                r#"
                SELECT EXISTS (
                    SELECT 1 FROM chunks
                    WHERE chunk_id=$1 AND raw_byte_length=$2
                      AND backend_etag IS NOT DISTINCT FROM $3
                )
                "#,
            )
            .bind(request.descriptor.object_id.as_str())
            .bind(i64_from_u64(request.descriptor.canonical_byte_len)?)
            .bind(&prepared.backend_etag)
            .fetch_one(&mut *tx)
            .await?;
            if !exact_chunk {
                return Err(V3StoreError::InvalidCapability);
            }
        }

        if request.descriptor.kind == ObjectKind::FileManifest {
            let (manifests, _) = super::closure::verified_manifests(
                &self.repository,
                &request.actor.space_id,
                &[&request.descriptor],
                &mut 0,
            )
            .await?;
            for manifest in manifests {
                super::closure::insert_manifests(&mut tx, &[&manifest?]).await?;
            }
        }

        let availability_inserted = sqlx::query(
            r#"
            INSERT INTO space_object_availability (space_id, object_id, availability_state)
            VALUES ($1, $2, 'available')
            ON CONFLICT (space_id, object_id) DO NOTHING
            "#,
        )
        .bind(request.actor.space_id.as_str())
        .bind(request.descriptor.object_id.as_str())
        .execute(&mut *tx)
        .await?
        .rows_affected()
            == 1;
        let orphan_promoted = if availability_inserted {
            false
        } else {
            sqlx::query(
                r#"
                UPDATE space_object_availability SET availability_state='available'
                WHERE space_id=$1 AND object_id=$2 AND availability_state='leased_orphan'
                "#,
            )
            .bind(request.actor.space_id.as_str())
            .bind(request.descriptor.object_id.as_str())
            .execute(&mut *tx)
            .await?
            .rows_affected()
                == 1
        };
        let is_available: bool = sqlx::query_scalar(
            "SELECT availability_state='available' FROM space_object_availability WHERE space_id=$1 AND object_id=$2",
        )
        .bind(request.actor.space_id.as_str())
        .bind(request.descriptor.object_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        if !is_available {
            return Err(V3StoreError::InvalidCapability);
        }
        tx.commit().await?;

        Ok(if availability_inserted || orphan_promoted {
            CompleteUploadOutcome::Admitted
        } else {
            CompleteUploadOutcome::AlreadyAdmitted
        })
    }
}

#[async_trait]
impl SpaceObjectAvailability for PgCatalogStore {
    async fn is_verified_available(
        &self,
        space_id: &SpaceId,
        descriptor: &ObjectDescriptor,
    ) -> V3StoreResult<bool> {
        let available = self
            .are_verified_available(space_id, std::slice::from_ref(descriptor))
            .await?;
        Ok(available[0])
    }

    async fn are_verified_available(
        &self,
        space_id: &SpaceId,
        descriptors: &[ObjectDescriptor],
    ) -> V3StoreResult<Vec<bool>> {
        let ids: Vec<_> = descriptors.iter().map(|d| d.object_id.as_str()).collect();
        let stored = super::load_space_descriptors(self.repository.pool(), space_id, &ids).await?;
        Ok(descriptors
            .iter()
            .map(|descriptor| stored.get(descriptor.object_id.as_str()) == Some(descriptor))
            .collect())
    }
}

#[derive(Clone)]
pub struct PgRootedFetchResolver {
    repository: PgV3Repository,
    principal: PrincipalContext,
    policy_set_id: ObjectId,
    authorization_epoch: u64,
}

impl PgRootedFetchResolver {
    pub fn new(
        repository: PgV3Repository,
        principal: PrincipalContext,
        policy_set_id: ObjectId,
        authorization_epoch: u64,
    ) -> Self {
        Self {
            repository,
            principal,
            policy_set_id,
            authorization_epoch,
        }
    }

    /// Every claim needs the Space first, then its own target.
    async fn authorize_claims(
        &self,
        space_id: &SpaceId,
        claims: &[FetchClaim],
    ) -> V3StoreResult<Vec<bool>> {
        let authorizer = self.repository.authorizer();
        let space = AuthorizationTarget::Space(space_id.clone());
        let mut check = AuthorizationCheck {
            principal: self.principal.clone(),
            action: V3Action::FetchObject,
            target: space.clone(),
            policy_set_id: self.policy_set_id.clone(),
            authorization_epoch: self.authorization_epoch,
        };
        let mut targets = vec![space.clone()];
        targets.extend(claims.iter().map(|claim| match claim {
            FetchClaim::Object {
                repo_path: Some(repo_path),
                ..
            }
            | FetchClaim::File { repo_path, .. } => AuthorizationTarget::Path {
                space_id: space_id.clone(),
                repo_path: repo_path.clone(),
            },
            FetchClaim::Object { object, .. } => AuthorizationTarget::Object {
                space_id: space_id.clone(),
                object_id: object.object_id.clone(),
            },
            FetchClaim::AuthorizationSnapshot { .. } => space.clone(),
        }));
        let decisions = authorizer.authorize_targets(&check, &targets).await?;
        let general = &decisions[0];
        let mut allowed = Vec::with_capacity(claims.len());
        for (claim, decision) in claims.iter().zip(&decisions[1..]) {
            allowed.push(match claim {
                FetchClaim::AuthorizationSnapshot {
                    authorization_snapshot_id,
                    purpose: AuditPurpose::Audit | AuditPurpose::Administration,
                } => {
                    let check = AuthorizationCheck {
                        action: V3Action::ReadAuditEvidence,
                        target: AuthorizationTarget::Object {
                            space_id: space_id.clone(),
                            object_id: authorization_snapshot_id.clone(),
                        },
                        ..check.clone()
                    };
                    authorizer.authorize(&check).await?.allowed
                }
                _ if !general.allowed => false,
                FetchClaim::File { .. }
                | FetchClaim::Object {
                    repo_path: Some(_), ..
                } if general.content_restricted => {
                    match self.restricted_target(space_id, claim).await? {
                        Some(target) => {
                            check.target = target;
                            authorizer.authorize(&check).await?.allowed
                        }
                        None => false,
                    }
                }
                _ => decision.allowed,
            });
        }
        Ok(allowed)
    }

    async fn resolve_root(
        &self,
        space_id: &SpaceId,
        root: &AuthorizationRoot,
    ) -> V3StoreResult<Option<ObjectId>> {
        let value = match root {
            AuthorizationRoot::Step { step_id } => sqlx::query_scalar::<_, String>(
                "SELECT step_id FROM space_steps WHERE space_id=$1 AND step_id=$2",
            )
            .bind(space_id.as_str())
            .bind(step_id.as_str())
            .fetch_optional(self.repository.pool())
            .await?,
            AuthorizationRoot::LayerHead {
                layer_id,
                generation,
                head_step_id,
            } => sqlx::query_scalar::<_, String>(
                r#"
                SELECT h.step_id
                FROM spaces s
                JOIN repository_view_layer_heads h
                  ON h.space_id=s.space_id
                 AND h.repository_view_id=s.current_repository_view_id
                WHERE s.space_id=$1 AND s.current_repository_view_generation=$2
                  AND h.layer_id=$3 AND h.step_id=$4
                "#,
            )
            .bind(space_id.as_str())
            .bind(i64_from_u64(*generation)?)
            .bind(layer_id.as_str())
            .bind(head_step_id.as_str())
            .fetch_optional(self.repository.pool())
            .await?,
            AuthorizationRoot::Product { product } => sqlx::query_scalar::<_, String>(
                "SELECT product_object_id FROM products WHERE space_id=$1 AND product_object_id=$2 AND logical_id=$3",
            )
            .bind(space_id.as_str())
            .bind(product.object_id().as_str())
            .bind(product.logical_id().as_str())
            .fetch_optional(self.repository.pool())
            .await?,
            AuthorizationRoot::RepositoryView { repository_view_id } => {
                sqlx::query_scalar::<_, String>(
                    "SELECT repository_view_id FROM repository_views WHERE space_id=$1 AND repository_view_id=$2",
                )
                .bind(space_id.as_str())
                .bind(repository_view_id.as_str())
                .fetch_optional(self.repository.pool())
                .await?
            }
            AuthorizationRoot::PolicySet { policy_set_id } => sqlx::query_scalar::<_, String>(
                "SELECT policy_set_id FROM policy_sets WHERE space_id=$1 AND policy_set_id=$2",
            )
            .bind(space_id.as_str())
            .bind(policy_set_id.as_str())
            .fetch_optional(self.repository.pool())
            .await?,
        };
        value
            .map(|value| {
                ObjectId::parse(value)
                    .map_err(|_| V3StoreError::CorruptObject("invalid root ObjectId".into()))
            })
            .transpose()
    }

    /// The newest verified reconstruction of each file, or the first preferred
    /// one, whose chunks are all available in this Space.
    async fn select_manifests(
        &self,
        space_id: &SpaceId,
        files: &[(&str, &[FileManifestId])],
    ) -> V3StoreResult<BTreeMap<usize, FileManifestId>> {
        let file_ids: Vec<_> = files.iter().map(|(file_id, _)| *file_id).collect();
        let preferred: Vec<_> = files
            .iter()
            .map(|(_, ids)| {
                ids.iter()
                    .map(|id| id.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        let rows = sqlx::query(
            r#"
            SELECT f.ordinal, selected.file_manifest_id
            FROM UNNEST($2::TEXT[],$3::TEXT[]) WITH ORDINALITY AS f(file_id,preferred,ordinal)
            CROSS JOIN LATERAL (
                SELECT m.file_manifest_id
                FROM file_manifests m
                WHERE m.file_id=f.file_id
                  AND (SELECT availability_state FROM space_object_availability
                       WHERE space_id=$1 AND object_id=m.file_manifest_id)='available'
                  AND NOT EXISTS (
                      SELECT 1 FROM file_manifest_chunks mc
                      WHERE mc.file_manifest_id=m.file_manifest_id
                        AND (SELECT availability_state FROM space_object_availability
                             WHERE space_id=$1 AND object_id=mc.chunk_id) IS DISTINCT FROM 'available'
                  )
                ORDER BY CASE WHEN f.preferred='' THEN 0
                              ELSE array_position(string_to_array(f.preferred,','), m.file_manifest_id) END NULLS LAST,
                         m.reconstruction_verified_at DESC, m.file_manifest_id COLLATE "C"
                LIMIT 1
            ) selected
            "#,
        )
        .bind(space_id.as_str())
        .bind(file_ids)
        .bind(preferred)
        .fetch_all(self.repository.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let id = FileManifestId::parse(row.get::<String, _>("file_manifest_id"))
                    .map_err(|_| V3StoreError::CorruptObject("invalid FileManifestId".into()))?;
                Ok((row.get::<i64, _>("ordinal") as usize - 1, id))
            })
            .collect()
    }
}

fn denied(claim: &FetchClaim) -> DeniedCode {
    match claim {
        FetchClaim::AuthorizationSnapshot { .. } => DeniedCode::AuditDenied,
        FetchClaim::Object {
            repo_path: Some(_), ..
        }
        | FetchClaim::File { .. } => DeniedCode::PathDenied,
        _ => DeniedCode::NotReachable,
    }
}

#[async_trait]
impl RootedFetchAvailability for PgRootedFetchResolver {
    async fn resolve(
        &self,
        space_id: &SpaceId,
        claim: &FetchClaim,
    ) -> V3StoreResult<ClaimResolution> {
        let mut resolved = self
            .resolve_all(space_id, std::slice::from_ref(claim))
            .await?;
        Ok(resolved.remove(0))
    }

    async fn resolve_all(
        &self,
        space_id: &SpaceId,
        claims: &[FetchClaim],
    ) -> V3StoreResult<Vec<ClaimResolution>> {
        let pool = self.repository.pool();
        let mut refused: Vec<_> = self
            .authorize_claims(space_id, claims)
            .await?
            .into_iter()
            .zip(claims)
            .map(|(allowed, claim)| (!allowed).then(|| denied(claim)))
            .collect();

        let mut roots = BTreeMap::new();
        let mut paths = BTreeMap::<ObjectId, Vec<(usize, PathClaim)>>::new();
        let mut anywhere = BTreeMap::<ObjectId, Vec<(usize, &str)>>::new();
        for (index, claim) in claims.iter().enumerate() {
            let (FetchClaim::Object { root, .. } | FetchClaim::File { root, .. }) = claim else {
                continue;
            };
            if refused[index].is_some() {
                continue;
            }
            let key = serde_json::to_vec(root).map_err(|e| V3StoreError::Backend(e.to_string()))?;
            if !roots.contains_key(&key) {
                roots.insert(key.clone(), self.resolve_root(space_id, root).await?);
            }
            let Some(root) = &roots[&key] else {
                refused[index] = Some(DeniedCode::InvalidRoot);
                continue;
            };
            let claimed = match claim {
                FetchClaim::Object {
                    object,
                    repo_path: Some(path),
                    ..
                } => PathClaim {
                    target: object.object_id.as_str(),
                    path: path.as_str(),
                    file: false,
                },
                FetchClaim::File {
                    file_id, repo_path, ..
                } => PathClaim {
                    target: file_id.as_str(),
                    path: repo_path.as_str(),
                    file: true,
                },
                FetchClaim::Object { object, .. } => {
                    anywhere
                        .entry(root.clone())
                        .or_default()
                        .push((index, object.object_id.as_str()));
                    continue;
                }
                FetchClaim::AuthorizationSnapshot { .. } => continue,
            };
            paths
                .entry(root.clone())
                .or_default()
                .push((index, claimed));
        }
        for (root, claimed) in anywhere {
            let targets: Vec<_> = claimed.iter().map(|(_, target)| *target).collect();
            let found = rooted_reachable(pool, space_id, &root, &targets).await?;
            for (index, target) in claimed {
                if !found.contains(target) {
                    refused[index] = Some(DeniedCode::NotReachable);
                }
            }
        }
        for (root, claimed) in paths {
            let (indexes, claimed): (Vec<_>, Vec<_>) = claimed.into_iter().unzip();
            let found = rooted_reachable_paths(pool, space_id, &root, &claimed).await?;
            for (position, index) in indexes.into_iter().enumerate() {
                if !found.contains(&position) {
                    refused[index] = Some(DeniedCode::NotReachable);
                }
            }
        }

        let (file_indexes, files): (Vec<_>, Vec<_>) = claims
            .iter()
            .enumerate()
            .filter(|(index, _)| refused[*index].is_none())
            .filter_map(|(index, claim)| match claim {
                FetchClaim::File {
                    file_id,
                    preferred_manifest_ids,
                    ..
                } => Some((index, (file_id.as_str(), preferred_manifest_ids.as_slice()))),
                _ => None,
            })
            .unzip();
        let manifests: BTreeMap<_, _> = self
            .select_manifests(space_id, &files)
            .await?
            .into_iter()
            .map(|(position, manifest)| (file_indexes[position], manifest))
            .collect();
        let manifest_ids: Vec<_> = manifests.values().map(|id| id.as_str()).collect();
        let mut wanted = manifest_ids.clone();
        wanted.extend(claims.iter().filter_map(|claim| match claim {
            FetchClaim::Object { object, .. } => Some(object.object_id.as_str()),
            FetchClaim::AuthorizationSnapshot {
                authorization_snapshot_id,
                ..
            } => Some(authorization_snapshot_id.as_str()),
            FetchClaim::File { .. } => None,
        }));
        let descriptors = super::load_space_descriptors(pool, space_id, &wanted).await?;
        let chunks = chunks::descriptors(pool, space_id, &manifest_ids).await?;

        let mut resolutions = Vec::with_capacity(claims.len());
        for (index, claim) in claims.iter().enumerate() {
            if let Some(code) = refused[index] {
                resolutions.push(ClaimResolution::Denied(code));
                continue;
            }
            let (object_id, kind) = match claim {
                FetchClaim::Object { object, .. } => (&object.object_id, object.kind),
                FetchClaim::AuthorizationSnapshot {
                    authorization_snapshot_id,
                    ..
                } => (authorization_snapshot_id, ObjectKind::AuthorizationSnapshot),
                FetchClaim::File { file_id, .. } => {
                    let Some(manifest) = manifests.get(&index) else {
                        resolutions.push(ClaimResolution::Denied(DeniedCode::NoVerifiedManifest));
                        continue;
                    };
                    let manifest_descriptor = descriptors
                        .get(manifest.as_str())
                        .cloned()
                        .ok_or_else(|| V3StoreError::CorruptObject("missing manifest".into()))?;
                    let chunk_descriptors =
                        chunks.get(manifest.as_str()).cloned().unwrap_or_default();
                    let mut descriptors = vec![manifest_descriptor.clone()];
                    descriptors.extend(chunk_descriptors.iter().cloned());
                    resolutions.push(ClaimResolution::Available {
                        descriptors,
                        file_manifest_selection: Some(FileManifestSelection {
                            file_id: file_id.clone(),
                            file_manifest_id: manifest.clone(),
                            manifest_descriptor,
                            chunk_descriptors,
                        }),
                    });
                    continue;
                }
            };
            resolutions.push(match descriptors.get(object_id.as_str()) {
                Some(descriptor) if descriptor.kind == kind => ClaimResolution::Available {
                    descriptors: vec![descriptor.clone()],
                    file_manifest_selection: None,
                },
                _ => ClaimResolution::Denied(DeniedCode::NotAvailable),
            });
        }
        Ok(resolutions)
    }
}

pub(crate) fn object_kind(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::Step => "step",
        ObjectKind::RepositoryView => "repository_view",
        ObjectKind::Chunk => "chunk",
        ObjectKind::FileManifest => "file_manifest",
        ObjectKind::Tree => "tree",
        ObjectKind::Conflict => "conflict",
        ObjectKind::Symlink => "symlink",
        ObjectKind::Tombstone => "tombstone",
        ObjectKind::Evidence => "evidence",
        ObjectKind::Product => "product",
        ObjectKind::PolicySet => "policy_set",
        ObjectKind::AuthorizationSnapshot => "authorization_snapshot",
    }
}

pub(crate) fn compression(value: Compression) -> &'static str {
    match value {
        Compression::Identity => "identity",
        Compression::Zstd => "zstd",
    }
}

pub(crate) fn i64_from_u64(value: u64) -> V3StoreResult<i64> {
    i64::try_from(value).map_err(|_| V3StoreError::InvalidCapability)
}

fn token_digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn verify_stored_descriptor(
    row: &sqlx::postgres::PgRow,
    descriptor: &ObjectDescriptor,
) -> V3StoreResult<()> {
    let canonical = i64_from_u64(descriptor.canonical_byte_len)?;
    let encoded = i64_from_u64(descriptor.encoded_byte_len)?;
    if row.get::<String, _>("object_kind") != object_kind(descriptor.kind)
        || row.get::<i64, _>("canonical_byte_length") != canonical
        || row.get::<i64, _>("encoded_byte_length") != encoded
        || row.get::<String, _>("compression") != compression(descriptor.compression)
    {
        return Err(V3StoreError::InvalidCapability);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_digests_do_not_store_bearer_secret() {
        let digest = token_digest("bearer-secret");
        assert_ne!(digest, "bearer-secret");
        assert_eq!(digest, token_digest("bearer-secret"));
    }
}
