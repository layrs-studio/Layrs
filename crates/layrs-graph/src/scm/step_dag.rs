use super::dag::{Dag, DagId, distinct_parents};
use super::error::{GraphObjectKind, ScmGraphError};
use layrs_core::scm::{Step, StepId};
use std::collections::{BTreeMap, BTreeSet};

/// An in-memory, deterministic index of the immutable Step DAG.
pub type StepDag = Dag<StepId, ()>;

impl DagId for StepId {
    const KIND: GraphObjectKind = GraphObjectKind::Step;

    fn missing(owner: &Self, referenced: &Self) -> ScmGraphError {
        ScmGraphError::MissingStep {
            step_id: owner.clone(),
            referenced_id: referenced.clone(),
        }
    }
}

impl StepDag {
    pub fn from_steps<'a>(
        steps: impl IntoIterator<Item = &'a Step>,
    ) -> Result<Self, ScmGraphError> {
        let mut graph = Self::new();
        graph.insert_batch(steps)?;
        Ok(graph)
    }

    /// Atomically inserts a batch. Parent references may point forward within
    /// the batch, but every parent must exist in the resulting graph.
    pub fn insert_batch<'a>(
        &mut self,
        steps: impl IntoIterator<Item = &'a Step>,
    ) -> Result<(), ScmGraphError> {
        let mut incoming = BTreeMap::new();
        for step in steps {
            let id = step.id().clone();
            if self.contains(&id) || incoming.contains_key(&id) {
                return Err(ScmGraphError::DuplicateStep(id));
            }
            match distinct_parents(step.parent_step_ids()) {
                Ok(parents) => incoming.insert(id, ((), parents)),
                Err(parent_id) => {
                    return Err(ScmGraphError::DuplicateStepParent {
                        step_id: id,
                        parent_id,
                    });
                }
            };
        }

        for (id, ((), parents)) in &incoming {
            for parent in parents {
                if parent == id {
                    return Err(ScmGraphError::SelfParent {
                        kind: GraphObjectKind::Step,
                        id: id.to_string(),
                    });
                }
                if !self.contains(parent) && !incoming.contains_key(parent) {
                    return Err(StepId::missing(id, parent));
                }
            }
        }
        self.attach(incoming).map(drop)
    }

    /// Computes all maximal common ancestors of the supplied heads.
    pub fn merge_bases(&self, heads: &[StepId]) -> Result<Vec<StepId>, ScmGraphError> {
        let heads = self.checked_heads(heads)?;
        let Some(first) = heads.first() else {
            return Ok(Vec::new());
        };

        let mut common = self.ancestors_including(first)?;
        for head in heads.iter().skip(1) {
            let ancestors = self.ancestors_including(head)?;
            common.retain(|candidate| ancestors.contains(candidate));
        }
        // The ancestors of a common ancestor are common too: a maximal one is
        // the parent of no other.
        let mut maximal = common.clone();
        for step in &common {
            for parent in &self.node(step)?.parents {
                maximal.remove(parent);
            }
        }
        Ok(maximal.into_iter().collect())
    }

    /// Sorts known heads and rejects duplicates.
    pub(super) fn checked_heads(&self, heads: &[StepId]) -> Result<Vec<StepId>, ScmGraphError> {
        let mut sorted = BTreeSet::new();
        for head in heads {
            self.node(head)?;
            if !sorted.insert(head.clone()) {
                return Err(ScmGraphError::DuplicateHead(head.clone()));
            }
        }
        Ok(sorted.into_iter().collect())
    }

    /// Keeps, in order, the Steps that are no ancestor of another one.
    pub(super) fn maximal(&self, steps: &[StepId]) -> Result<Vec<StepId>, ScmGraphError> {
        let mut maximal = Vec::new();
        for candidate in steps {
            let mut dominated = false;
            for other in steps {
                if candidate != other && self.is_ancestor(candidate, other)? {
                    dominated = true;
                    break;
                }
            }
            if !dominated {
                maximal.push(candidate.clone());
            }
        }
        Ok(maximal)
    }

    fn ancestors_including(&self, id: &StepId) -> Result<BTreeSet<StepId>, ScmGraphError> {
        let mut result: BTreeSet<_> = self.ancestors(id)?.into_iter().collect();
        result.insert(id.clone());
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::super::dag::Node;
    use super::*;
    use layrs_core::scm::TreeId;

    fn oid(seed: u64) -> String {
        format!("blake3:{seed:064x}")
    }

    fn tree(seed: u64) -> TreeId {
        TreeId::parse(oid(seed)).unwrap()
    }

    fn step(parents: &[&Step], seed: u64) -> Step {
        Step::new(
            parents.iter().map(|parent| parent.id().clone()).collect(),
            tree(seed),
        )
        .unwrap()
    }

    #[test]
    fn diamond_supports_forward_refs_and_deterministic_traversal() {
        let root = step(&[], 1);
        let left = step(&[&root], 2);
        let right = step(&[&root], 3);
        let tip = step(&[&left, &right], 4);
        let graph = StepDag::from_steps([&tip, &right, &root, &left]).unwrap();

        assert_eq!(graph.parents(tip.id()).unwrap().len(), 2);
        assert!(graph.is_ancestor(root.id(), tip.id()).unwrap());
        assert!(!graph.is_ancestor(root.id(), root.id()).unwrap());
        assert!(graph.is_ancestor_or_equal(root.id(), root.id()).unwrap());
        let topo = graph.topological().unwrap();
        let root_position = topo.iter().position(|id| id == root.id()).unwrap();
        let tip_position = topo.iter().position(|id| id == tip.id()).unwrap();
        assert!(root_position < tip_position);
        assert_eq!(
            graph
                .merge_bases(&[left.id().clone(), right.id().clone()])
                .unwrap(),
            vec![root.id().clone()]
        );
    }

    #[test]
    fn deep_history_uses_iterative_algorithms() {
        let mut steps = vec![step(&[], 0)];
        for seed in 1..4096 {
            let next = step(&[steps.last().unwrap()], seed);
            steps.push(next);
        }
        let references: Vec<_> = steps.iter().collect();
        let graph = StepDag::from_steps(references).unwrap();
        assert_eq!(
            graph.ancestors(steps.last().unwrap().id()).unwrap().len(),
            4095
        );
        assert_eq!(graph.topological().unwrap().len(), 4096);
    }

    #[test]
    fn criss_cross_returns_all_maximal_common_ancestors() {
        let root = step(&[], 1);
        let left_base = step(&[&root], 2);
        let right_base = step(&[&root], 3);
        let left_tip = step(&[&left_base, &right_base], 4);
        let right_tip = step(&[&left_base, &right_base], 5);
        let graph =
            StepDag::from_steps([&right_tip, &left_base, &root, &left_tip, &right_base]).unwrap();
        let expected: Vec<_> = BTreeSet::from([left_base.id().clone(), right_base.id().clone()])
            .into_iter()
            .collect();
        assert_eq!(
            graph
                .merge_bases(&[left_tip.id().clone(), right_tip.id().clone()])
                .unwrap(),
            expected
        );
        assert_eq!(
            graph
                .merge_bases(&[
                    left_tip.id().clone(),
                    right_tip.id().clone(),
                    left_base.id().clone(),
                ])
                .unwrap(),
            vec![left_base.id().clone()]
        );
    }

    #[test]
    fn corrupted_cycle_is_rejected_without_public_bypass() {
        let first = StepId::parse(oid(1)).unwrap();
        let second = StepId::parse(oid(2)).unwrap();
        let mut graph = StepDag::new();
        graph.nodes.insert(
            first.clone(),
            Node {
                data: (),
                parents: BTreeSet::from([second.clone()]),
                children: BTreeSet::from([second.clone()]),
            },
        );
        graph.nodes.insert(
            second.clone(),
            Node {
                data: (),
                parents: BTreeSet::from([first.clone()]),
                children: BTreeSet::from([first]),
            },
        );
        assert!(matches!(
            graph.topological(),
            Err(ScmGraphError::Cycle {
                kind: GraphObjectKind::Step,
                ..
            })
        ));
    }
}
