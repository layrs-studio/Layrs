//! The recovery journal of checkout writes. Before a write touches a folder it
//! commits here what recovery needs to keep the new content or put the old one
//! back; the transaction of the new metadata completes it. A journal is no part
//! of the project's history: it is not an Operation.
//!
//! A Worktree has at most one unfinished journal. Whoever acts on it holds its
//! lease: a claim gives the lease a new generation, and every later write to the
//! journal names it, so an owner whose lease expired or was taken over changes
//! nothing more.
use super::NativeStoreExclusive;
use super::checkout::CheckoutProjectionContent;
use layrs_core::scm::{OperationId, WorktreeId};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::fmt;

/// How long a lease lasts after its claim or its last renewal.
pub(crate) const LEASE_MS: i64 = 300_000;

pub type RecoveryResult<T> = std::result::Result<T, RecoveryError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryId(String);

impl RecoveryId {
    pub fn parse(value: impl Into<String>) -> RecoveryResult<Self> {
        let value = value.into();
        let token = |byte: u8| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte);
        if !value.starts_with("recovery:") || value.len() > 255 || !value.bytes().all(token) {
            return Err(RecoveryError::InvalidId(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RecoveryId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// What a checkout write is about to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPlan {
    pub id: RecoveryId,
    pub worktree_id: WorktreeId,
    /// The request digest of the batch that commits the new metadata.
    pub batch_digest: String,
    /// The Worktree's active Operation without that batch, and with it.
    pub old_operation: OperationId,
    pub new_operation: OperationId,
    pub checkout_root: String,
    pub filesystem_identity: String,
    /// The folder of `repair-backups` that receives the originals. None for a
    /// first checkout: it replaces nothing and is written in place.
    pub attempt_folder: Option<String>,
    /// Every path the write changes, in order; none for a first checkout.
    pub paths: Vec<RecoveryPath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryPath {
    pub path: String,
    pub evidence: PathEvidence,
}

/// What recovery recognises at a path: its content before the write and after
/// it, and the very file staged for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PathEvidence {
    pub before: Option<CheckoutProjectionContent>,
    pub after: Option<CheckoutProjectionContent>,
    pub staged: Option<StagedFile>,
}

/// A staged file right after its bytes were written.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StagedFile {
    pub identity: String,
    pub length: u64,
    /// Nanoseconds since the Unix epoch, when the volume gives them.
    pub modified: Option<u64>,
}

/// An unfinished journal as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryRecord {
    pub plan: RecoveryPlan,
    /// Who claimed it last, if anybody did.
    pub owner: Option<String>,
}

/// The right to act on a journal, until it expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryLease {
    pub recovery_id: RecoveryId,
    pub owner: String,
    pub generation: u64,
    pub expires_at_ms: i64,
}

#[derive(Debug)]
pub enum RecoveryError {
    Sqlite(rusqlite::Error),
    Schema(super::ScmSchemaError),
    InvalidId(String),
    /// The journal is completed, or its lease expired or is another owner's.
    Fenced(RecoveryId),
    Corruption(String),
}

impl fmt::Display for RecoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(formatter, "recovery journal: {error}"),
            Self::Schema(error) => write!(formatter, "recovery journal: {error}"),
            Self::InvalidId(id) => write!(
                formatter,
                "{id:?} is not a recovery id: recovery:<ASCII token>, at most 255 bytes"
            ),
            Self::Fenced(id) => write!(
                formatter,
                "{id} is completed, or its lease expired or is another owner's"
            ),
            Self::Corruption(message) => {
                write!(formatter, "recovery journal corruption: {message}")
            }
        }
    }
}

impl Error for RecoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::Schema(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for RecoveryError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<super::ScmSchemaError> for RecoveryError {
    fn from(error: super::ScmSchemaError) -> Self {
        Self::Schema(error)
    }
}

/// The journal within one exclusive Store session.
pub struct NativeRecovery<'store> {
    connection: Connection,
    store: &'store NativeStoreExclusive,
}

impl<'store> NativeRecovery<'store> {
    pub fn new(store: &'store mut NativeStoreExclusive) -> RecoveryResult<Self> {
        let connection = store.begin_write_connection()?;
        Ok(Self { connection, store })
    }

    /// The journal on a writer the caller already opened on `store`, outside
    /// any transaction: one connection per session.
    pub(crate) fn with_writer(store: &'store NativeStoreExclusive, connection: Connection) -> Self {
        Self { connection, store }
    }

    /// The writer back, for a session that goes on after its journal committed:
    /// the caller ends it with `sqlite::finish_writer`.
    pub(crate) fn into_writer(self) -> Connection {
        self.connection
    }

    /// Ends the session: whatever it committed is durable when this returns.
    pub(crate) fn finish(self) -> RecoveryResult<()> {
        super::sqlite::finish_writer(self.connection, self.store.layout().sqlite_path())?;
        Ok(())
    }

