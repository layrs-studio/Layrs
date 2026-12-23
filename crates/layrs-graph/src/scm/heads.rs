use super::{ScmGraphError, StepDag};
use layrs_core::scm::{RepositoryView, StepId};
use std::collections::BTreeSet;

/// A sorted, duplicate-free Step antichain.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NormalizedHeads {
    heads: Vec<StepId>,
}

impl NormalizedHeads {
    pub fn as_slice(&self) -> &[StepId] {
        &self.heads
    }

    pub fn into_vec(self) -> Vec<StepId> {
        self.heads
    }
}

/// Validates that `heads` is a duplicate-free antichain of known Steps.
pub fn validate_heads(graph: &StepDag, heads: &[StepId]) -> Result<(), ScmGraphError> {
    let sorted = graph.checked_heads(heads)?;
    for (index, first) in sorted.iter().enumerate() {
        for second in sorted.iter().skip(index + 1) {
            if graph.is_ancestor(first, second)? {
                return Err(ScmGraphError::LayerHeadsNotAntichain {
                    ancestor: first.clone(),
                    descendant: second.clone(),
                });
            }
            if graph.is_ancestor(second, first)? {
                return Err(ScmGraphError::LayerHeadsNotAntichain {
                    ancestor: second.clone(),
                    descendant: first.clone(),
                });
            }
        }
    }
    Ok(())
}

/// Removes only redundant ancestor heads. Divergent heads are preserved.
pub fn normalize_heads(
    graph: &StepDag,
    heads: &[StepId],
) -> Result<NormalizedHeads, ScmGraphError> {
    let heads = graph.maximal(&graph.checked_heads(heads)?)?;
    Ok(NormalizedHeads { heads })
}

/// Validates each Layer head set in a RepositoryView against the Step DAG.
pub fn validate_repository_view(
    graph: &StepDag,
    view: &RepositoryView,
) -> Result<(), ScmGraphError> {
    let mut layers = BTreeSet::new();
    for head_set in view.layer_heads() {
        if !layers.insert(head_set.layer_id().clone()) {
            return Err(ScmGraphError::DuplicateLayerHeadSet(
                head_set.layer_id().clone(),
            ));
        }
        validate_heads(graph, head_set.step_ids())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{Step, TreeId};

    fn oid(seed: u64) -> String {
        format!("blake3:{seed:064x}")
    }

    fn step(parents: &[&Step], seed: u64) -> Step {
        Step::new(
            parents.iter().map(|parent| parent.id().clone()).collect(),
            TreeId::parse(oid(seed)).unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn duplicate_missing_and_non_antichain_heads_are_rejected() {
        let root = step(&[], 1);
        let child = step(&[&root], 2);
        let graph = StepDag::from_steps([&root, &child]).unwrap();
        assert!(matches!(
            validate_heads(&graph, &[root.id().clone(), root.id().clone()]),
            Err(ScmGraphError::DuplicateHead(_))
        ));
        let missing = StepId::parse(oid(99)).unwrap();
        assert!(matches!(
            validate_heads(&graph, &[missing]),
            Err(ScmGraphError::MissingStep { .. })
        ));
        assert!(matches!(
            validate_heads(&graph, &[root.id().clone(), child.id().clone()]),
            Err(ScmGraphError::LayerHeadsNotAntichain { .. })
        ));
    }
}
