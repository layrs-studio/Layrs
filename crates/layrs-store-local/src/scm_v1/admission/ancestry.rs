//! Which Steps lie below which, and below the heads an Operation results in.
use super::*;

/// The new Steps below a new Step, and the durable Steps they rest on.
pub(super) type NewBelow = (HashSet<StepId>, Vec<StepId>);

/// The Steps one Operation's observations reached from its resulting
/// heads, and those still to walk.
pub(super) type ObservationWalk = (HashSet<StepId>, Vec<StepId>);

impl CompositeAdmissionResolver<'_> {
    pub(super) fn operation_reaches_step_result(
        &self,
        operation: &OperationId,
        step: &StepId,
    ) -> Result<bool> {
        if let Some(result) = self
            .operation_step_closures
            .lock()
            .ok()
            .and_then(|cache| cache.get(operation).map(|closure| closure.contains(step)))
        {
            return Ok(result);
        }
        let overlay = match self.overlay_entity("Operation", operation.as_str()) {
            Some(EntityRecord::Operation(value)) => Some(value.clone()),
            _ => None,
        };
        let operation_value = match overlay {
            Some(value) => Some(value),
            None => self.reader.get_operation(operation)?,
        };
        let Some(operation_value) = operation_value else {
            return Ok(false);
        };
        let Some(view) = self.view(operation_value.resulting_view_id())? else {
            return Ok(false);
        };
        let heads = view.layer_heads().iter().flat_map(|heads| heads.step_ids());
        if self.bounded {
            return self.bounded_operation_reaches(
                operation_value.resulting_view_id(),
                heads,
                step,
            );
        }
        if heads.clone().all(|head| self.step_dag.contains(head)) {
            // Observations share the Operation's immutable resulting View. Walk
            // its union closure once, rather than charging every observation x
            // head pair. Both cached relations and graph work stay bounded.
            let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
            let mut closure = BTreeSet::new();
            let mut pending: Vec<_> = heads.cloned().collect();
            while let Some(id) = pending.pop() {
                if !closure.insert(id.clone()) {
                    continue;
                }
                let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
                require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
                pending.extend(self.step_dag.parents(&id).map_err(graph_corruption)?);
            }
            let result = closure.contains(step);
            if let Ok(mut cache) = self.operation_step_closures.lock() {
                cache.insert(operation.clone(), closure);
            }
            return Ok(result);
        }
        // A capture observes its own new head: equality first, ancestry only
        // when no head is the Step.
        if view
            .layer_heads()
            .iter()
            .flat_map(|heads| heads.step_ids())
            .any(|head| head == step)
        {
            return Ok(true);
        }
        for head in view.layer_heads().iter().flat_map(|heads| heads.step_ids()) {
            if self.is_step_ancestor_result(step, head)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the topological order of the Steps held here already rules out
    /// `ancestor`, without a walk.
    pub(super) fn ranked_apart(&self, ancestor: &StepId, descendant: &StepId) -> bool {
        let rank = |id| match self.bounded {
            true => self.new_step_ranks.get(id),
            false => self.step_ranks.get(id),
        };
        matches!((rank(ancestor), rank(descendant)), (Some(a), Some(d)) if a >= d)
    }

    pub(super) fn is_step_ancestor_result(
        &self,
        ancestor: &StepId,
        descendant: &StepId,
    ) -> Result<bool> {
        // The cycle check of every Step a batch brings ends here: charged, a
        // clone would be refused for the length of its history.
        if self.ranked_apart(ancestor, descendant) {
            return Ok(false);
        }
        let key = (ancestor.clone(), descendant.clone());
        if let Some(value) = self
            .ancestor_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).copied())
        {
            return Ok(value);
        }
        let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
        require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
        let value = if self.bounded {
            self.bounded_is_step_ancestor(ancestor, descendant)?
        } else if self.step_ranks.contains_key(ancestor) && self.step_ranks.contains_key(descendant)
        {
            if let Some(value) = self
                .ancestor_sets
                .lock()
                .ok()
                .and_then(|cache| cache.get(descendant).map(|set| set.contains(ancestor)))
            {
                value
            } else {
                let ancestors: BTreeSet<_> = self
                    .step_dag
                    .ancestors(descendant)
                    .map_err(graph_corruption)?
                    .into_iter()
                    .collect();
                let relations = self
                    .ancestor_relations
                    .fetch_add(ancestors.len(), Ordering::Relaxed)
                    .saturating_add(ancestors.len());
                require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
                let value = ancestors.contains(ancestor);
                if let Ok(mut cache) = self.ancestor_sets.lock() {
                    cache.insert(descendant.clone(), ancestors);
                }
                value
            }
        } else {
            self.reader.is_step_ancestor(ancestor, descendant)?
        };
        if let Ok(mut cache) = self.ancestor_cache.lock() {
            cache.insert(key, value);
        }
        Ok(value)
    }

    /// Ancestry without the Step DAG: a Step this batch introduces is never an
    /// ancestor of a durable one; otherwise the new Steps below the descendant
    /// (found once per descendant) and the durable history they rest on are
    /// walked, every Step visited charged to the ancestor relations budget.
    pub(super) fn bounded_is_step_ancestor(
        &self,
        ancestor: &StepId,
        descendant: &StepId,
    ) -> Result<bool> {
        if ancestor == descendant {
            return Ok(false);
        }
        let new_ancestor = self.new_steps.contains_key(ancestor);
        if !self.new_steps.contains_key(descendant) {
            return if new_ancestor {
                Ok(false)
            } else {
                self.durable_reaches(ancestor, [descendant.clone()])
            };
        }
        let below = self.new_below(descendant)?;
        if new_ancestor {
            return Ok(below.0.contains(ancestor));
        }
        // A durable ancestor: one of the durable Steps the new ones rest on,
        // or below them.
        if below.1.contains(ancestor) {
            return Ok(true);
        }
        self.durable_reaches(ancestor, below.1.iter().cloned())
    }

    /// The new Steps below the new Step `descendant`, and the durable Steps
    /// they rest on: walked once per descendant, each new Step charged.
    pub(super) fn new_below(&self, descendant: &StepId) -> Result<std::sync::Arc<NewBelow>> {
        let poisoned = || StoreError::Backend {
            message: "new Step ancestry poisoned".into(),
        };
        if let Some(found) = self
            .new_below
            .lock()
            .map_err(|_| poisoned())?
            .get(descendant)
        {
            return Ok(std::sync::Arc::clone(found));
        }
        let mut new = HashSet::new();
        let mut durable = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = vec![descendant];
        while let Some(id) = pending.pop() {
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            let Some(step) = self.new_steps.get(id) else {
                continue;
            };
            for parent in step.parent_step_ids() {
                if !seen.insert(parent) {
                    continue;
                }
                if self.new_steps.contains_key(parent) {
                    new.insert(parent.clone());
                    pending.push(parent);
                } else {
                    durable.push(parent.clone());
                }
            }
        }
        let found = std::sync::Arc::new((new, durable));
        self.new_below
            .lock()
            .map_err(|_| poisoned())?
            .insert(descendant.clone(), std::sync::Arc::clone(&found));
        Ok(found)
    }

    /// Whether the durable `ancestor` is strictly below one of the durable
    /// Steps `from`: one walk of durable history shared by all of them, each
    /// Step visited charged to the ancestor relations budget. A Step it cannot
    /// read is corruption.
    pub(super) fn durable_reaches(
        &self,
        ancestor: &StepId,
        from: impl IntoIterator<Item = StepId>,
    ) -> Result<bool> {
        let mut seen = HashSet::new();
        let mut pending: Vec<StepId> = from.into_iter().collect();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            for parent in self.step_parents(&id)? {
                if parent == *ancestor {
                    return Ok(true);
                }
                if !seen.contains(&parent) {
                    pending.push(parent);
                }
            }
        }
        Ok(false)
    }

    /// The parents of a Step of the batch or the Store, a visit charged to the
    /// ancestor relations budget. A Step it cannot read is corruption.
    pub(super) fn step_parents(&self, id: &StepId) -> Result<Vec<StepId>> {
        let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
        require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
        if let Some(CanonicalObject::Step(step)) =
            self.overlay_object(&StoreObjectId::Step(id.clone()))
        {
            return Ok(step.parent_step_ids().to_vec());
        }
        let step = self
            .reader
            .get_step(id)?
            .ok_or_else(|| StoreError::Corruption {
                message: format!("Step DAG references Step {id} that cannot be read"),
            })?;
        Ok(step.parent_step_ids().to_vec())
    }

    /// `operation_reaches_step` without the Step DAG: equality with a head
    /// first, then one walk per resulting View down from its heads, shared by
    /// all its observations and charged as the complete resolver's union
    /// closure is.
    pub(super) fn bounded_operation_reaches<'h>(
        &self,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId> + Clone,
        step: &StepId,
    ) -> Result<bool> {
        if heads.clone().any(|head| head == step) {
            return Ok(true);
        }
        // A durable Step never leads to a new one: for a new Step, only the new
        // Steps are walked, once per resulting View and charged.
        if self.new_steps.contains_key(step) {
            return Ok(self.new_reached_from(view, heads)?.contains(step));
        }
        let mut walks = self
            .observation_walks
            .lock()
            .map_err(|_| StoreError::Backend {
                message: "observation walk poisoned".into(),
            })?;
        // One walk per resulting View, shared by every Operation that has it.
        let walk = match walks.entry(view.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
                require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
                entry.insert((HashSet::new(), heads.cloned().collect::<Vec<_>>()))
            }
        };
        let (reached, pending) = walk;
        loop {
            if reached.contains(step) {
                return Ok(true);
            }
            let Some(next) = pending.pop() else {
                return Ok(false);
            };
            if !reached.insert(next.clone()) {
                continue;
            }
            let parents = self.step_parents(&next)?.into_iter();
            pending.extend(parents.filter(|parent| !reached.contains(parent)));
        }
    }

    /// The new Steps a resulting View's new heads reach (themselves
    /// included), walked once per View: one query and a relation per Step.
    pub(super) fn new_reached_from<'h>(
        &self,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId>,
    ) -> Result<std::sync::Arc<HashSet<StepId>>> {
        let poisoned = || StoreError::Backend {
            message: "observation walk poisoned".into(),
        };
        if let Some(found) = self
            .new_observation_walks
            .lock()
            .map_err(|_| poisoned())?
            .get(view)
        {
            return Ok(std::sync::Arc::clone(found));
        }
        let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
        require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
        let mut reached = HashSet::new();
        let mut pending: Vec<&StepId> = heads
            .filter(|head| self.new_steps.contains_key(*head))
            .collect();
        while let Some(id) = pending.pop() {
            if !reached.insert(id.clone()) {
                continue;
            }
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            if let Some(step) = self.new_steps.get(id) {
                pending.extend(
                    step.parent_step_ids()
                        .iter()
                        .filter(|parent| self.new_steps.contains_key(*parent)),
                );
            }
        }
        let found = std::sync::Arc::new(reached);
        self.new_observation_walks
            .lock()
            .map_err(|_| poisoned())?
            .insert(view.clone(), std::sync::Arc::clone(&found));
        Ok(found)
    }
}
