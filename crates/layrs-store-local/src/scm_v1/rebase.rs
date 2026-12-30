//! Other Worktrees go on while a batch is prepared or its files are written,
//! and move the references that it expects. What it records comes from the
//! state of its own Worktree, and from the others as it read them: unless its own
//! has moved too, the batch is prepared again on the references as they are now.
use super::{NativeCasWriter, NativeTransactionalScmReader, repository::precheck_mutations};
use layrs_core::scm::OperationId;
use layrs_store::scm::*;
use rusqlite::Connection;
use std::{borrow::Cow, collections::BTreeSet, sync::Mutex};

fn stale(target: &str) -> StoreError {
    let target = target.into();
    StoreError::CasMismatch { target }
}

/// The Operation from which `batch` moves its Worktree. Refuses once that one is
/// elsewhere.
pub(super) fn left_operation<'b>(
    batch: &'b WriteBatch,
    reader: &impl ScmReader,
) -> Result<&'b OperationId> {
    let own = batch
        .mutations()
        .iter()
        .find_map(|mutation| match mutation {
            StoreMutation::WorktreeActiveOperation(own) => Some(own),
            _ => None,
        });
    let own = own.ok_or_else(|| stale("a batch of no Worktree"))?;
    let left = own.expected_operation_id();
    if reader
        .worktree_active_operation(own.worktree_id())?
        .as_ref()
        != Some(left)
    {
        return Err(stale(own.worktree_id().as_str()));
    }
    Ok(left)
}

/// `batch` on the references that `reader` sees. Refuses as `left_operation` does.
fn on_current_references(batch: &WriteBatch, reader: &impl ScmReader) -> Result<WriteBatch> {
    let left = left_operation(batch, reader)?;
    let again = |mutation: &StoreMutation| {
        Ok(match mutation {
            StoreMutation::RepositoryView(change) => {
                let space = change.space_id();
                let current = reader.current_repository_view(space)?;
                let current = current.ok_or_else(|| stale("no current View"))?;
                StoreMutation::RepositoryView(RepositoryViewCas::new(
                    space.clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    change.new_view_id().clone(),
                )?)
            }
            StoreMutation::OperationHeads(change) => {
                let (space, next) = (change.space_id(), change.new_operation_id());
                let heads = reader.operation_heads(space)?;
                let others = heads.iter().filter(|head| *head != left);
                let new: BTreeSet<_> = others.chain([next]).cloned().collect();
                StoreMutation::OperationHeads(OperationHeadsCas::new(
                    space.clone(),
                    heads.clone(),
                    next.clone(),
                    new.into_iter().collect(),
                )?)
            }
            StoreMutation::WorktreeActiveOperation(_) => mutation.clone(),
        })
    };
    let mutations = batch.mutations().iter().map(again);
    WriteBatch::new(
        batch.transaction_id().clone(),
        batch.canonical_objects().to_vec(),
        batch.entity_records().to_vec(),
        batch.admissions().to_vec(),
        mutations.collect::<Result<_>>()?,
    )
}

/// `batch`, on the references as the others left them if they overtook it. Nobody
/// moves them until the exclusive Store of `cas` is released. `writer` is in a
/// write transaction.
pub(super) fn after_others<'b>(
    batch: &'b WriteBatch,
    cas: &NativeCasWriter<'_>,
    writer: &Mutex<Connection>,
) -> Result<Cow<'b, WriteBatch>> {
    match precheck_mutations(writer, batch) {
        Err(StoreError::CasMismatch { .. }) => {
            let reader = NativeTransactionalScmReader::new(writer, cas)?;
            on_current_references(batch, &reader).map(Cow::Owned)
        }
        checked => checked.map(|()| Cow::Borrowed(batch)),
    }
}
