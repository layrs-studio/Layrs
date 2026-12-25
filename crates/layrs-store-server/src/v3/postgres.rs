use std::sync::Arc;

use sqlx::{PgPool, Postgres, Row, Transaction};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::stream;
use layrs_core::scm::{ObjectId, SpaceId, StepId};
use layrs_sync::v3::{ObjectDescriptor, ObjectKind};

use super::{
    AuthorizationCheck, CapabilityCodec, PolicyAuthorizer, PrincipalContext, ServerCas,
    SpaceAuthority, V3StoreError, V3StoreResult, require_allowed, schema,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCasObject {
    pub descriptor: ObjectDescriptor,
    pub store_id: String,
    pub storage_key: String,
    pub backend_etag: Option<String>,
}

/// Backend-specific CAS/catalog bridge. The CAS implementation must finish
/// and verify durable installation before returning a catalog binding. A later
/// PostgreSQL rollback may therefore leave a safe, unreachable CAS orphan.
#[async_trait]
pub trait CatalogedCas: ServerCas + Send + Sync {
    async fn verify_existing(
        &self,
        descriptor: &ObjectDescriptor,
    ) -> V3StoreResult<PreparedCasObject>;

    async fn prepare_generated(
        &self,
        kind: ObjectKind,
        canonical_bytes: Bytes,
    ) -> V3StoreResult<PreparedCasObject>;

    /// Makes an object durable as its canonical bytes, which `id` names.
    async fn store_canonical(
        &self,
        kind: ObjectKind,
        id: ObjectId,
        bytes: Vec<u8>,
    ) -> V3StoreResult<PreparedCasObject> {
        let descriptor = ObjectDescriptor::uncompressed(kind, id, bytes.len() as u64);
        let body = Box::pin(stream::once(async move { Ok(Bytes::from(bytes)) }));
        self.put_if_absent(&descriptor, body).await?;
        self.verify_existing(&descriptor).await
    }
}

#[derive(Clone)]
pub struct PgV3Repository {
    pool: PgPool,
    cas: Arc<dyn CatalogedCas>,
    capabilities: CapabilityCodec,
    authorizer: Arc<dyn PolicyAuthorizer>,
    quotas: super::CasQuotas,
    budget_writer: Arc<tokio::sync::Mutex<()>>,
    uploads: super::catalog::UploadQueue,
    answer_turns: super::step_closure::AnswerTurns,
}

impl PgV3Repository {
    pub fn new(
        pool: PgPool,
        cas: Arc<dyn CatalogedCas>,
        capabilities: CapabilityCodec,
        authorizer: Arc<dyn PolicyAuthorizer>,
    ) -> Self {
        Self {
            pool,
            cas,
            capabilities,
            authorizer,
            quotas: super::CasQuotas::default(),
            budget_writer: Arc::new(tokio::sync::Mutex::new(())),
            uploads: Default::default(),
            answer_turns: Default::default(),
        }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn require(&self, check: &AuthorizationCheck) -> V3StoreResult<()> {
        require_allowed(self.authorizer.authorize(check).await?)
    }

    /// Refuses a Step the Space does not have.
    pub(crate) async fn require_step(&self, space: &SpaceId, step: &StepId) -> V3StoreResult<()> {
        let admitted = "SELECT EXISTS(SELECT 1 FROM space_steps WHERE space_id=$1 AND step_id=$2)";
        let admitted = sqlx::query_scalar(admitted)
            .bind(space.as_str())
            .bind(step.as_str());
        if admitted.fetch_one(&self.pool).await? {
            Ok(())
        } else {
            Err(V3StoreError::NotFound)
        }
    }

    /// A transaction during which neither the account of `principal` nor what
    /// `authority` says can change. It locks in the order the writers do.
    pub(crate) async fn begin_current(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
    ) -> V3StoreResult<Transaction<'_, Postgres>> {
        let mut tx = self.pool.begin().await?;
        super::transaction_store::lock_identity(&mut tx, principal, &authority.space_id).await?;
        let row = sqlx::query("SELECT current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1 FOR SHARE")
            .bind(authority.space_id.as_str()).fetch_one(&mut *tx).await?;
        authority.recheck(&row)?;
        Ok(tx)
    }

    pub fn with_quotas(mut self, quotas: super::CasQuotas) -> V3StoreResult<Self> {
        self.quotas = quotas.validate()?;
        Ok(self)
    }

    pub fn quotas(&self) -> super::CasQuotas {
        self.quotas
    }

    pub(crate) async fn cas_budget_writer(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.budget_writer.clone().lock_owned().await
    }

    pub(super) fn uploads(&self) -> &super::catalog::UploadQueue {
        &self.uploads
    }

    pub(super) fn answer_turns(&self) -> &super::step_closure::AnswerTurns {
        &self.answer_turns
    }

    pub fn cas(&self) -> &Arc<dyn CatalogedCas> {
        &self.cas
    }

    pub fn capabilities(&self) -> &CapabilityCodec {
        &self.capabilities
    }

    pub fn authorizer(&self) -> &Arc<dyn PolicyAuthorizer> {
        &self.authorizer
    }

    /// Refuses a connection that is not explicitly a member of the baseline's
    /// NOLOGIN writer role. Deployments should call this once during startup;
    /// tests using the migration owner can intentionally omit it.
    pub async fn verify_writer_membership(&self) -> V3StoreResult<()> {
        self.verify_schema().await?;
        let row = sqlx::query(
            r#"
            SELECT current_user AS current_login,
                   m.writer_role_name,
                   pg_has_role(current_user, m.writer_role_name, 'MEMBER') AS is_member
            FROM schema_metadata m
            WHERE m.singleton_id = 1
            "#,
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|error| V3StoreError::Backend(error.to_string()))?;
        let role: String = row.get("writer_role_name");
        let member: bool = row.get("is_member");
        if !member || !role.starts_with("layrs_v3_w_") {
            return Err(V3StoreError::Backend(
                "database login is not a member of the Sync V3 writer role".into(),
            ));
        }
        Ok(())
    }

    pub async fn verify_schema(&self) -> V3StoreResult<()> {
        let row = sqlx::query(schema::METADATA_PROBE_SQL)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| V3StoreError::Backend(error.to_string()))?;
        let metadata = row.as_ref().map(|row| schema::SchemaMetadata {
            schema_version: row.get("schema_version"),
            protocol_version: row.get("protocol_version"),
            baseline_migration: row.get("baseline_migration"),
            schema_contract_checksum: row.get("schema_contract_checksum"),
            catalog_fingerprint: row.get("catalog_fingerprint"),
            actual_catalog_fingerprint: row.get("actual_catalog_fingerprint"),
        });
        schema::verify_metadata(metadata).map_err(|error| V3StoreError::Backend(error.to_string()))
    }
}
