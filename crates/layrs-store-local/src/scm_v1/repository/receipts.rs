//! Replay receipts: a batch applied twice answers as it did the first time.
use super::*;
use rusqlite::OptionalExtension;

/// The outcome of a batch applied before, if this one was.
pub(super) fn replay(
    connection: &Mutex<Connection>,
    batch: &WriteBatch,
) -> Result<Option<ApplyBatchOutcome>> {
    let guard = connection.lock().map_err(|_| poisoned())?;
    let Some((digest, receipt)) =
        read_receipt(&guard, batch.transaction_id().as_str()).map_err(sql_backend)?
    else {
        return Ok(None);
    };
    // The digest is compared before a decoding failure is reported.
    if digest != batch.request_digest().to_string() {
        return Err(StoreError::TransactionReplayMismatch {
            transaction_id: batch.transaction_id().clone(),
        });
    }
    let receipt = receipt.map_err(|message| StoreError::Corruption { message })?;
    if receipt != ApplyBatchReceipt::new(batch) {
        return Err(StoreError::Corruption {
            message: format!(
                "applied transaction receipt for {} is inconsistent",
                batch.transaction_id()
            ),
        });
    }
    Ok(Some(ApplyBatchOutcome::AlreadyApplied {
        request_digest: batch.request_digest(),
    }))
}

/// A stored receipt: its request digest (`blake3:` hex) and the decoded
/// receipt, or why it does not decode.
pub(crate) type StoredReceipt = (String, std::result::Result<ApplyBatchReceipt, String>);

/// The receipt of `transaction_id`, kept under its key.
pub(crate) fn read_receipt(
    connection: &Connection,
    transaction_id: &str,
) -> rusqlite::Result<Option<StoredReceipt>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = connection
        .query_row(
            "SELECT request_digest,receipt FROM applied_transactions WHERE transaction_key=?1",
            [write_batch::receipt_key(transaction_id)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((digest, bytes)) = row else {
        return Ok(None);
    };
    let digest = write_batch::request_digest_text(&digest);
    let receipt = ApplyBatchReceipt::from_bytes(transaction_id, &digest, &bytes);
    Ok(Some((digest, receipt)))
}

pub(super) fn exists(connection: &Mutex<Connection>, batch: &WriteBatch) -> Result<bool> {
    let key = write_batch::receipt_key(batch.transaction_id().as_str());
    connection
        .lock()
        .map_err(|_| poisoned())?
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM applied_transactions WHERE transaction_key=?1)",
            [key],
            |row| row.get(0),
        )
        .map_err(sql_backend)
}

pub(super) fn insert(connection: &Connection, batch: &WriteBatch) -> Result<()> {
    run(
        connection,
        "INSERT INTO applied_transactions(transaction_key,request_digest,receipt) VALUES(?1,?2,?3)",
        params![
            write_batch::receipt_key(batch.transaction_id().as_str()),
            &batch.request_digest().as_bytes()[..],
            ApplyBatchReceipt::new(batch).to_bytes()
        ],
    )
    .map(drop)
}
