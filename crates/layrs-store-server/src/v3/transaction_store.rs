//! Native transaction admission. Preparation performs CAS I/O outside the final
//! transaction; the final transaction rechecks identity, membership and roots.
mod commit;
mod prepare;
mod recheck;
pub(crate) use commit::insert_view;

use super::closure::VerifiedClosure;
use super::path_patch_scope::ScopedPatch;
use super::transaction_plan::{Checked, PlannedView, Stop, decided, refuse, reject};
use super::{
    EventCursorCodec, PgV3Repository, PreparedCasObject, PrincipalContext, SpaceAuthority,
    V3StoreError, V3StoreResult, collaboration, i64_from_u64, transaction_choose,
    transaction_policy,
};
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt, stream};
use layrs_core::scm::{ObjectId, RepositoryView, SpaceId, Step, Timestamp};
use layrs_sync::v3::*;
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use std::collections::BTreeSet;

#[derive(Debug)]
pub enum TransactionServiceError {
    Store(V3StoreError),
    RequestDigestMismatch,
    IdempotencyDigestMismatch,
    Busy,
}
impl From<sqlx::Error> for TransactionServiceError {
    fn from(error: sqlx::Error) -> Self {
        V3StoreError::from(error).into()
    }
}
impl From<V3StoreError> for TransactionServiceError {
    fn from(e: V3StoreError) -> Self {
        Self::Store(e)
    }
}

pub struct PersistedReceipt {
    pub receipt: SyncTransactionReceipt,
    pub canonical_jcs: Vec<u8>,
}

#[derive(Clone)]
pub struct PgTransactionStore {
    repository: PgV3Repository,
    cursors: EventCursorCodec,
}

/// A request, who sends it, and the patch it was built from.
#[derive(Clone, Copy)]
struct Submission<'a> {
    principal: &'a PrincipalContext,
    request: &'a SyncTransactionRequest,
    scope: Option<&'a ScopedPatch>,
}

impl PgTransactionStore {
    pub fn new(repository: PgV3Repository, cursors: EventCursorCodec) -> Self {
        Self {
            repository,
            cursors,
        }
    }

    pub async fn transact(
        &self,
        principal: &PrincipalContext,
        request: &SyncTransactionRequest,
    ) -> Result<PersistedReceipt, TransactionServiceError> {
        let submission = Submission {
            principal,
            request,
            scope: None,
        };
        self.submit(submission).await
    }

    pub(crate) async fn transact_scoped(
        &self,
        principal: &PrincipalContext,
        request: &SyncTransactionRequest,
        scope: &ScopedPatch,
    ) -> Result<PersistedReceipt, TransactionServiceError> {
        let submission = Submission {
            principal,
            request,
            scope: Some(scope),
        };
        self.submit(submission).await
    }

    async fn submit(
        &self,
        submission: Submission<'_>,
    ) -> Result<PersistedReceipt, TransactionServiceError> {
        let Submission {
            principal, request, ..
        } = submission;
        if request.computed_request_digest().map_err(json_error)? != request.request_digest {
            return Err(TransactionServiceError::RequestDigestMismatch);
        }
        let reference = TransactionReference::from(request);
        // Retries only prepare against a fresh authority; they never repeat accepted effects.
        for _ in 0..3 {
            if let Some(stored) = self.replay(principal, &reference).await? {
                return Ok(stored);
            }
            let mut prepared = self.prepare(submission).await?;
            let _budget_writer = self.repository.cas_budget_writer().await;
            let mut tx = self.repository.pool().begin().await?;
            self.repository.lock_cas_budget(&mut tx).await?;
            let reviewers =
                collaboration::gates::lock_reviewers(&mut tx, &request.space_id).await?;
            lock_identity(&mut tx, principal, &request.space_id).await?;
            let space = sqlx::query("SELECT current_repository_view_id,current_repository_view_generation,current_policy_set_id,authorization_epoch,next_event_sequence FROM spaces WHERE space_id=$1 AND lifecycle_state='ready' FOR UPDATE")
                .bind(request.space_id.as_str()).fetch_optional(&mut *tx).await?.ok_or(V3StoreError::InvalidCapability)?;
            if let Some(stored) = replay_in(&mut tx, principal, &reference).await? {
                tx.commit().await?;
                return Ok(stored);
            }
            if !is_under(&space, &prepared.authority)? {
                tx.rollback().await?;
                continue;
            }
            self.recheck(&mut tx, submission, &reviewers, &mut prepared)
                .await?;
            let next_sequence = space.get::<i64, _>("next_event_sequence") as u64;
            let result = self
                .commit(&mut tx, submission, prepared, next_sequence)
                .await?;
            tx.commit().await?;
            return Ok(result);
        }
        Err(TransactionServiceError::Busy)
    }

    /// The receipt of a transaction already finished.
    pub async fn replay(
        &self,
        principal: &PrincipalContext,
        transaction: &TransactionReference,
    ) -> Result<Option<PersistedReceipt>, TransactionServiceError> {
        let mut tx = self.repository.pool().begin().await?;
        lock_identity(&mut tx, principal, &transaction.space_id).await?;
        let result = replay_in(&mut tx, principal, transaction).await?;
        tx.commit().await?;
        Ok(result)
    }
}

