//! A retained parent is usable only through a durable Worktree binding.
use super::*;
use layrs_core::scm::{Worktree, WorktreeStatus};
use layrs_store::scm::{OperationHeadsCas, WorktreeActiveOperationCas};

/// Whether `view` shows the Worktree `id`.
fn shows(view: &RepositoryView, id: &WorktreeId) -> bool {
    view.worktrees()
        .iter()
        .any(|state| state.worktree_id() == id)
}

impl CompositeAdmissionResolver<'_> {
    /// Whether the published `operation` may have the parents it has. One that
    /// is no current head of the Space is a Worktree's: the publication either
    /// advances that Worktree or registers a new one beside it.
    pub(super) fn validate_worktree_parent(
        &self,
        operation: &Operation,
        cas: &OperationHeadsCas,
    ) -> Result<()> {
        let refused = |reason: &str| Err(invalid_operation_frontier(operation, reason));
        let advanced = self.advanced_worktrees(operation);
        for change in &advanced {
            if !operation
                .parent_operation_ids()
                .contains(change.expected_operation_id())
            {
                return refused("Worktree active CAS is not a parent of its published Operation");
            }
            self.validate_durable_worktree_binding(operation, change)?;
        }
        // Integration alone may advance multiple Worktrees. Its complete-head
        // parent set is checked by both the batch contract and frontier DAG.
        if operation.kind() == OperationKind::IntegrateOperations {
            return Ok(());
        }
        let parents = operation.parent_operation_ids();
        if !advanced.is_empty() && (advanced.len() != 1 || parents.len() != 1) {
            return refused("normal publication must advance exactly one own Worktree");
        }
        let source = cas.worktree_registration_source();
        let over_heads = parents
            .iter()
            .all(|parent| cas.expected_head_ids().contains(parent));
        if over_heads && advanced.is_empty() && source.is_none() {
            return Ok(());
        }
        let [parent] = parents else {
            return refused("retained Worktree publication requires exactly one parent");
        };
        let parent_view = self.retained_parent_view(operation, parent)?;
        if let Some(source) = source {
            return self.validate_registration(operation, parent, &parent_view, source);
        }
        // `validate_durable_worktree_binding` proved this one bound to the
        // Operation it expects.
        match advanced.as_slice() {
            [change] if change.expected_operation_id() == parent => Ok(()),
            _ => refused("retained-parent publication must advance exactly its one bound Worktree"),
        }
    }

    /// The Worktrees whose active Operation becomes `operation`.
    fn advanced_worktrees(&self, operation: &Operation) -> Vec<&WorktreeActiveOperationCas> {
        self.batch
            .mutations()
            .iter()
            .filter_map(|mutation| match mutation {
                StoreMutation::WorktreeActiveOperation(change)
                    if change.new_operation_id() == operation.id() =>
                {
                    Some(change)
                }
                _ => None,
            })
            .collect()
    }

    /// The View of the parent, never authorized through the batch, passive
    /// imports or a Worktree the batch brings: the parent must already be
    /// durable and below the current heads of the Space.
    fn retained_parent_view(
        &self,
        operation: &Operation,
        parent: &OperationId,
    ) -> Result<RepositoryView> {
        let refusal = |reason: &str| invalid_operation_frontier(operation, reason);
        if !self.frontier_retains(parent)? {
            return Err(refusal(
                "Worktree parent is not retained by the durable frontier",
            ));
        }
        let parent = self
            .reader
            .get_operation(parent)?
            .ok_or_else(|| refusal("missing durable Worktree parent"))?;
        if parent.space_id() != operation.space_id() {
            return Err(refusal("cross-Space Worktree parent"));
        }
        self.reader
            .get_repository_view(parent.resulting_view_id())?
            .ok_or_else(|| refusal("missing durable parent View"))
    }

    /// `operation` registers one new Worktree, Stale, from the retained history
    /// of the durable Worktree `source`.
    fn validate_registration(
        &self,
        operation: &Operation,
        parent: &OperationId,
        parent_view: &RepositoryView,
        source: &WorktreeId,
    ) -> Result<()> {
        let refused = |reason: &str| Err(invalid_operation_frontier(operation, reason));
        let Some(source) = self.reader.get_worktree(source)? else {
            return refused("missing durable registration source Worktree");
        };
        if source.space_id() != operation.space_id()
            || !shows(parent_view, source.id())
            || !self
                .frontier_is_ancestor_or_equal(parent, source.active_operation_id())?
                .map_err(|error| invalid_operation_frontier(operation, error))?
        {
            return refused("registration parent is not in the source Worktree's retained history");
        }
        let [created] = self.created_worktrees(operation)[..] else {
            return refused("registration must bind exactly one new Worktree");
        };
        let result = self.resulting_view(operation)?;
        let stale = result.worktrees().iter().any(|state| {
            state.worktree_id() == created.id() && state.status() == WorktreeStatus::Stale
        });
        let moves_another = self
            .batch
            .mutations()
            .iter()
            .any(|mutation| matches!(mutation, StoreMutation::WorktreeActiveOperation(_)));
        if operation.kind() != OperationKind::Restore
            || created.space_id() != operation.space_id()
            || self.reader.get_worktree(created.id())?.is_some()
            || !stale
            || moves_another
        {
            return refused(
                "registration must create a Stale Worktree without moving existing Worktrees",
            );
        }
        Ok(())
    }

    /// The Worktrees the batch brings bound to `operation`.
    fn created_worktrees(&self, operation: &Operation) -> Vec<&Worktree> {
        self.batch
            .entity_records()
            .iter()
            .filter_map(|record| match record {
                EntityRecord::Worktree(worktree)
                    if worktree.active_operation_id() == operation.id() =>
                {
                    Some(worktree)
                }
                _ => None,
            })
            .collect()
    }

    fn resulting_view(&self, operation: &Operation) -> Result<RepositoryView> {
        self.view(operation.resulting_view_id())?
            .ok_or_else(|| invalid_operation_frontier(operation, "missing resulting Worktree View"))
    }

    fn validate_durable_worktree_binding(
        &self,
        operation: &Operation,
        change: &WorktreeActiveOperationCas,
    ) -> Result<()> {
        let refusal = |reason: &str| invalid_operation_frontier(operation, reason);
        let worktree = self
            .reader
            .get_worktree(change.worktree_id())?
            .ok_or_else(|| refusal("missing durable Worktree CAS target"))?;
        let parent = self
            .reader
            .get_operation(change.expected_operation_id())?
            .ok_or_else(|| refusal("missing durable Worktree CAS parent"))?;
        let parent_view = self
            .reader
            .get_repository_view(parent.resulting_view_id())?
            .ok_or_else(|| refusal("missing durable Worktree parent View"))?;
        if worktree.space_id() != operation.space_id()
            || parent.space_id() != operation.space_id()
            || worktree.active_operation_id() != change.expected_operation_id()
            || !self.frontier_retains(parent.id())?
            || !shows(&parent_view, worktree.id())
            || !shows(&self.resulting_view(operation)?, worktree.id())
        {
            return Err(refusal(
                "publication does not preserve its durable own-active Worktree binding",
            ));
        }
        Ok(())
    }
}
