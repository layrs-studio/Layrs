//! Deterministic View transition independent of PostgreSQL and CAS.
use super::{V3StoreError, V3StoreResult};
use layrs_core::scm::{LayerHeadSet, LayerId, ObjectId, RepositoryView, StepId};
use layrs_graph::scm::Ancestry;
use layrs_sync::v3::{
    DecisionRecord, LayerMutationIntent, LayerMutationMode, LayerMutationResult, Nullable,
    Rejection, RejectionCode, RepositoryViewMutation, ViewOutcome,
};
use std::collections::{BTreeMap, BTreeSet};

/// Why a transaction ends early.
#[derive(Debug)]
pub(crate) enum Stop {
    /// Its receipt says so to the client.
    Refused(Rejection),
    /// The request fails, without a receipt.
    Failed(V3StoreError),
}
impl From<Rejection> for Stop {
    fn from(rejection: Rejection) -> Self {
        Self::Refused(rejection)
    }
}
impl<E: Into<V3StoreError>> From<E> for Stop {
    /// Content that passes a limit passes it at every attempt: a request that
    /// failed for it would be sent again for ever.
    fn from(error: E) -> Self {
        match error.into() {
            error @ V3StoreError::LimitExceeded { .. } => {
                reject(RejectionCode::LimitExceeded, error.to_string()).into()
            }
            error => Self::Failed(error),
        }
    }
}

pub(crate) type Checked<T = ()> = Result<T, Stop>;

/// A refusal is a decision about the transaction, not an error of the server.
pub(crate) fn decided<T>(checked: Checked<T>) -> V3StoreResult<Result<T, Rejection>> {
    match checked {
        Ok(value) => Ok(Ok(value)),
        Err(Stop::Refused(rejection)) => Ok(Err(rejection)),
        Err(Stop::Failed(error)) => Err(error),
    }
}

pub(crate) fn refuse(code: RejectionCode, message: &str) -> Stop {
    reject(code, message).into()
}

pub(crate) fn reject(code: RejectionCode, message: impl Into<String>) -> Rejection {
    Rejection {
        code,
        message: message.into(),
        target_id: None,
    }
}

fn invalid(message: &str) -> Rejection {
    reject(RejectionCode::InvalidViewMutation, message)
}

pub(crate) struct PlannedView {
    pub view: RepositoryView,
    pub layers: Vec<LayerMutationResult>,
    pub outcome: ViewOutcome,
}

pub(crate) struct ViewChange<'a> {
    pub current: &'a RepositoryView,
    pub generation: u64,
    pub expected: &'a RepositoryView,
    pub proposed: &'a RepositoryView,
    pub mutation: &'a RepositoryViewMutation,
}

type Heads<'a> = BTreeMap<&'a LayerId, &'a [StepId]>;

fn heads(view: &RepositoryView) -> Heads<'_> {
    let layers = view.layer_heads().iter();
    layers
        .map(|heads| (heads.layer_id(), heads.step_ids()))
        .collect()
}

