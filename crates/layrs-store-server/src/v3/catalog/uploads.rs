//! Admission of uploaded objects. Uploads of one plan that wait for the catalog
//! together are recorded by one transaction, each with all of its own checks.
use super::super::closure::{MAX_OBJECT_BYTES, insert_manifests, verified_manifests};
use super::*;
use futures_util::{StreamExt, TryStreamExt, stream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Uploads recorded by one transaction, together at most one large object.
const UPLOAD_BATCH: usize = 64;
/// Objects of one batch read back at the same time, one chunk each in memory.
const VERIFIED_TOGETHER: usize = 4;

struct Waiting {
    request: CompleteUploadRequest,
    admitted: Mutex<Option<CompleteUploadOutcome>>,
}
/// Uploads that wait for the catalog writer of one repository.
#[derive(Clone, Default)]
pub(crate) struct UploadQueue(Arc<Mutex<Vec<Arc<Waiting>>>>);
impl UploadQueue {
    fn join(&self, request: CompleteUploadRequest) -> Queued<'_> {
        let upload = Arc::new(Waiting {
            request,
            admitted: Mutex::default(),
        });
        locked(&self.0).push(upload.clone());
        Queued {
            queue: self,
            upload,
        }
    }
}
/// Leaves the queue when its request ends, answered or abandoned.
struct Queued<'a> {
    queue: &'a UploadQueue,
    upload: Arc<Waiting>,
}
impl Queued<'_> {
    /// This upload, then the others of its plan that still wait. An upload
    /// some writer already took without an answer is recorded alone.
    fn take_batch(&self) -> Vec<Arc<Waiting>> {
        let mut queue = locked(&self.queue.0);
        let mut batch = vec![self.upload.clone()];
        if !queue.iter().any(|other| Arc::ptr_eq(other, &self.upload)) {
            return batch;
        }
        let mut bytes = self.upload.request.descriptor.canonical_byte_len;
        queue.retain(|other| {
            if Arc::ptr_eq(other, &self.upload) {
                return false;
            }
            let length = other.request.descriptor.canonical_byte_len;
            let joins = batch.len() < UPLOAD_BATCH
                && bytes.saturating_add(length) <= MAX_OBJECT_BYTES
                && other.request.actor == self.upload.request.actor
                && other.request.principal == self.upload.request.principal
                && batch.iter().all(|taken| {
                    taken.request.descriptor.object_id != other.request.descriptor.object_id
                });
            if joins {
                bytes += length;
                batch.push(other.clone());
            }
            !joins
        });
        batch
    }
}
impl Drop for Queued<'_> {
    fn drop(&mut self) {
        locked(&self.queue.0).retain(|other| !Arc::ptr_eq(other, &self.upload));
    }
}
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PgCatalogStore {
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
        let queued = self.repository.uploads().join(request);
        let _budget_writer = self.repository.cas_budget_writer().await;
        if let Some(outcome) = locked(&queued.upload.admitted).take() {
            return Ok(outcome);
        }
        let batch = queued.take_batch();
        if batch.len() > 1 {
            let requests: Vec<_> = batch.iter().map(|upload| &upload.request).collect();
            // A refused upload never refuses the others: each is then recorded
            // alone, by its own request.
            if let Ok(outcomes) = self.record_uploads(&requests).await {
                for (upload, outcome) in batch.iter().zip(&outcomes) {
                    *locked(&upload.admitted) = Some(*outcome);
                }
                return Ok(outcomes[0]);
            }
        }
        let outcomes = self.record_uploads(&[&queued.upload.request]).await?;
        Ok(outcomes[0])
    }

    /// Records distinct objects of one plan, all or none.
    async fn record_uploads(
        &self,
        uploads: &[&CompleteUploadRequest],
    ) -> V3StoreResult<Vec<CompleteUploadOutcome>> {
        let CompleteUploadRequest {
            principal, actor, ..
        } = uploads[0];
        let descriptors: Vec<_> = uploads.iter().map(|u| u.descriptor.clone()).collect();
        let object_ids: Vec<_> = descriptors.iter().map(|d| d.object_id.as_str()).collect();
        let mut tx = self.repository.pool().begin().await?;
        self.repository.lock_cas_budget(&mut tx).await?;
        super::super::transaction_store::lock_identity(&mut tx, principal, &actor.space_id).await?;
        sqlx::query("SELECT space_id FROM spaces WHERE space_id=$1 FOR NO KEY UPDATE")
            .bind(actor.space_id.as_str())
            .execute(&mut *tx)
            .await?;

        let binding = self.verify_capabilities(&mut tx, uploads).await?;
        let check = AuthorizationCheck {
            principal: principal.clone(),
            action: V3Action::CompleteUpload,
            target: AuthorizationTarget::Space(actor.space_id.clone()),
            policy_set_id: binding.policy_set_id,
            authorization_epoch: actor.authorization_epoch,
        };
        let checks: Vec<_> = descriptors
            .iter()
            .map(|descriptor| {
                check.at(AuthorizationTarget::Object {
                    space_id: actor.space_id.clone(),
                    object_id: descriptor.object_id.clone(),
                })
            })
            .collect();
        let authorizer = self.repository.authorizer();
        for decision in authorizer.authorize_all(&checks).await? {
            require_allowed(decision)?;
        }

        for space in [None, Some(&actor.space_id)] {
            self.repository
                .check_cas_budget(&mut tx, space, &descriptors)
                .await?;
        }
        let cas = self.repository.cas();
        let prepared: Vec<_> = stream::iter(&descriptors)
            .map(|descriptor| cas.verify_existing(descriptor))
            .buffered(VERIFIED_TOGETHER)
            .boxed()
            .try_collect()
            .await?;
        for (descriptor, prepared) in descriptors.iter().zip(&prepared) {
            if prepared.descriptor != *descriptor
                || prepared.storage_key.is_empty()
                || prepared.store_id.is_empty()
                || prepared.store_id != binding.store_id
            {
                return Err(V3StoreError::InvalidCapability);
            }
        }
        install_objects(&mut tx, &prepared.iter().collect::<Vec<_>>())
            .await
            .map_err(|error| match error {
                V3StoreError::CorruptObject(_) => V3StoreError::InvalidCapability,
                error => error,
            })?;

        let manifests: Vec<_> = descriptors
            .iter()
            .filter(|descriptor| descriptor.kind == ObjectKind::FileManifest)
            .collect();
        let (manifests, _) =
            verified_manifests(&self.repository, &actor.space_id, &manifests, &mut 0).await?;
        let manifests: Vec<_> = manifests.into_iter().collect::<V3StoreResult<_>>()?;
        insert_manifests(&mut tx, &manifests.iter().collect::<Vec<_>>()).await?;

        let admitted = admit_to_space(&mut tx, &actor.space_id, &object_ids).await?;
        tx.commit().await?;

        Ok(object_ids
            .iter()
            .map(|id| {
                if admitted.contains(*id) {
                    CompleteUploadOutcome::Admitted
                } else {
                    CompleteUploadOutcome::AlreadyAdmitted
                }
            })
            .collect())
    }

    /// Locks the plan and the capabilities of `uploads`, and refuses them all
    /// unless each one is still valid for its object.
    async fn verify_capabilities(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        uploads: &[&CompleteUploadRequest],
    ) -> V3StoreResult<PlanBinding> {
        let bindings = lock_capabilities(tx, uploads).await?;
        let bound = bindings.iter().map(|row| row.get::<i64, _>("ordinal"));
        if !bound.eq(1..=uploads.len() as i64) {
            return Err(V3StoreError::InvalidCapability);
        }
        for (upload, binding) in uploads.iter().zip(&bindings) {
            let epoch: i64 = binding.get("authorization_epoch");
            if epoch != i64_from_u64(upload.actor.authorization_epoch)? {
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
            verify_stored_descriptor(binding, &upload.descriptor)?;
            self.repository.capabilities().verify_upload(
                &upload.capability_token,
                &upload.actor,
                &upload.descriptor,
                u64::try_from(epoch).map_err(|_| V3StoreError::InvalidCapability)?,
                upload.now_unix_seconds,
            )?;
        }
        Ok(PlanBinding {
            policy_set_id: ObjectId::parse(bindings[0].get::<String, _>("current_policy_set_id"))
                .map_err(|_| V3StoreError::InvalidCapability)?,
            store_id: bindings[0].get("expected_store_id"),
        })
    }
}