/// Whether the locked Space is still under the authority that was read before.
fn is_under(space: &PgRow, authority: &SpaceAuthority) -> V3StoreResult<bool> {
    Ok(space.get::<String, _>("current_repository_view_id")
        == authority.repository_view_id.as_str()
        && space.get::<i64, _>("current_repository_view_generation")
            == i64_from_u64(authority.repository_view_generation)?
        && space.get::<String, _>("current_policy_set_id") == authority.policy_set_id.as_str()
        && space.get::<i64, _>("authorization_epoch")
            == i64_from_u64(authority.authorization_epoch)?)
}

pub(crate) async fn lock_identity(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    space: &SpaceId,
) -> V3StoreResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,18))")
        .bind(&principal.deployment_id)
        .execute(&mut **tx)
        .await?;
    let active:Option<String>=sqlx::query_scalar("SELECT p.principal_id FROM principals p JOIN deployments d ON d.deployment_id=p.deployment_id WHERE p.principal_id=$1 AND p.actor_id=$2 AND p.deployment_id=$3 AND p.subject_digest=$4 AND p.status='active' AND d.status='ready' FOR SHARE OF p,d")
        .bind(principal.principal_id.as_str()).bind(principal.actor_id.as_str()).bind(&principal.deployment_id).bind(&principal.subject_digest).fetch_optional(&mut **tx).await?;
    if active.is_none() {
        return Err(V3StoreError::InvalidCapability);
    }
    let member:Option<String>=sqlx::query_scalar("SELECT wm.principal_id FROM workspace_memberships wm JOIN spaces s ON s.workspace_id=wm.workspace_id JOIN workspaces w ON w.workspace_id=s.workspace_id LEFT JOIN layrs_collaboration.workspace_contexts c ON c.workspace_id=w.workspace_id JOIN layrs_collaboration.deployment_project_contexts dc ON dc.deployment_id=w.deployment_id JOIN principals p ON p.principal_id=wm.principal_id AND p.deployment_id=w.deployment_id WHERE s.space_id=$1 AND wm.principal_id=$2 AND wm.state='active' AND s.lifecycle_state='ready' AND ((c.kind='personal' AND dc.personal_projects_enabled AND c.owner_principal_id=$2) OR (COALESCE(c.kind,'organisation')<>'personal' AND (dc.multi_organisation_enabled OR dc.primary_workspace_id=w.workspace_id))) FOR SHARE OF wm")
        .bind(space.as_str()).bind(principal.principal_id.as_str()).fetch_optional(&mut **tx).await?;
    if member.is_none() {
        return Err(V3StoreError::InvalidCapability);
    }
    Ok(())
}

async fn replay_in(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    transaction: &TransactionReference,
) -> Result<Option<PersistedReceipt>, TransactionServiceError> {
    let row=sqlx::query("SELECT request_digest,principal_id,receipt_canonical_jcs,receipt_digest FROM sync_transactions WHERE space_id=$1 AND client_id=$2 AND idempotency_key=$3")
        .bind(transaction.space_id.as_str()).bind(transaction.client_id.as_str()).bind(transaction.idempotency_key.as_str()).fetch_optional(&mut **tx).await?;
    let Some(row) = row else { return Ok(None) };
    if row.get::<String, _>("principal_id") != principal.principal_id.as_str() {
        return Err(V3StoreError::InvalidCapability.into());
    }
    if row.get::<String, _>("request_digest") != transaction.request_digest.as_str() {
        return Err(TransactionServiceError::IdempotencyDigestMismatch);
    }
    let canonical_jcs = row.get::<String, _>("receipt_canonical_jcs").into_bytes();
    let receipt: SyncTransactionReceipt =
        serde_json::from_slice(&canonical_jcs).map_err(json_error)?;
    if receipt
        .computed_storage_digest()
        .map_err(json_error)?
        .as_str()
        != row.get::<String, _>("receipt_digest")
        || receipt.canonical_storage_bytes().map_err(json_error)? != canonical_jcs
    {
        return Err(V3StoreError::CorruptObject("stored receipt digest mismatch".into()).into());
    }
    receipt
        .authorize_replay(
            Some(&principal.principal_id),
            &transaction.client_id,
            &transaction.space_id,
            false,
        )
        .map_err(|_| V3StoreError::InvalidCapability)?;
    Ok(Some(PersistedReceipt {
        receipt,
        canonical_jcs,
    }))
}

fn json_error(error: serde_json::Error) -> V3StoreError {
    V3StoreError::CorruptObject(error.to_string())
}
fn jcs(value: &impl serde::Serialize) -> V3StoreResult<String> {
    serde_jcs::to_string(value).map_err(json_error)
}
async fn read_json<T: serde::de::DeserializeOwned>(
    pool: &sqlx::PgPool,
    query: &str,
    space: &SpaceId,
    id: &str,
) -> V3StoreResult<T> {
    let value: Option<String> = sqlx::query_scalar(query)
        .bind(space.as_str())
        .bind(id)
        .fetch_optional(pool)
        .await?;
    serde_json::from_str(&value.ok_or(V3StoreError::NotFound)?).map_err(json_error)
}