    /// Writes a journal nobody holds yet.
    pub fn create(&mut self, plan: &RecoveryPlan, now_ms: i64) -> RecoveryResult<()> {
        let _span = crate::perf::span("journal.create");
        self.transact(|connection| insert(connection, plan, now_ms))
    }

    /// `create` and `claim` in one transaction.
    pub fn create_and_claim(
        &mut self,
        plan: &RecoveryPlan,
        owner: &str,
        now_ms: i64,
    ) -> RecoveryResult<RecoveryLease> {
        let _span = crate::perf::span("journal.create_and_claim");
        self.transact(|connection| {
            insert(connection, plan, now_ms)?;
            claim(connection, &plan.id, owner, now_ms)
        })
    }

    /// Takes the lease of an unfinished journal: one nobody holds, one that
    /// expired, or `owner`'s own (whose earlier lease ends here).
    pub fn claim(
        &mut self,
        id: &RecoveryId,
        owner: &str,
        now_ms: i64,
    ) -> RecoveryResult<RecoveryLease> {
        let _span = crate::perf::span("journal.claim");
        self.transact(|connection| claim(connection, id, owner, now_ms))
    }

    /// Makes a live lease last `LEASE_MS` from now.
    pub fn renew(&mut self, lease: &RecoveryLease, now_ms: i64) -> RecoveryResult<RecoveryLease> {
        let _span = crate::perf::span("journal.renew");
        self.transact(|connection| renew(connection, lease, now_ms))
    }

    pub fn complete(&mut self, lease: &RecoveryLease, now_ms: i64) -> RecoveryResult<()> {
        self.transact(|connection| complete(connection, lease, now_ms))
    }

    fn transact<T>(
        &mut self,
        write: impl FnOnce(&Connection) -> RecoveryResult<T>,
    ) -> RecoveryResult<T> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let written = write(&transaction)?;
        transaction.commit()?;
        Ok(written)
    }

    pub fn unfinished(&self, worktree: &WorktreeId) -> RecoveryResult<Option<RecoveryRecord>> {
        let _span = crate::perf::span("journal.unfinished");
        let row = self
            .connection
            .query_row(
                "SELECT recovery_id, batch_digest, old_operation_id, new_operation_id,
                        checkout_root, filesystem_identity, attempt_folder, owner_token
                 FROM recovery_journals WHERE worktree_id=?1 AND state<>'completed'",
                [worktree.as_str()],
                |row| Ok(record(row, worktree)),
            )
            .optional()?;
        let Some(record) = row else {
            return Ok(None);
        };
        let mut record = record?;
        record.plan.paths = paths(&self.connection, &record.plan.id)?;
        Ok(Some(record))
    }
}

/// The journal's time: a wall clock set back never moves it back, so a lease
/// ends by its owner's clock or a later one.
const NOW: &str = "MAX(updated_at_ms, ?3)";

/// The journal `?1` whose live lease is owner `?2`'s, of generation `?4`.
const HELD: &str = "recovery_id=?1 AND owner_token=?2 AND lease_generation=?4
                    AND lease_expires_at_ms>MAX(updated_at_ms, ?3)";

pub(crate) fn is_unfinished(
    connection: &Connection,
    worktree: &WorktreeId,
) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM recovery_journals WHERE worktree_id=?1 AND state<>'completed')",
        [worktree.as_str()],
        |row| row.get(0),
    )
}

/// Extends `lease` for the batch its journal of `worktree` was written for, when
/// it was live at `locked_at_ms`; false when it is not that lease.
pub(crate) fn extend_for_batch(
    connection: &Connection,
    lease: &RecoveryLease,
    worktree: &WorktreeId,
    batch_digest: &str,
    locked_at_ms: i64,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let extended = connection.execute(
        "UPDATE recovery_journals SET lease_expires_at_ms=MAX(lease_expires_at_ms, ?7)
         WHERE recovery_id=?1 AND owner_token=?2 AND lease_generation=?3
           AND worktree_id=?4 AND batch_digest=?5 AND lease_expires_at_ms>?6",
        params![
            lease.recovery_id.as_str(),
            lease.owner,
            lease.generation,
            worktree.as_str(),
            batch_digest,
            locked_at_ms,
            now_ms.saturating_add(LEASE_MS),
        ],
    )?;
    Ok(extended == 1)
}