impl ViewChange<'_> {
    /// The Layers whose heads the proposal changes.
    fn changed_layers(&self) -> BTreeSet<&LayerId> {
        let before = heads(self.expected);
        let changed = |(id, heads): (_, &[StepId])| (before.get(id) != Some(&heads)).then_some(id);
        heads(self.proposed)
            .into_iter()
            .filter_map(changed)
            .collect()
    }

    /// The heads that the plan relates in each Layer that changes.
    pub fn related_heads(&self) -> BTreeMap<LayerId, Vec<StepId>> {
        let views = [self.expected, self.current, self.proposed].map(heads);
        let related = |id: &LayerId| -> BTreeSet<StepId> {
            let heads = views.iter().filter_map(|heads| heads.get(id));
            heads.copied().flatten().cloned().collect()
        };
        let layers = self.changed_layers().into_iter();
        layers
            .map(|id| (id.clone(), Vec::from_iter(related(id))))
            .collect()
    }

    /// `histories` relates the heads of each Layer that changes; it lacks a
    /// Layer when one of its heads is unknown.
    pub fn plan(
        &self,
        histories: &BTreeMap<LayerId, Ancestry>,
        decisions: &BTreeMap<ObjectId, DecisionRecord>,
    ) -> Result<PlannedView, Rejection> {
        self.check_scope()?;
        self.check_heads(histories)?;
        self.check_removals()?;
        self.check_intents()?;
        self.check_generation()?;
        let [observed, previous, target] = [self.expected, self.current, self.proposed].map(heads);
        let heads_in = |heads: &Heads<'_>, id| heads.get(id).copied().unwrap_or_default().to_vec();
        let mut result = previous.clone();
        let mut layers = Vec::new();
        for intent in &self.mutation.layer_mutations {
            let id = &intent.layer_id;
            let change = LayerChange {
                history: &histories[id],
                observed: heads_in(&observed, id),
                previous: heads_in(&previous, id),
                target: heads_in(&target, id),
            };
            let resulting = match intent.mode {
                LayerMutationMode::Advance => change.advance()?,
                LayerMutationMode::Integrate => change.integrate()?,
                LayerMutationMode::Choose => change.choose(self.decision(intent, decisions)?)?,
            };
            layers.push(LayerMutationResult {
                layer_id: id.clone(),
                mode: intent.mode,
                divergence_created: change.previous.len() <= 1 && resulting.len() > 1,
                previous_heads: change.previous,
                proposed_heads: change.target,
                resulting_heads: resulting,
                decision_product_object_id: Nullable(intent.decision_product_object_id.clone()),
            });
        }
        for layer in &layers {
            result.insert(&layer.layer_id, &layer.resulting_heads);
        }
        let view = self.resulting_view(result)?;
        let outcome = self.outcome(&view);
        Ok(PlannedView {
            view,
            layers,
            outcome,
        })
    }

    fn check_scope(&self) -> Result<(), Rejection> {
        if self.current.space_id() != self.expected.space_id()
            || self.current.space_id() != self.proposed.space_id()
            || !self.proposed.worktrees().is_empty()
            || !self.current.worktrees().is_empty()
        {
            return Err(invalid("View scope or Worktree state is invalid"));
        }
        Ok(())
    }

    /// The heads of the other Layers were admitted with the expected View.
    fn check_heads(&self, histories: &BTreeMap<LayerId, Ancestry>) -> Result<(), Rejection> {
        let proposed = heads(self.proposed);
        let admissible = |id: &LayerId| {
            let history = histories.get(id);
            history
                .is_some_and(|history| maximal(history, proposed[id]).len() == proposed[id].len())
        };
        if !self.changed_layers().into_iter().all(admissible) {
            return Err(invalid("proposed heads must be known antichains"));
        }
        Ok(())
    }

    /// Removing an empty Layer is still a reference mutation, never an
    /// implicit omission.
    fn check_removals(&self) -> Result<(), Rejection> {
        let proposed = heads(self.proposed);
        if heads(self.expected)
            .keys()
            .any(|id| !proposed.contains_key(id))
        {
            return Err(invalid(
                "Layer removal requires a separate explicit lifecycle operation",
            ));
        }
        let (markers, releases) = (self.proposed.marker_ids(), self.proposed.release_ids());
        if (self.expected.marker_ids().iter()).any(|id| !markers.contains(id))
            || (self.expected.release_ids().iter()).any(|id| !releases.contains(id))
        {
            return Err(invalid(
                "published named references cannot be removed implicitly",
            ));
        }
        Ok(())
    }

    fn check_intents(&self) -> Result<(), Rejection> {
        let intents = &self.mutation.layer_mutations;
        let declared: BTreeSet<_> = intents.iter().map(|intent| &intent.layer_id).collect();
        if declared != self.changed_layers() || declared.len() != intents.len() {
            return Err(invalid(
                "Layer intents must exactly match proposed differences",
            ));
        }
        Ok(())
    }

    /// Only an integration may start from a View that is no longer current.
    fn check_generation(&self) -> Result<(), Rejection> {
        let mutation = self.mutation;
        let stale = mutation.expected_generation != self.generation
            || mutation.expected_current_view_id != *self.current.id();
        let mut intents = mutation.layer_mutations.iter();
        if stale
            && (mutation.layer_mutations.is_empty()
                || intents.any(|intent| intent.mode != LayerMutationMode::Integrate))
        {
            return Err(reject(
                RejectionCode::ViewGenerationConflict,
                "expected View/generation is no longer current",
            ));
        }
        Ok(())
    }

    fn decision<'d>(
        &self,
        intent: &LayerMutationIntent,
        decisions: &'d BTreeMap<ObjectId, DecisionRecord>,
    ) -> Result<&'d DecisionRecord, Rejection> {
        let id = intent.decision_product_object_id.as_ref();
        let record = id
            .and_then(|id| decisions.get(id))
            .ok_or_else(|| invalid("choose requires an exact verified Decision Product object"))?;
        if record.space_id != *self.current.space_id() || record.layer_id != intent.layer_id {
            return Err(invalid(INEXACT_DECISION));
        }
        Ok(record)
    }

    fn resulting_view(&self, layers: Heads<'_>) -> Result<RepositoryView, Rejection> {
        let (current, proposed) = (self.current, self.proposed);
        let markers: BTreeSet<_> = (current.marker_ids().iter())
            .chain(proposed.marker_ids())
            .cloned()
            .collect();
        let releases: BTreeSet<_> = (current.release_ids().iter())
            .chain(proposed.release_ids())
            .cloned()
            .collect();
        let layers = layers.into_iter().map(|(id, heads)| {
            LayerHeadSet::new(id.clone(), heads.to_vec()).expect("validated unique heads")
        });
        RepositoryView::new(
            current.space_id().clone(),
            layers.collect(),
            markers.into_iter().collect(),
            releases.into_iter().collect(),
            vec![],
        )
        .map_err(|_| invalid("invalid resulting View"))
    }

    fn outcome(&self, view: &RepositoryView) -> ViewOutcome {
        let all = |mode| (self.mutation.layer_mutations.iter()).all(|intent| intent.mode == mode);
        if view.id() == self.current.id() {
            ViewOutcome::NoOp
        } else if all(LayerMutationMode::Advance) {
            ViewOutcome::Advanced
        } else if all(LayerMutationMode::Integrate) {
            ViewOutcome::Integrated
        } else if all(LayerMutationMode::Choose) {
            ViewOutcome::Chosen
        } else {
            ViewOutcome::Mixed
        }
    }
}

