//! Which Steps lie below which, and below the heads an Operation results in.
//!
//! Over a bounded history, a Step the batch introduces is never below a durable
//! one: only the new Steps are walked to find it. Every walk is charged.
use super::*;
use bounded::{Below, BoundedHistory, ResultWalk};
use complete::CompleteHistory;
use std::sync::Arc;

fn poisoned() -> StoreError {
    StoreError::Backend {
        message: "Step ancestry poisoned".into(),
    }
}

impl CompositeAdmissionResolver<'_> {
    /// Whether `step` is a head of the View `operation` results in, or below
    /// one.
    pub(super) fn operation_reaches_step_result(
        &self,
        operation: &OperationId,
        step: &StepId,
    ) -> Result<bool> {
        let Some(value) = self.operation(operation)? else {
            return Ok(false);
        };
        let Some(view) = self.view(value.resulting_view_id())? else {
            return Ok(false);
        };
        let heads = view.layer_heads().iter().flat_map(|heads| heads.step_ids());
        match &self.history {
            History::Bounded(history) => self.view_reaches(history, view.id(), heads, step),
            History::Complete(history) => {
                self.operation_reaches_loaded(history, operation, heads, step)
            }
        }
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
        self.ancestor_queries.charge(1)?;
        let value = match &self.history {
            History::Bounded(history) => self.is_below(history, ancestor, descendant)?,
            History::Complete(history) => self.is_loaded_below(history, ancestor, descendant)?,
        };
        if let Ok(mut cache) = self.ancestor_cache.lock() {
            cache.insert(key, value);
        }
        Ok(value)
    }

    /// Whether the topological order of the Steps held here already rules out
    /// `ancestor`, without a walk.
    fn ranked_apart(&self, ancestor: &StepId, descendant: &StepId) -> bool {
        let rank = |id| match &self.history {
            History::Bounded(history) => history.step_ranks.get(id),
            History::Complete(history) => history.step_ranks.get(id),
        };
        matches!((rank(ancestor), rank(descendant)), (Some(a), Some(d)) if a >= d)
    }

    /// The observations of an Operation share its resulting View: the Steps
    /// below its heads are found once, not once per observation and head.
    fn operation_reaches_loaded<'h>(
        &self,
        history: &CompleteHistory,
        operation: &OperationId,
        mut heads: impl Iterator<Item = &'h StepId> + Clone,
        step: &StepId,
    ) -> Result<bool> {
        if !heads.clone().all(|head| history.steps.contains(head)) {
            // A capture observes its own new head: equality first, ancestry
            // only when no head is the Step.
            if heads.clone().any(|head| head == step) {
                return Ok(true);
            }
            return heads.try_fold(false, |found, head| {
                Ok(found || self.is_step_ancestor_result(step, head)?)
            });
        }
        let mut results = history.results.lock().map_err(|_| poisoned())?;
        if let Some(reached) = results.get(operation) {
            return Ok(reached.contains(step));
        }
        self.ancestor_queries.charge(1)?;
        let mut reached = BTreeSet::new();
        let mut pending: Vec<_> = heads.cloned().collect();
        while let Some(id) = pending.pop() {
            if !reached.insert(id.clone()) {
                continue;
            }
            self.ancestor_relations.charge(1)?;
            pending.extend(history.steps.parents(&id).map_err(graph_corruption)?);
        }
        let found = reached.contains(step);
        results.insert(operation.clone(), reached);
        Ok(found)
    }

    fn is_loaded_below(
        &self,
        history: &CompleteHistory,
        ancestor: &StepId,
        descendant: &StepId,
    ) -> Result<bool> {
        if !history.steps.contains(ancestor) || !history.steps.contains(descendant) {
            return self.reader.is_step_ancestor(ancestor, descendant);
        }
        let mut known = history.ancestors.lock().map_err(|_| poisoned())?;
        if let Some(ancestors) = known.get(descendant) {
            return Ok(ancestors.contains(ancestor));
        }
        let ancestors = history
            .steps
            .ancestors(descendant)
            .map_err(graph_corruption)?;
        self.ancestor_relations.charge(ancestors.len())?;
        let ancestors: BTreeSet<_> = ancestors.into_iter().collect();
        let found = ancestors.contains(ancestor);
        known.insert(descendant.clone(), ancestors);
        Ok(found)
    }

    fn is_below(
        &self,
        history: &BoundedHistory,
        ancestor: &StepId,
        descendant: &StepId,
    ) -> Result<bool> {
        if ancestor == descendant {
            return Ok(false);
        }
        let new_ancestor = history.steps.contains_key(ancestor);
        if !history.steps.contains_key(descendant) {
            return if new_ancestor {
                Ok(false)
            } else {
                self.durable_reaches(ancestor, [descendant.clone()])
            };
        }
        let below = self.below(history, descendant)?;
        if new_ancestor {
            return Ok(below.new.contains(ancestor));
        }
        if below.durable.contains(ancestor) {
            return Ok(true);
        }
        self.durable_reaches(ancestor, below.durable.iter().cloned())
    }

    /// What the new Step `descendant` rests on, found once.
    fn below(&self, history: &BoundedHistory, descendant: &StepId) -> Result<Arc<Below>> {
        if let Some(found) = history
            .below
            .lock()
            .map_err(|_| poisoned())?
            .get(descendant)
        {
            return Ok(Arc::clone(found));
        }
        let mut below = Below {
            new: HashSet::new(),
            durable: Vec::new(),
        };
        let mut seen = HashSet::new();
        let mut pending = vec![descendant];
        while let Some(id) = pending.pop() {
            self.ancestor_relations.charge(1)?;
            let Some(step) = history.steps.get(id) else {
                continue;
            };
            for parent in step.parent_step_ids() {
                if !seen.insert(parent) {
                    continue;
                }
                if history.steps.contains_key(parent) {
                    below.new.insert(parent.clone());
                    pending.push(parent);
                } else {
                    below.durable.push(parent.clone());
                }
            }
        }
        let below = Arc::new(below);
        history
            .below
            .lock()
            .map_err(|_| poisoned())?
            .insert(descendant.clone(), Arc::clone(&below));
        Ok(below)
    }

    /// Whether the durable `ancestor` is strictly below one of the durable
    /// Steps `from`: one walk shared by all of them.
    fn durable_reaches(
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

    /// The parents of a Step of the batch or the Store, a visit charged. A Step
    /// it cannot read is corruption.
    pub(super) fn step_parents(&self, id: &StepId) -> Result<Vec<StepId>> {
        self.ancestor_relations.charge(1)?;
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

    /// Whether `step` is one of the `heads` of `view` or below one. One walk
    /// per View, shared by every Operation that results in it and every
    /// observation of these.
    fn view_reaches<'h>(
        &self,
        history: &BoundedHistory,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId> + Clone,
        step: &StepId,
    ) -> Result<bool> {
        if heads.clone().any(|head| head == step) {
            return Ok(true);
        }
        if history.steps.contains_key(step) {
            return Ok(self.new_steps_of(history, view, heads)?.contains(step));
        }
        let mut walks = history.results.lock().map_err(|_| poisoned())?;
        let walk = match walks.entry(view.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                self.ancestor_queries.charge(1)?;
                entry.insert(ResultWalk {
                    reached: HashSet::new(),
                    pending: heads.cloned().collect(),
                })
            }
        };
        loop {
            if walk.reached.contains(step) {
                return Ok(true);
            }
            let Some(next) = walk.pending.pop() else {
                return Ok(false);
            };
            if !walk.reached.insert(next.clone()) {
                continue;
            }
            for parent in self.step_parents(&next)? {
                if !walk.reached.contains(&parent) {
                    walk.pending.push(parent);
                }
            }
        }
    }

    /// The new Steps among the `heads` of `view` and below them, found once.
    fn new_steps_of<'h>(
        &self,
        history: &BoundedHistory,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId>,
    ) -> Result<Arc<HashSet<StepId>>> {
        let known = || history.new_results.lock().map_err(|_| poisoned());
        if let Some(found) = known()?.get(view) {
            return Ok(Arc::clone(found));
        }
        self.ancestor_queries.charge(1)?;
        let mut reached = HashSet::new();
        let mut pending: Vec<&StepId> = heads.collect();
        while let Some(id) = pending.pop() {
            let Some(step) = history.steps.get(id) else {
                continue;
            };
            if reached.insert(id.clone()) {
                self.ancestor_relations.charge(1)?;
                pending.extend(step.parent_step_ids());
            }
        }
        let reached = Arc::new(reached);
        known()?.insert(view.clone(), Arc::clone(&reached));
        Ok(reached)
    }
}
