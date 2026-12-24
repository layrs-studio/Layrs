use super::dag::{Dag, DagId, distinct_parents};
use super::error::{GraphObjectKind, ScmGraphError};
use layrs_core::scm::{Operation, OperationId, OperationKind, SpaceId};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

/// What the graph knows about one Operation besides its edges.
#[derive(Debug, Clone)]
pub struct OperationData {
    space_id: SpaceId,
    kind: OperationKind,
}

/// A deterministic index of local Operations, partitioned by Space.
pub type OperationDag = Dag<OperationId, OperationData>;

type Incoming = BTreeMap<OperationId, (OperationData, BTreeSet<OperationId>)>;

impl DagId for OperationId {
    const KIND: GraphObjectKind = GraphObjectKind::Operation;

    fn missing(owner: &Self, referenced: &Self) -> ScmGraphError {
        ScmGraphError::MissingOperation {
            operation_id: owner.clone(),
            referenced_id: referenced.clone(),
        }
    }
}

impl OperationDag {
    /// Builds a complete, closed historical Operation DAG in deterministic
    /// topological order. Unlike repeated insertion, this constructor validates
    /// integration frontiers without cloning the growing graph for every node.
    pub fn from_history<'a>(
        operations: impl IntoIterator<Item = &'a Operation>,
    ) -> Result<Self, ScmGraphError> {
        let mut graph = Self::new();
        let incoming = graph.collect(operations)?;
        let mut order = graph.insert(incoming)?;
        graph.sort_by_integration(&mut order)?;
        let mut heads = BTreeMap::<SpaceId, BTreeSet<OperationId>>::new();
        for id in order {
            let node = graph.node(&id)?;
            let current = heads.entry(node.data.space_id.clone()).or_default();
            if node.data.kind == OperationKind::IntegrateOperations && node.parents != *current {
                return Err(ScmGraphError::IntegrationParentsMismatch {
                    operation_id: id,
                    expected: current.iter().cloned().collect(),
                    actual: node.parents.iter().cloned().collect(),
                });
            }
            for parent in &node.parents {
                current.remove(parent);
            }
            current.insert(id);
        }
        Ok(graph)
    }

    /// Reorders a topological order as the Spaces recorded it: an integration
    /// takes every head of its time, so whatever it does not descend from came
    /// after it.
    fn sort_by_integration(&self, order: &mut [OperationId]) -> Result<(), ScmGraphError> {
        let mut ranks = BTreeMap::<OperationId, usize>::new();
        for (rank, id) in order.iter().enumerate() {
            if self.node(id)?.data.kind != OperationKind::IntegrateOperations {
                continue;
            }
            let mut pending = vec![id.clone()];
            while let Some(id) = pending.pop() {
                if let Entry::Vacant(unranked) = ranks.entry(id) {
                    pending.extend(self.node(unranked.key())?.parents.iter().cloned());
                    unranked.insert(rank);
                }
            }
        }
        order.sort_by_key(|id| ranks.get(id).copied().unwrap_or(usize::MAX));
        Ok(())
    }

    /// Atomically inserts non-integration Operations. References may point
    /// forward within the batch. `IntegrateOperations` is always rejected and
    /// must use [`Self::insert_integration`].
    pub fn insert_batch<'a>(
        &mut self,
        operations: impl IntoIterator<Item = &'a Operation>,
    ) -> Result<(), ScmGraphError> {
        let incoming = self.collect(operations)?;
        if let Some((id, _)) = incoming
            .iter()
            .find(|(_, (data, _))| data.kind == OperationKind::IntegrateOperations)
        {
            return Err(ScmGraphError::IntegrationRequiresDedicatedAdmission(
                id.clone(),
            ));
        }
        self.insert(incoming).map(drop)
    }

    /// Atomically admits one integration against the caller's complete
    /// expected current head set. Validation and insertion happen under the
    /// same exclusive `&mut self` borrow and every failure leaves the DAG
    /// unchanged.
    pub fn insert_integration(
        &mut self,
        operation: &Operation,
        expected_heads: &[OperationId],
    ) -> Result<(), ScmGraphError> {
        if self.contains(operation.id()) {
            return Err(ScmGraphError::DuplicateOperation(operation.id().clone()));
        }
        self.validate_integration_parents(operation, expected_heads)?;
        let incoming = self.collect([operation])?;
        self.insert(incoming).map(drop)
    }

    fn collect<'a>(
        &self,
        operations: impl IntoIterator<Item = &'a Operation>,
    ) -> Result<Incoming, ScmGraphError> {
        let mut incoming = Incoming::new();
        for operation in operations {
            let id = operation.id().clone();
            if self.contains(&id) || incoming.contains_key(&id) {
                return Err(ScmGraphError::DuplicateOperation(id));
            }
            let data = OperationData {
                space_id: operation.space_id().clone(),
                kind: operation.kind(),
            };
            match distinct_parents(operation.parent_operation_ids()) {
                Ok(parents) => incoming.insert(id, (data, parents)),
                Err(parent_id) => {
                    return Err(ScmGraphError::DuplicateOperationParent {
                        operation_id: id,
                        parent_id,
                    });
                }
            };
        }
        Ok(incoming)
    }

    fn insert(&mut self, incoming: Incoming) -> Result<Vec<OperationId>, ScmGraphError> {
        for (id, (data, parents)) in &incoming {
            validate_parent_count(id, data, parents)?;
            for parent in parents {
                if parent == id {
                    return Err(ScmGraphError::SelfParent {
                        kind: GraphObjectKind::Operation,
                        id: id.to_string(),
                    });
                }
                let known = self.nodes.get(parent).map(|node| &node.data);
                let parent_space = known
                    .or_else(|| incoming.get(parent).map(|(data, _)| data))
                    .map(|data| &data.space_id)
                    .ok_or_else(|| OperationId::missing(id, parent))?;
                if parent_space != &data.space_id {
                    return Err(ScmGraphError::OperationSpaceMismatch {
                        operation_id: id.clone(),
                        parent_id: parent.clone(),
                        operation_space: data.space_id.clone(),
                        parent_space: parent_space.clone(),
                    });
                }
            }
        }
        self.validate_single_initialization(&incoming)?;
        self.attach(incoming)
    }

    pub fn heads_in_space(&self, space_id: &SpaceId) -> Vec<OperationId> {
        self.nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.data.space_id == *space_id && node.children.is_empty()).then_some(id.clone())
            })
            .collect()
    }

    /// Validates the compare-and-swap precondition for an integration. The
    /// caller's expected set must equal the complete current Space head set,
    /// and the Operation parents must equal that expected set exactly.
    pub fn validate_integration_parents(
        &self,
        operation: &Operation,
        expected_heads: &[OperationId],
    ) -> Result<(), ScmGraphError> {
        if operation.kind() != OperationKind::IntegrateOperations {
            return Err(ScmGraphError::NotIntegrationOperation(
                operation.id().clone(),
            ));
        }
        let mut expected = BTreeSet::new();
        for id in expected_heads {
            if !expected.insert(id.clone()) {
                return Err(ScmGraphError::DuplicateIntegrationParent(id.clone()));
            }
            let node = self
                .nodes
                .get(id)
                .ok_or_else(|| OperationId::missing(operation.id(), id))?;
            if node.data.space_id != *operation.space_id() {
                return Err(ScmGraphError::IntegrationParentSpaceMismatch {
                    operation_id: operation.id().clone(),
                    parent_id: id.clone(),
                });
            }
        }
        let expected: Vec<_> = expected.into_iter().collect();
        let current = self.heads_in_space(operation.space_id());
        if expected != current {
            return Err(ScmGraphError::IntegrationParentsMismatch {
                operation_id: operation.id().clone(),
                expected: current,
                actual: expected,
            });
        }
        let actual: Vec<_> = operation.parent_operation_ids().to_vec();
        if actual != expected {
            return Err(ScmGraphError::IntegrationParentsMismatch {
                operation_id: operation.id().clone(),
                expected,
                actual,
            });
        }
        if actual.len() < 2 {
            return Err(ScmGraphError::IntegrationRequiresMultipleParents(
                operation.id().clone(),
            ));
        }
        Ok(())
    }

    fn validate_single_initialization(&self, incoming: &Incoming) -> Result<(), ScmGraphError> {
        let mut initializers = BTreeMap::<&SpaceId, &OperationId>::new();
        for (id, node) in &self.nodes {
            if node.data.kind == OperationKind::Initialize {
                initializers.insert(&node.data.space_id, id);
            }
        }
        for (id, (data, _)) in incoming {
            if data.kind == OperationKind::Initialize {
                if let Some(first) = initializers.insert(&data.space_id, id) {
                    return Err(ScmGraphError::DuplicateSpaceInitialization {
                        space_id: data.space_id.clone(),
                        first: first.clone(),
                        duplicate: id.clone(),
                    });
                }
            }
        }
        Ok(())
    }
}

