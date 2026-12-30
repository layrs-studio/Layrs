//! The metadata rows by themselves: the entities against their payloads, the
//! replay receipts, and what rows say of each other. What they say of records
//! is judged with the records (`references.rs`).
use super::*;
use crate::scm_v1::entity_tables::{
    EntityTable, LAYERS, MARKERS, RELEASE_PUBLICATIONS, RELEASES, SPACES, WORKTREES,
};
use crate::scm_v1::write_batch::{self, ApplyBatchReceipt};
use FsckFindingCode::{CrossSpaceReference, CurrentReferenceInvalid, SqliteIntegrityFailure};
use layrs_core::scm::{Layer, Marker, Release, ReleasePublication, Space, Worktree};

/// The largest payload an entity row may have to be read.
const MAX_ENTITY_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

/// The longest receipt key and receipt the schema allows.
const MAX_RECEIPT_KEY_BYTES: u64 = 256;
const MAX_RECEIPT_BYTES: u64 = 50;

type Decode = fn(&str) -> Result<serde_json::Value, serde_json::Error>;

const ENTITIES: &[(EntityTable, Decode)] = &[
    (SPACES, decode::<Space>),
    (LAYERS, decode::<Layer>),
    (WORKTREES, decode::<Worktree>),
    (MARKERS, decode::<Marker>),
    (RELEASES, decode::<Release>),
    (RELEASE_PUBLICATIONS, decode::<ReleasePublication>),
];

/// A payload as Core reads it, all its invariants checked.
fn decode<T>(payload: &str) -> Result<serde_json::Value, serde_json::Error>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    serde_json::to_value(serde_json::from_str::<T>(payload)?)
}

/// Rows that name one of another Space or Store: (each one's id, why).
const FOREIGN_ROWS: &[(&str, &str)] = &[
    (
        "SELECT p.layer_id FROM layer_parents p
           JOIN layers c ON c.layer_id=p.layer_id
           JOIN layers a ON a.layer_id=p.parent_layer_id
         WHERE c.space_id<>a.space_id",
        "Layer parent belongs to another Space",
    ),
    (
        "SELECT worktree_id FROM worktrees
         WHERE json_extract(payload_json,'$.storeId') IS NOT (SELECT store_id FROM meta)",
        "Worktree references another Store identity",
    ),
    (
        "SELECT p.release_publication_id FROM release_publications p
           JOIN releases r ON r.release_id=p.release_id
         WHERE p.space_id<>r.space_id",
        "ReleasePublication references a Release from another Space",
    ),
];

/// Spaces with a current View and no Operation head, or the reverse.
const HALF_CURRENT_SPACES: &str = "
    SELECT space_id FROM current_repository_views
     WHERE space_id NOT IN (SELECT space_id FROM operation_heads)
    UNION
    SELECT space_id FROM operation_heads
     WHERE space_id NOT IN (SELECT space_id FROM current_repository_views)";