/// One row for each of `uploads` that its plan expects, in their order: what
/// binds its capability, all of it locked.
async fn lock_capabilities(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    uploads: &[&CompleteUploadRequest],
) -> V3StoreResult<Vec<sqlx::postgres::PgRow>> {
    let actor = &uploads[0].actor;
    let object_ids: Vec<_> = uploads
        .iter()
        .map(|u| u.descriptor.object_id.as_str())
        .collect();
    let descriptor_digests = uploads
        .iter()
        .map(|u| {
            Ok(
                super::super::capability::digest_json("layrs.sync.v3/descriptor", &u.descriptor)?
                    .to_string(),
            )
        })
        .collect::<V3StoreResult<Vec<_>>>()?;
    let token_digests: Vec<_> = uploads
        .iter()
        .map(|u| token_digest(&u.capability_token))
        .collect();
    let now = uploads
        .iter()
        .map(|u| i64_from_u64(u.now_unix_seconds))
        .collect::<V3StoreResult<Vec<_>>>()?;
    Ok(sqlx::query(
        r#"
        SELECT u.ordinal,
               p.status AS principal_status,
               s.lifecycle_state,
               s.authorization_epoch,
               s.current_policy_set_id,
               d.store_id AS expected_store_id,
               op.expires_at > to_timestamp(u.now) AS unexpired,
               uc.expires_at > to_timestamp(u.now) AS capability_unexpired,
               op.expires_at = uc.expires_at AS expiry_matches,
               op.plan_state,
               opi.object_kind,
               opi.canonical_byte_length,
               opi.encoded_byte_length,
               opi.compression,
               wm.state AS membership_state
        FROM object_plans op
        CROSS JOIN UNNEST($7::TEXT[],$8::TEXT[],$9::TEXT[],$10::BIGINT[])
            WITH ORDINALITY AS u(object_id,descriptor_digest,token_digest,now,ordinal)
        JOIN object_plan_items opi
          ON opi.plan_id = op.plan_id
         AND opi.object_id = u.object_id
         AND opi.descriptor_digest = u.descriptor_digest
         AND opi.disposition = 'missing'
        JOIN upload_capabilities uc
          ON uc.plan_id = op.plan_id
         AND uc.item_ordinal = opi.ordinal
         AND uc.object_id = opi.object_id
         AND uc.token_digest = u.token_digest
        JOIN spaces s ON s.space_id = op.space_id
        JOIN workspaces w ON w.workspace_id = s.workspace_id
        JOIN deployments d ON d.deployment_id = w.deployment_id
        JOIN principals p ON p.principal_id = op.principal_id
        JOIN workspace_memberships wm
          ON wm.workspace_id = s.workspace_id
         AND wm.principal_id = p.principal_id
        WHERE op.plan_id = $1
          AND op.space_id = $2
          AND op.client_id = $3
          AND op.request_id = $4
          AND op.principal_id = $5
          AND op.authorization_epoch = $6
        ORDER BY u.ordinal
        FOR UPDATE OF op, uc
        "#,
    )
    .bind(actor.plan_id.as_str())
    .bind(actor.space_id.as_str())
    .bind(actor.client_id.as_str())
    .bind(actor.request_id.as_str())
    .bind(actor.principal_id.as_str())
    .bind(i64_from_u64(actor.authorization_epoch)?)
    .bind(&object_ids)
    .bind(&descriptor_digests)
    .bind(&token_digests)
    .bind(&now)
    .fetch_all(&mut **tx)
    .await?)
}