fn validate_parent_count(
    id: &OperationId,
    data: &OperationData,
    parents: &BTreeSet<OperationId>,
) -> Result<(), ScmGraphError> {
    if data.kind == OperationKind::Initialize {
        if !parents.is_empty() {
            return Err(ScmGraphError::InvalidInitializeParents(id.clone()));
        }
    } else if parents.is_empty() {
        return Err(ScmGraphError::OperationRequiresParent(id.clone()));
    }
    if data.kind == OperationKind::IntegrateOperations && parents.len() < 2 {
        return Err(ScmGraphError::IntegrationRequiresMultipleParents(
            id.clone(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{Metadata, RepositoryViewId, Timestamp};

    fn oid(seed: u64) -> String {
        format!("blake3:{seed:064x}")
    }

    fn space(name: &str) -> SpaceId {
        SpaceId::parse(format!("space:{name}")).unwrap()
    }

    fn operation(
        name: &str,
        space_id: &SpaceId,
        parents: &[&Operation],
        kind: OperationKind,
        seed: u64,
    ) -> Operation {
        Operation::new(
            OperationId::parse(format!("operation:{name}")).unwrap(),
            space_id.clone(),
            parents.iter().map(|parent| parent.id().clone()).collect(),
            RepositoryViewId::parse(oid(seed)).unwrap(),
            kind,
            name,
            vec![],
            None,
            None,
            Timestamp::parse("2026-07-19T00:00:00Z").unwrap(),
            Metadata::empty(),
        )
        .unwrap()
    }

    fn inserted<'a>(
        operations: impl IntoIterator<Item = &'a Operation>,
    ) -> Result<OperationDag, ScmGraphError> {
        let mut graph = OperationDag::new();
        graph.insert_batch(operations)?;
        Ok(graph)
    }

    fn fork() -> (SpaceId, Operation, Operation, Operation) {
        let target_space = space("test");
        let root = operation("init", &target_space, &[], OperationKind::Initialize, 1);
        let left = operation(
            "left",
            &target_space,
            &[&root],
            OperationKind::CaptureWorktree,
            2,
        );
        let right = operation(
            "right",
            &target_space,
            &[&root],
            OperationKind::SwitchLayer,
            3,
        );
        (target_space, root, left, right)
    }

    #[test]
    fn initialization_and_integration_parent_counts_are_enforced() {
        let (target_space, root, left, _) = fork();
        let malformed_init = operation(
            "bad-init",
            &target_space,
            &[&root],
            OperationKind::Initialize,
            5,
        );
        assert!(matches!(
            inserted([&root, &malformed_init]),
            Err(ScmGraphError::InvalidInitializeParents(_))
        ));
        let malformed_integration = operation(
            "bad-integration",
            &target_space,
            &[&left],
            OperationKind::IntegrateOperations,
            6,
        );
        let mut graph = inserted([&root, &left]).unwrap();
        assert!(matches!(
            graph.insert_integration(&malformed_integration, &[left.id().clone()]),
            Err(ScmGraphError::IntegrationRequiresMultipleParents(_))
        ));
        assert!(!graph.contains(malformed_integration.id()));
    }

    #[test]
    fn operation_cycles_are_rejected_with_a_deterministic_witness() {
        let target_space = space("cycle");
        let first_id = OperationId::parse("operation:cycle-a").unwrap();
        let second_id = OperationId::parse("operation:cycle-b").unwrap();
        let make = |id: OperationId, parent: OperationId, seed: u64| {
            Operation::new(
                id,
                target_space.clone(),
                vec![parent],
                RepositoryViewId::parse(oid(seed)).unwrap(),
                OperationKind::Undo,
                "cycle",
                vec![],
                None,
                None,
                Timestamp::parse("2026-07-19T00:00:00Z").unwrap(),
                Metadata::empty(),
            )
            .unwrap()
        };
        let first = make(first_id.clone(), second_id.clone(), 20);
        let second = make(second_id, first_id.clone(), 21);
        assert_eq!(
            inserted([&second, &first]).unwrap_err(),
            ScmGraphError::Cycle {
                kind: GraphObjectKind::Operation,
                id: first_id.to_string(),
            }
        );
    }

    #[test]
    fn historical_constructor_handles_a_long_chain_in_one_deterministic_build() {
        let target_space = space("history-chain");
        let mut operations = Vec::with_capacity(5_000);
        let mut parent = None;
        for index in 0_u64..5_000 {
            let id = OperationId::parse(format!("operation:history-{index:05}")).unwrap();
            let value = Operation::new(
                id.clone(),
                target_space.clone(),
                parent.iter().cloned().collect(),
                RepositoryViewId::parse(oid(index + 100)).unwrap(),
                if parent.is_none() {
                    OperationKind::Initialize
                } else {
                    OperationKind::CaptureWorktree
                },
                "history",
                vec![],
                None,
                None,
                Timestamp::parse("2026-07-19T00:00:00Z").unwrap(),
                Metadata::empty(),
            )
            .unwrap();
            parent = Some(id);
            operations.push(value);
        }
        let graph = OperationDag::from_history(operations.iter().rev()).unwrap();
        assert_eq!(graph.topological().unwrap().len(), operations.len());
        assert_eq!(
            graph.heads_in_space(&target_space),
            parent.into_iter().collect::<Vec<_>>()
        );
    }
}