fn insert(connection: &Connection, plan: &RecoveryPlan, now_ms: i64) -> RecoveryResult<()> {
    connection.execute(
        "INSERT INTO recovery_journals(recovery_id, worktree_id, batch_digest, old_operation_id,
                new_operation_id, checkout_root, filesystem_identity, attempt_folder,
                state, owner_token, lease_generation, lease_expires_at_ms, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', NULL, 0, NULL, ?9)",
        params![
            plan.id.as_str(),
            plan.worktree_id.as_str(),
            plan.batch_digest,
            plan.old_operation.as_str(),
            plan.new_operation.as_str(),
            plan.checkout_root,
            plan.filesystem_identity,
            plan.attempt_folder,
            now_ms,
        ],
    )?;
    let mut statement = connection.prepare(
        "INSERT INTO recovery_paths(recovery_id, path, evidence_json) VALUES (?1, ?2, ?3)",
    )?;
    for path in &plan.paths {
        let evidence = serde_json::to_string(&path.evidence).map_err(corruption)?;
        statement.execute([plan.id.as_str(), &path.path, &evidence])?;
    }
    Ok(())
}

fn claim(
    connection: &Connection,
    id: &RecoveryId,
    owner: &str,
    now_ms: i64,
) -> RecoveryResult<RecoveryLease> {
    connection
        .query_row(
            &format!(
                "UPDATE recovery_journals
                 SET state='applying', owner_token=?2, lease_generation=lease_generation+1,
                     updated_at_ms={NOW}, lease_expires_at_ms={NOW}+?4
                 WHERE recovery_id=?1 AND state<>'completed'
                   AND (owner_token IS NULL OR owner_token=?2 OR lease_expires_at_ms<={NOW})
                 RETURNING lease_generation, lease_expires_at_ms"
            ),
            params![id.as_str(), owner, now_ms, LEASE_MS],
            |row| {
                Ok(RecoveryLease {
                    recovery_id: id.clone(),
                    owner: owner.to_owned(),
                    generation: row.get(0)?,
                    expires_at_ms: row.get(1)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| RecoveryError::Fenced(id.clone()))
}

fn renew(
    connection: &Connection,
    lease: &RecoveryLease,
    now_ms: i64,
) -> RecoveryResult<RecoveryLease> {
    let expires_at_ms = connection
        .query_row(
            &format!(
                "UPDATE recovery_journals SET updated_at_ms={NOW}, lease_expires_at_ms={NOW}+?5
                 WHERE {HELD} RETURNING lease_expires_at_ms"
            ),
            params![
                lease.recovery_id.as_str(),
                lease.owner,
                now_ms,
                lease.generation,
                LEASE_MS
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| RecoveryError::Fenced(lease.recovery_id.clone()))?;
    Ok(RecoveryLease {
        expires_at_ms,
        ..lease.clone()
    })
}

/// Completes the journal `lease` holds inside the caller's transaction (the
/// batch of a checkout write): both commit, or neither. Nothing reads its paths
/// any more; the journal itself stays, to number the attempts of its batch and
/// name their folders.
pub(crate) fn complete(
    connection: &Connection,
    lease: &RecoveryLease,
    now_ms: i64,
) -> RecoveryResult<()> {
    let _span = crate::perf::span("journal.complete");
    let completed = connection.execute(
        &format!(
            "UPDATE recovery_journals
             SET state='completed', owner_token=NULL, lease_expires_at_ms=NULL, updated_at_ms={NOW}
             WHERE {HELD}"
        ),
        params![
            lease.recovery_id.as_str(),
            lease.owner,
            now_ms,
            lease.generation
        ],
    )?;
    if completed != 1 {
        return Err(RecoveryError::Fenced(lease.recovery_id.clone()));
    }
    connection.execute(
        "DELETE FROM recovery_paths WHERE recovery_id=?1",
        [lease.recovery_id.as_str()],
    )?;
    Ok(())
}

/// A row of `unfinished`, its paths still to be read.
fn record(row: &Row<'_>, worktree: &WorktreeId) -> RecoveryResult<RecoveryRecord> {
    let operation = |column| OperationId::parse(row.get::<_, String>(column)?).map_err(corruption);
    Ok(RecoveryRecord {
        plan: RecoveryPlan {
            id: RecoveryId::parse(row.get::<_, String>(0)?)?,
            worktree_id: worktree.clone(),
            batch_digest: row.get(1)?,
            old_operation: operation(2)?,
            new_operation: operation(3)?,
            checkout_root: row.get(4)?,
            filesystem_identity: row.get(5)?,
            attempt_folder: row.get(6)?,
            paths: Vec::new(),
        },
        owner: row.get(7)?,
    })
}

fn paths(connection: &Connection, id: &RecoveryId) -> RecoveryResult<Vec<RecoveryPath>> {
    connection
        .prepare(
            "SELECT path, evidence_json FROM recovery_paths WHERE recovery_id=?1 ORDER BY path",
        )?
        .query_and_then([id.as_str()], |row| {
            let evidence: String = row.get(1)?;
            Ok(RecoveryPath {
                path: row.get(0)?,
                evidence: serde_json::from_str(&evidence).map_err(corruption)?,
            })
        })?
        .collect()
}

fn corruption(error: impl fmt::Display) -> RecoveryError {
    RecoveryError::Corruption(error.to_string())
}

#[cfg(test)]
mod tests;