impl Context<'_> {
    pub(super) fn check_entities(&mut self) -> Checked {
        let connection = self.connection;
        for (table, decode) in ENTITIES {
            let (name, id_column) = (table.name, table.id_column);
            let mut statement = connection.prepare(&format!(
                "SELECT {id_column}, length(CAST(payload_json AS BLOB)) FROM {name}
                 ORDER BY {id_column}"
            ))?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                let (id, length): (String, u64) = (row.get(0)?, row.get(1)?);
                self.report.checked_rows += 1;
                if length > MAX_ENTITY_PAYLOAD_BYTES {
                    let message = format!("the payload of {name} {id} is too large to be read");
                    return Err(self.stop(message));
                }
                self.check_entity(table, *decode, &id)?;
            }
        }
        Ok(())
    }

    fn check_entity(&mut self, table: &EntityTable, decode: Decode, id: &str) -> Checked {
        let Some(row) = table.read(self.connection, id)? else {
            return Ok(());
        };
        let value = match decode(&row.payload) {
            Ok(value) => value,
            // No rebuild action: the columns can be rebuilt only from a payload
            // that Core accepts.
            Err(error) => {
                let message = format!("{}: payload rejected by Core: {error}", table.name);
                self.finding(
                    FsckFinding::new(FsckFindingCode::ProjectionDivergence, message).entity(id),
                );
                return Ok(());
            }
        };
        let canonical =
            canonical_json(&value).map_err(|error| FsckError::Native(error.to_string()))?;
        if canonical != row.payload.as_bytes() {
            self.projection_divergence(table.name, id, "payload_json is not exact JCS");
        }
        if let Some(divergence) = table.divergence(id, &row, &value) {
            self.projection_divergence(table.name, id, &divergence);
        }
        Ok(())
    }

    /// What `table` repeats of `id` is not what its source says.
    pub(super) fn projection_divergence(&mut self, table: &str, id: &str, reason: &str) {
        self.finding(
            FsckFinding::new(
                FsckFindingCode::ProjectionDivergence,
                format!("{table}: {reason}"),
            )
            .entity(id),
        );
        let actions = &mut self.report.projection_rebuild_plan.actions;
        if actions.len() < self.max_findings {
            actions.push(ProjectionAction {
                table: table.to_owned(),
                entity_id: id.to_owned(),
                reason: reason.to_owned(),
            });
        }
    }

    /// Every replay receipt, decoded as a replay would: its key is one
    /// transaction id's only encoding, and its tag binds it to that id and to
    /// the request digest beside it. A key or a receipt longer than the schema
    /// allows is not loaded.
    pub(super) fn check_receipts(&mut self) -> Checked {
        let connection = self.connection;
        let mut statement = connection.prepare(
            "SELECT length(transaction_key),
                    CASE WHEN length(transaction_key) <= ?1 THEN transaction_key END,
                    request_digest,
                    CASE WHEN length(receipt) <= ?2 THEN receipt END
             FROM applied_transactions",
        )?;
        let mut rows = statement.query([MAX_RECEIPT_KEY_BYTES, MAX_RECEIPT_BYTES])?;
        while let Some(row) = rows.next()? {
            self.report.checked_rows += 1;
            let key: Option<Vec<u8>> = row.get(1)?;
            let transaction = key.as_deref().and_then(write_batch::receipt_transaction);
            let Some(transaction) = transaction else {
                let shown = key.as_deref().map_or_else(
                    || format!("of {} bytes", row.get_unwrap::<_, i64>(0)),
                    crate::scm_v1::cas::hex,
                );
                self.finding(FsckFinding::new(
                    SqliteIntegrityFailure,
                    format!("receipt key {shown} is not a transaction id's one encoding"),
                ));
                continue;
            };
            let digest: Vec<u8> = row.get(2)?;
            let receipt: Option<Vec<u8>> = row.get(3)?;
            let decoded = receipt.ok_or_else(|| "receipt is too long".to_owned());
            let decoded = decoded.and_then(|receipt| {
                let digest = write_batch::request_digest_text(&digest);
                ApplyBatchReceipt::from_bytes(&transaction, &digest, &receipt)
            });
            if let Err(reason) = decoded {
                self.finding(
                    FsckFinding::new(SqliteIntegrityFailure, format!("replay receipt: {reason}"))
                        .entity(transaction),
                );
            }
        }
        Ok(())
    }

    pub(super) fn check_row_links(&mut self) -> Checked {
        let connection = self.connection;
        for (sql, reason) in FOREIGN_ROWS {
            for id in strings(connection, sql)? {
                self.finding(FsckFinding::new(CrossSpaceReference, *reason).entity(id));
            }
        }
        for space in strings(connection, HALF_CURRENT_SPACES)? {
            self.finding(
                FsckFinding::new(
                    CurrentReferenceInvalid,
                    "current View and Operation heads must coexist",
                )
                .entity(space),
            );
        }
        let mut statement = connection.prepare(
            "SELECT space_id, updated_by_transaction_id FROM current_repository_views
             UNION SELECT space_id, updated_by_transaction_id FROM operation_heads",
        )?;
        let mut receipt = connection.prepare(
            "SELECT EXISTS(SELECT 1 FROM applied_transactions WHERE transaction_key=?1)",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let (space, transaction): (String, String) = (row.get(0)?, row.get(1)?);
            let key = write_batch::receipt_key(&transaction);
            if !receipt.query_row([key], |row| row.get::<_, bool>(0))? {
                let message =
                    format!("reference generation cites missing transaction {transaction}");
                self.finding(FsckFinding::new(CurrentReferenceInvalid, message).entity(space));
            }
        }
        Ok(())
    }
}

fn strings(connection: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare(sql)?
        .query_map([], |row| row.get(0))?
        .collect()
}