const INEXACT_DECISION: &str =
    "Decision must name the exact Space, Layer, chosen heads and actually discarded current heads";

/// The heads of one Layer: those the client saw, those there now, and those it
/// wants.
struct LayerChange<'a> {
    history: &'a Ancestry,
    observed: Vec<StepId>,
    previous: Vec<StepId>,
    target: Vec<StepId>,
}

impl LayerChange<'_> {
    fn covers(&self, old: &StepId, new: &StepId) -> bool {
        old == new || self.history.precedes(old, new)
    }

    /// Whether a wanted head includes `old`.
    fn kept(&self, old: &StepId) -> bool {
        self.target.iter().any(|new| self.covers(old, new))
    }

    /// The current heads that no wanted one includes.
    fn discarded(&self) -> Vec<StepId> {
        let lost = self.previous.iter().filter(|old| !self.kept(old));
        lost.cloned().collect()
    }

    fn advance(&self) -> Result<Vec<StepId>, Rejection> {
        if !self.discarded().is_empty() {
            return Err(invalid("advance would discard a current head"));
        }
        Ok(self.target.clone())
    }

    fn integrate(&self) -> Result<Vec<StepId>, Rejection> {
        let descends = |new| self.observed.iter().any(|old| self.covers(old, new));
        // A client that received heads beside its own proposes them all.
        if !self.target.iter().all(descends) && !self.observed.iter().all(|old| self.kept(old)) {
            return Err(invalid(
                "integration head does not descend from observed history",
            ));
        }
        let union: BTreeSet<_> = self.previous.iter().chain(&self.target).cloned().collect();
        Ok(maximal(self.history, &Vec::from_iter(union)))
    }

    fn choose(&self, decision: &DecisionRecord) -> Result<Vec<StepId>, Rejection> {
        if decision.chosen_head_step_ids != self.target
            || decision.discarded_head_step_ids != self.discarded()
        {
            return Err(invalid(INEXACT_DECISION));
        }
        Ok(self.target.clone())
    }
}

