//! What a batch may move: the heads of a Space's Operations, its View and the
//! active Operation of a Worktree.
use super::*;

impl CompositeAdmissionResolver<'_> {
    /// Validates only explicitly published Operations against the complete
    /// durable Space frontier. New Operations without a heads CAS are passive
    /// historical imports: they are in `operation_dag`, but never in this
    /// frontier candidate.
    pub(super) fn validate_operation_frontiers(&self) -> Result<()> {
        for (space_id, operation_id) in &self.published_by_space {
            let cas = self
                .batch
                .mutations()
                .iter()
                .find_map(|mutation| match mutation {
                    StoreMutation::OperationHeads(cas) if cas.space_id() == space_id => Some(cas),
                    _ => None,
                })
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("published Operation index lost heads CAS for {space_id}"),
                })?;
            let operation = self
                .new_operations
                .get(operation_id)
                .ok_or_else(|| StoreError::InvalidOperationHeadsTransition {
                    operation_id: operation_id.clone(),
                    reason: "published Operation is already durable; a publication must introduce a new immutable Operation".into(),
                })?;
            let durable_heads = self
                .durable_operation_heads
                .get(space_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if cas.expected_head_ids() != durable_heads {
                return Err(invalid_operation_frontier(
                    operation,
                    "expected heads must equal the complete durable Space head set",
                ));
            }

            self.validate_worktree_parent(operation, cas)?;

            let heads = match &self.lazy_frontier {
                Some(frontier) => frontier
                    .publish(self.reader, operation, durable_heads)?
                    .map_err(|reason| invalid_operation_frontier(operation, reason))?,
                None => {
                    let mut candidate = self.durable_operation_dag.clone();
                    let insertion = if operation.kind()
                        == layrs_core::scm::OperationKind::IntegrateOperations
                    {
                        candidate.insert_integration(operation, durable_heads)
                    } else {
                        candidate.insert_batch([operation])
                    };
                    insertion.map_err(|error| {
                        invalid_operation_frontier(operation, error.to_string())
                    })?;
                    candidate.heads_in_space(space_id)
                }
            };
            if heads != cas.new_head_ids() {
                return Err(invalid_operation_frontier(
                    operation,
                    "new heads do not equal the complete candidate Space frontier",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn validate_mutation(&self, mutation: &StoreMutation) -> Result<()> {
        match mutation {
            StoreMutation::RepositoryView(cas) => {
                if !self.repository_view_in_space_result(cas.new_view_id(), cas.space_id())? {
                    return Err(mutation_rejected("RepositoryViewCas", cas.new_view_id()));
                }
                if let Some(expected) = cas.expected_view_id() {
                    if !self.repository_view_in_space_result(expected, cas.space_id())? {
                        return Err(mutation_rejected("RepositoryViewCas", expected));
                    }
                }
            }
            StoreMutation::OperationHeads(cas) => {
                for operation in cas
                    .expected_head_ids()
                    .iter()
                    .chain(std::iter::once(cas.new_operation_id()))
                    .chain(cas.new_head_ids())
                {
                    if !self.operation_in_space_result(operation, cas.space_id())? {
                        return Err(mutation_rejected("OperationHeadsCas", operation));
                    }
                }
            }
            StoreMutation::WorktreeActiveOperation(cas) => {
                // Mutable Worktree state is anchored in the durable row. A
                // same-batch immutable Worktree record cannot manufacture a
                // mutable CAS target or redefine its Space.
                let Some(worktree) = self.reader.get_worktree(cas.worktree_id())? else {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.worktree_id(),
                    ));
                };
                let Some(published) = self.published_by_space.get(worktree.space_id()) else {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.new_operation_id(),
                    ));
                };
                if published != cas.new_operation_id() {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.new_operation_id(),
                    ));
                }
                let durable_active = self.reader.worktree_active_operation(cas.worktree_id())?;
                if durable_active.as_ref() != Some(cas.expected_operation_id()) {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.expected_operation_id(),
                    ));
                }
                for operation in [cas.expected_operation_id(), published] {
                    if !self.operation_in_space_result(operation, worktree.space_id())? {
                        return Err(mutation_rejected("WorktreeActiveOperationCas", operation));
                    }
                }
            }
        }
        Ok(())
    }

    /// Whether the durable Operation `id` is in its Space's durable
    /// publication frontier (a head or an ancestor of one).
    pub(super) fn frontier_retains(&self, id: &OperationId) -> Result<bool> {
        match &self.lazy_frontier {
            None => Ok(self.durable_operation_dag.contains(id)),
            Some(frontier) => match self.reader.get_operation(id)? {
                Some(operation) => frontier.retains(self.reader, &operation),
                None => Ok(false),
            },
        }
    }

    /// Whether durable `ancestor` is `descendant` or one of its ancestors.
    pub(super) fn frontier_is_ancestor_or_equal(
        &self,
        ancestor: &OperationId,
        descendant: &OperationId,
    ) -> Result<std::result::Result<bool, String>> {
        match &self.lazy_frontier {
            None => Ok(self
                .durable_operation_dag
                .is_ancestor_or_equal(ancestor, descendant)
                .map_err(|error| error.to_string())),
            Some(frontier) => {
                // Reader failures stay the Store's errors; only the rule's
                // answer becomes a frontier refusal.
                if !self.frontier_retains(ancestor)? || !self.frontier_retains(descendant)? {
                    return Ok(Err(format!(
                        "{ancestor} or {descendant} is outside the durable frontier"
                    )));
                }
                Ok(Ok(frontier.is_ancestor_or_equal(
                    self.reader,
                    ancestor,
                    descendant,
                )?))
            }
        }
    }
}