/// What the Space of a plan requires of its uploads.
struct PlanBinding {
    policy_set_id: ObjectId,
    store_id: String,
}

/// Makes objects available to `space`. Returns those that were not yet.
async fn admit_to_space(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    space: &SpaceId,
    object_ids: &[&str],
) -> V3StoreResult<BTreeSet<String>> {
    let mut admitted: BTreeSet<String> = sqlx::query_scalar(
        r#"
        INSERT INTO space_object_availability (space_id, object_id, availability_state)
        SELECT $1, UNNEST($2::TEXT[]), 'available'
        ON CONFLICT (space_id, object_id) DO NOTHING
        RETURNING object_id
        "#,
    )
    .bind(space.as_str())
    .bind(object_ids)
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();
    if admitted.len() < object_ids.len() {
        let promoted: Vec<String> = sqlx::query_scalar(
            r#"
            UPDATE space_object_availability SET availability_state='available'
            WHERE space_id=$1 AND object_id=ANY($2) AND availability_state='leased_orphan'
            RETURNING object_id
            "#,
        )
        .bind(space.as_str())
        .bind(object_ids)
        .fetch_all(&mut **tx)
        .await?;
        admitted.extend(promoted);
        let available: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM space_object_availability WHERE space_id=$1 AND object_id=ANY($2) AND availability_state='available'",
        )
        .bind(space.as_str())
        .bind(object_ids)
        .fetch_one(&mut **tx)
        .await?;
        if available != object_ids.len() as i64 {
            return Err(V3StoreError::InvalidCapability);
        }
    }
    Ok(admitted)
}
