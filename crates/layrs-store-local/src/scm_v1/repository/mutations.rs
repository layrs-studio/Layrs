//! The compare-and-swap targets of a batch: the current view and heads of its
//! Spaces, and the active Operation of its Worktrees.
use super::*;

/// Whether the Store is where `batch` was prepared: nothing is installed or
/// written for a batch that is stale already.
pub(crate) fn precheck(connection: &Mutex<Connection>, batch: &WriteBatch) -> Result<()> {
    let connection = connection.lock().map_err(|_| poisoned())?;
    batch
        .mutations()
        .iter()
        .try_for_each(|mutation| check(&connection, mutation))
}

/// `precheck`, then the new values, in one transaction.
pub(super) fn apply(
    connection: &Connection,
    batch: &WriteBatch,
    repository: &NativeScmRepository,
) -> Result<()> {
    let transaction = batch.transaction_id().as_str();
    for mutation in batch.mutations() {
        check(connection, mutation)?;
        match mutation {
            StoreMutation::RepositoryView(change) => {
                run(
                    connection,
                    "INSERT INTO current_repository_views(space_id,generation,repository_view_id,updated_by_transaction_id) VALUES(?1,?2,?3,?4) ON CONFLICT(space_id) DO UPDATE SET generation=excluded.generation,repository_view_id=excluded.repository_view_id,updated_by_transaction_id=excluded.updated_by_transaction_id",
                    params![
                        change.space_id().as_str(),
                        change.new_generation(),
                        change.new_view_id().as_str(),
                        transaction
                    ],
                )?;
                repository.hit(RepositoryFaultPoint::AfterRepositoryViewCas)?;
            }
            StoreMutation::OperationHeads(change) => {
                let space = change.space_id().as_str();
                run(
                    connection,
                    "DELETE FROM operation_heads WHERE space_id=?1",
                    [space],
                )?;
                for (ordinal, head) in change.new_head_ids().iter().enumerate() {
                    run(
                        connection,
                        "INSERT INTO operation_heads(space_id,operation_id,ordinal,updated_by_transaction_id) VALUES(?1,?2,?3,?4)",
                        params![space, head.as_str(), ordinal, transaction],
                    )?;
                }
                repository.hit(RepositoryFaultPoint::AfterOperationHeadsCas)?;
            }
            StoreMutation::WorktreeActiveOperation(change) => {
                move_worktree(connection, change.worktree_id(), change.new_operation_id())?;
                repository.hit(RepositoryFaultPoint::AfterWorktreeCas)?;
            }
        }
    }
    Ok(())
}

fn check(connection: &Connection, mutation: &StoreMutation) -> Result<()> {
    let (expected, target) = match mutation {
        StoreMutation::RepositoryView(change) => {
            let current: Option<(u64, String)> = connection
                .query_row(
                    "SELECT generation,repository_view_id FROM current_repository_views WHERE space_id=?1",
                    [change.space_id().as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sql_backend)?;
            let (generation, view) = current.unzip();
            (
                generation.unwrap_or(0) == change.expected_generation()
                    && view.as_deref() == change.expected_view_id().map(|id| id.as_str()),
                format!("repository_view:{}", change.space_id()),
            )
        }
        StoreMutation::OperationHeads(change) => {
            let heads: Vec<String> = connection
                .prepare_cached(
                    "SELECT operation_id FROM operation_heads WHERE space_id=?1 ORDER BY ordinal",
                )
                .and_then(|mut statement| {
                    statement
                        .query_map([change.space_id().as_str()], |row| row.get(0))?
                        .collect()
                })
                .map_err(sql_backend)?;
            let expected = change.expected_head_ids().iter().map(|id| id.as_str());
            (
                expected.eq(heads.iter().map(String::as_str)),
                format!("operation_heads:{}", change.space_id()),
            )
        }
        StoreMutation::WorktreeActiveOperation(change) => {
            let active: Option<String> = connection
                .query_row(
                    "SELECT active_operation_id FROM worktrees WHERE worktree_id=?1",
                    [change.worktree_id().as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_backend)?;
            (
                active.as_deref() == Some(change.expected_operation_id().as_str()),
                format!("worktree_active_operation:{}", change.worktree_id()),
            )
        }
    };
    if expected {
        Ok(())
    } else {
        Err(StoreError::CasMismatch { target })
    }
}

fn move_worktree(
    connection: &Connection,
    worktree: &WorktreeId,
    operation: &OperationId,
) -> Result<()> {
    let payload: String = connection
        .query_row(
            "SELECT payload_json FROM worktrees WHERE worktree_id=?1",
            [worktree.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    let mut payload: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&payload).map_err(corruption)?;
    payload.insert("activeOperationId".into(), operation.as_str().into());
    run(
        connection,
        "UPDATE worktrees SET active_operation_id=?1,payload_json=?2 WHERE worktree_id=?3",
        params![operation.as_str(), json(&payload)?, worktree.as_str()],
    )
    .map(drop)
}