/// Those of `heads`, in order, that are no ancestor of another one.
fn maximal(history: &Ancestry, heads: &[StepId]) -> Vec<StepId> {
    let included = |head: &&StepId| heads.iter().any(|other| history.precedes(head, other));
    heads
        .iter()
        .filter(|head| !included(head))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{MarkerId, SpaceId, Step, TreeId};
    use layrs_sync::v3::{MutationId, ProposedRepositoryView};
    use std::convert::Infallible;
    fn step(seed: u64, parents: &[&Step]) -> Step {
        Step::new(
            parents.iter().map(|s| s.id().clone()).collect(),
            TreeId::parse(format!("blake3:{seed:064x}")).unwrap(),
        )
        .unwrap()
    }
    fn view(heads: &[&Step]) -> RepositoryView {
        RepositoryView::new(
            SpaceId::parse("space:a").unwrap(),
            vec![
                LayerHeadSet::new(
                    LayerId::parse("layer:main").unwrap(),
                    heads.iter().map(|s| s.id().clone()).collect(),
                )
                .unwrap(),
            ],
            vec![],
            vec![],
            vec![],
        )
        .unwrap()
    }
    fn mutation(
        expected: &RepositoryView,
        proposed: &RepositoryView,
        mode: LayerMutationMode,
    ) -> RepositoryViewMutation {
        RepositoryViewMutation {
            mutation_id: MutationId::parse("mutation:test").unwrap(),
            expected_current_view_id: expected.id().clone(),
            expected_generation: 1,
            proposed_view: ProposedRepositoryView::Inline {
                view: proposed.clone(),
            },
            layer_mutations: vec![LayerMutationIntent {
                layer_id: LayerId::parse("layer:main").unwrap(),
                mode,
                decision_product_object_id: None,
            }],
            expected_policy_version_object_ids: vec![],
        }
    }
    fn plan_view(
        graph: &[&Step],
        current: &RepositoryView,
        generation: u64,
        expected: &RepositoryView,
        proposed: &RepositoryView,
        mutation: &RepositoryViewMutation,
    ) -> Result<PlannedView, Rejection> {
        let decisions = BTreeMap::new();
        plan_with_decisions(
            graph, current, generation, expected, proposed, mutation, &decisions,
        )
    }
    fn plan_with_decisions(
        graph: &[&Step],
        current: &RepositoryView,
        generation: u64,
        expected: &RepositoryView,
        proposed: &RepositoryView,
        mutation: &RepositoryViewMutation,
        decisions: &BTreeMap<ObjectId, DecisionRecord>,
    ) -> Result<PlannedView, Rejection> {
        let change = ViewChange {
            current,
            generation,
            expected,
            proposed,
            mutation,
        };
        let parents = |id: &StepId| {
            let step = graph.iter().find(|step| step.id() == id).unwrap();
            Ok::<_, Infallible>(step.parent_step_ids().to_vec())
        };
        let history = |(layer, heads): (_, Vec<_>)| {
            let Ok(history) = Ancestry::read(&heads, parents);
            (layer, history)
        };
        change.plan(
            &change.related_heads().into_iter().map(history).collect(),
            decisions,
        )
    }
    #[test]
    fn choose_binds_exact_discard_and_does_not_discard_a_retained_ancestor() {
        use layrs_core::scm::{ActorId, Timestamp};
        use layrs_sync::v3::{DecisionId, DecisionSchemaVersion};
        let base = step(1, &[]);
        let left = step(2, &[&base]);
        let right = step(3, &[&base]);
        let child = step(4, &[&left]);
        let graph = [&base, &left, &right, &child];
        let current = view(&[&left, &right]);
        let proposed = view(&[&child]);
        let mut intent = mutation(&current, &proposed, LayerMutationMode::Choose);
        let id = ObjectId::parse(format!("blake3:{:064x}", 99)).unwrap();
        intent.layer_mutations[0].decision_product_object_id = Some(id.clone());
        let record = DecisionRecord {
            schema_version: DecisionSchemaVersion::V1,
            decision_id: DecisionId::parse("decision:test").unwrap(),
            space_id: current.space_id().clone(),
            layer_id: LayerId::parse("layer:main").unwrap(),
            discarded_head_step_ids: vec![right.id().clone()],
            chosen_head_step_ids: vec![child.id().clone()],
            reason: "Retain left through its descendant".into(),
            decided_by: ActorId::parse("actor:admin").unwrap(),
            decided_at: Timestamp::parse("2026-09-20T00:00:00Z").unwrap(),
        };
        let mut records = BTreeMap::from([(id.clone(), record)]);
        let plan = plan_with_decisions(&graph, &current, 1, &current, &proposed, &intent, &records)
            .unwrap();
        assert_eq!(plan.outcome, ViewOutcome::Chosen);
        assert_eq!(plan.view, proposed);
        assert_eq!(
            plan.layers[0].decision_product_object_id.as_ref(),
            Some(&id)
        );
        assert!(
            plan_with_decisions(&graph, &current, 2, &current, &proposed, &intent, &records)
                .is_err()
        );
        records.get_mut(&id).unwrap().discarded_head_step_ids =
            current.layer_heads()[0].step_ids().to_vec();
        assert!(
            plan_with_decisions(&graph, &current, 1, &current, &proposed, &intent, &records)
                .is_err()
        );
        let empty = view(&[]);
        intent.proposed_view = ProposedRepositoryView::Inline {
            view: empty.clone(),
        };
        records.get_mut(&id).unwrap().chosen_head_step_ids.clear();
        assert_eq!(
            plan_with_decisions(&graph, &current, 1, &current, &empty, &intent, &records)
                .unwrap()
                .view,
            empty
        );
        records.get_mut(&id).unwrap().layer_id = LayerId::parse("layer:wrong").unwrap();
        assert!(
            plan_with_decisions(&graph, &current, 1, &current, &empty, &intent, &records).is_err()
        );
    }
    #[test]
    fn advance_preserves_ancestry_and_refuses_discard() {
        let root = step(1, &[]);
        let next = step(2, &[&root]);
        let other = step(3, &[]);
        let graph = [&root, &next, &other];
        let current = view(&[&root]);
        let proposed = view(&[&next]);
        assert_eq!(
            plan_view(
                &graph,
                &current,
                1,
                &current,
                &proposed,
                &mutation(&current, &proposed, LayerMutationMode::Advance)
            )
            .unwrap()
            .view,
            proposed
        );
        let invalid = view(&[&other]);
        assert!(
            plan_view(
                &graph,
                &current,
                1,
                &current,
                &invalid,
                &mutation(&current, &invalid, LayerMutationMode::Advance)
            )
            .is_err()
        );
    }
    #[test]
    fn reference_only_requires_exact_cas_and_cannot_hide_heads_or_removals() {
        use layrs_sync::v3::ValidateV3;
        let root = step(1, &[]);
        let next = step(2, &[&root]);
        let graph = [&root, &next];
        let current = view(&[&root]);
        let proposed = RepositoryView::new(
            current.space_id().clone(),
            current.layer_heads().to_vec(),
            vec![MarkerId::parse("marker:new").unwrap()],
            vec![],
            vec![],
        )
        .unwrap();
        let mut change = mutation(&current, &proposed, LayerMutationMode::Advance);
        change.layer_mutations.clear();
        change.validate_v3().unwrap();
        assert_eq!(
            plan_view(&graph, &current, 1, &current, &proposed, &change)
                .unwrap()
                .view,
            proposed
        );
        assert_eq!(
            plan_view(&graph, &current, 2, &current, &proposed, &change)
                .err()
                .unwrap()
                .code,
            RejectionCode::ViewGenerationConflict
        );
        assert!(plan_view(&graph, &current, 1, &current, &view(&[&next]), &change).is_err());
        let mut unchanged = change.clone();
        unchanged.proposed_view = ProposedRepositoryView::Inline {
            view: current.clone(),
        };
        assert!(unchanged.validate_v3().is_err());
        assert!(plan_view(&graph, &proposed, 1, &proposed, &current, &change).is_err());
    }
    #[test]
    fn stale_integration_keeps_concurrent_heads_and_named_points() {
        let root = step(1, &[]);
        let left = step(2, &[&root]);
        let right = step(3, &[&root]);
        let graph = [&root, &left, &right];
        let expected = view(&[&root]);
        let proposed = view(&[&left]);
        let current = RepositoryView::new(
            expected.space_id().clone(),
            view(&[&right]).layer_heads().to_vec(),
            vec![MarkerId::parse("marker:concurrent").unwrap()],
            vec![],
            vec![],
        )
        .unwrap();
        let plan = plan_view(
            &graph,
            &current,
            2,
            &expected,
            &proposed,
            &mutation(&expected, &proposed, LayerMutationMode::Integrate),
        )
        .unwrap();
        assert_eq!(plan.view.layer_heads()[0].step_ids().len(), 2);
        assert_eq!(plan.view.marker_ids(), current.marker_ids());
        assert!(plan.layers[0].divergence_created);
    }
    #[test]
    fn integration_adds_a_head_beside_all_that_were_observed() {
        let root = step(1, &[]);
        let ours = step(2, &[&root]);
        let theirs = step(3, &[&root]);
        let later = step(4, &[&theirs]);
        let graph = [&root, &ours, &theirs, &later];
        let expected = view(&[&theirs]);
        let proposed = view(&[&ours, &theirs]);
        let integration = mutation(&expected, &proposed, LayerMutationMode::Integrate);
        let resulting = |current: &RepositoryView, generation| {
            plan_view(
                &graph,
                current,
                generation,
                &expected,
                &proposed,
                &integration,
            )
            .unwrap()
            .view
        };
        assert_eq!(resulting(&expected, 1), proposed);
        assert_eq!(resulting(&view(&[&later]), 2), view(&[&ours, &later]));
    }
    #[test]
    fn stale_advance_and_unrelated_integration_are_rejected() {
        let root = step(1, &[]);
        let next = step(2, &[&root]);
        let other = step(3, &[]);
        let graph = [&root, &next, &other];
        let current = view(&[&root]);
        let proposed = view(&[&next]);
        assert_eq!(
            plan_view(
                &graph,
                &current,
                2,
                &current,
                &proposed,
                &mutation(&current, &proposed, LayerMutationMode::Advance)
            )
            .err()
            .unwrap()
            .code,
            RejectionCode::ViewGenerationConflict
        );
        let invalid = view(&[&other]);
        assert!(
            plan_view(
                &graph,
                &current,
                1,
                &current,
                &invalid,
                &mutation(&current, &invalid, LayerMutationMode::Integrate)
            )
            .is_err()
        );
    }
    #[test]
    fn undeclared_mutations_and_non_antichains_are_rejected() {
        let root = step(1, &[]);
        let next = step(2, &[&root]);
        let graph = [&root, &next];
        let current = view(&[&root]);
        let proposed = view(&[&next]);
        let mut request = mutation(&current, &proposed, LayerMutationMode::Advance);
        request.layer_mutations.clear();
        assert!(plan_view(&graph, &current, 1, &current, &proposed, &request).is_err());
        let invalid = view(&[&root, &next]);
        assert!(
            plan_view(
                &graph,
                &current,
                1,
                &current,
                &invalid,
                &mutation(&current, &invalid, LayerMutationMode::Advance)
            )
            .is_err()
        );
    }
    #[test]
    fn already_integrated_proposal_is_a_noop() {
        let root = step(1, &[]);
        let next = step(2, &[&root]);
        let graph = [&root, &next];
        let expected = view(&[&root]);
        let current = view(&[&next]);
        let plan = plan_view(
            &graph,
            &current,
            2,
            &expected,
            &current,
            &mutation(&expected, &current, LayerMutationMode::Integrate),
        )
        .unwrap();
        assert_eq!(plan.outcome, ViewOutcome::NoOp);
        assert!(!plan.layers[0].divergence_created);
    }
}
