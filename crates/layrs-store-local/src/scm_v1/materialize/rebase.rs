//! Other Worktrees go on while a checkout is written, and move the references
//! that its batch expects. What the batch records comes from the state of its
//! own Worktree alone, which nobody else moves: the files written stand, and
//! the batch is prepared again on the references as the others left them.
use super::*;
use layrs_store::scm::{OperationHeadsCas, RepositoryViewCas, Result};

pub(super) fn on_current_references(write: &CheckoutWrite<'_>) -> Result<WriteBatch> {
    let (batch, worktree) = (write.batch, &write.worktree);
    let space = worktree.space_id();
    let backend = |message: String| StoreError::Backend { message };
    let store = write.store.open().map_err(|e| backend(e.to_string()))?;
    let reader = NativeScmReader::new(&store)?;
    let current = reader.current_repository_view(space)?;
    let current = current.ok_or_else(|| backend("missing current View".into()))?;
    let heads = reader.operation_heads(space)?;
    let again = |mutation: &StoreMutation| {
        Ok(match mutation {
            StoreMutation::RepositoryView(change) => {
                StoreMutation::RepositoryView(RepositoryViewCas::new(
                    space.clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    change.new_view_id().clone(),
                )?)
            }
            StoreMutation::OperationHeads(change) => {
                let (left, next) = (worktree.active_operation_id(), change.new_operation_id());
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
