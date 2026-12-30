//! Positive close of an operation's private connection.
use super::*;

/// Roll back an unfinished transaction and observe the native close, so a late
/// failure is reported next to the operation's own error.
pub(super) fn finish<T>(connection: rusqlite::Connection, result: Result<T>) -> Result<T> {
    let result = if connection.is_autocommit() {
        result
    } else {
        let result =
            result.and_then(|_| Err(invalid("operation left an unfinished private transaction")));
        conclude(
            result,
            connection.execute_batch("ROLLBACK").map_err(Into::into),
        )
    };
    let closed = connection
        .close()
        .map_err(|(_, error)| ProjectionStoreError::Database(error));
    conclude(result, closed)
}

fn conclude<T>(result: Result<T>, close: Result<()>) -> Result<T> {
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
        (Err(primary), Err(close)) => Err(invalid(format!(
            "{primary}; private close also failed: {close}"
        ))),
    }
}
