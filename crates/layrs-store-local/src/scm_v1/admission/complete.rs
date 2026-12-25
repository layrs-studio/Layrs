//! The whole history a batch rests on, loaded and checked again.
use super::*;

/// The Steps and Operations behind a batch, all of them.
pub(super) struct CompleteHistory {
    pub(super) steps: StepDag,
    /// Their positions in a topological order, parents first.
    pub(super) step_ranks: BTreeMap<StepId, usize>,
    /// The durable Operations below the current heads of their Spaces.
    pub(super) published: OperationDag,
    /// The Steps below each Step asked about.
    pub(super) ancestors: Mutex<BTreeMap<StepId, BTreeSet<StepId>>>,
    /// The Steps each observed Operation results in.
    pub(super) results: Mutex<BTreeMap<OperationId, BTreeSet<StepId>>>,
}

impl CompleteHistory {
    pub(super) fn load(
        reader: &dyn ScmReader,
        batch: &WriteBatch,
        durable_heads: &BTreeMap<SpaceId, Vec<OperationId>>,
    ) -> Result<Self> {
        let steps = load_step_closure(reader, batch)?;
        // Its structure is checked on every durable ancestor and new Operation,
        // published or passive. What may be published is another question,
        // asked of the Operations below the current heads only: an imported
        // branch is not a head, and a passive Operation may follow the one this
        // batch publishes.
        let operations = load_operation_closure(reader, batch, durable_heads)?;
        let published = load_durable_frontier_closure(reader, durable_heads)?;
        let steps = StepDag::from_steps(steps.values()).map_err(graph_corruption)?;
        let order = steps.topological().map_err(graph_corruption)?;
        let published = OperationDag::from_history(published.values()).map_err(graph_corruption)?;
        validate_operations(reader, &operations)?;
        Ok(Self {
            steps,
            step_ranks: (0..).zip(order).map(|(rank, id)| (id, rank)).collect(),
            published,
            ancestors: Mutex::default(),
            results: Mutex::default(),
        })
    }

    /// The heads of its Space once `operation` is published over the durable
    /// `heads`, or why it cannot be.
    pub(super) fn publish(
        &self,
        operation: &Operation,
        heads: &[OperationId],
    ) -> std::result::Result<Vec<OperationId>, String> {
        let mut candidate = self.published.clone();
        let inserted = match operation.kind() {
            OperationKind::IntegrateOperations => candidate.insert_integration(operation, heads),
            _ => candidate.insert_batch([operation]),
        };
        inserted.map_err(|error| error.to_string())?;
        Ok(candidate.heads_in_space(operation.space_id()))
    }
}

/// The complete resolver's bounds on the history it loads. Debug builds lower
/// them with `LAYRS_TEST_HISTORY_LIMIT`, so tests reach histories beyond them
/// (where only the bounded resolver can admit) in a few dozen Steps.
fn history_limit(bound: usize) -> usize {
    // Read once per process.
    #[cfg(debug_assertions)]
    {
        static LIMIT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
        if let Some(limit) = *LIMIT.get_or_init(|| {
            std::env::var("LAYRS_TEST_HISTORY_LIMIT")
                .ok()
                .and_then(|value| value.parse().ok())
        }) {
            return limit;
        }
    }
    bound
}

fn history_nodes() -> usize {
    history_limit(MAX_GRAPH_NODES)
}

fn history_edges() -> usize {
    history_limit(MAX_GRAPH_EDGES)
}

fn load_step_closure(reader: &dyn ScmReader, batch: &WriteBatch) -> Result<BTreeMap<StepId, Step>> {
    let mut steps: BTreeMap<_, _> = batch
        .canonical_objects()
        .iter()
        .filter_map(|object| match object {
            CanonicalObject::Step(value) => Some((value.id().clone(), value.clone())),
            _ => None,
        })
        .collect();
    let mut referenced = BTreeSet::new();
    for object in batch.canonical_objects() {
        if let CanonicalObject::Product(product) = object {
            referenced.extend(product.envelope().dependencies().0.iter().cloned());
        }
    }
    for view in batch
        .canonical_objects()
        .iter()
        .filter_map(|object| match object {
            CanonicalObject::RepositoryView(view) => Some(view),
            _ => None,
        })
    {
        for id in view
            .layer_heads()
            .iter()
            .flat_map(|heads| heads.step_ids().iter())
            .chain(
                view.worktrees()
                    .iter()
                    .filter_map(|state| state.base_step_id()),
            )
        {
            referenced.insert(id.clone());
            require_budget("referenced Steps", referenced.len(), history_nodes())?;
        }
    }
    for id in referenced {
        if let std::collections::btree_map::Entry::Vacant(entry) = steps.entry(id.clone()) {
            let value = reader.get_step(&id)?.ok_or_else(|| StoreError::NotFound {
                kind: "Step reference",
                id: id.to_string(),
            })?;
            entry.insert(value);
        }
    }
    require_budget("Step graph nodes", steps.len(), history_nodes())?;
    let mut edge_count: usize = steps
        .values()
        .map(|value| value.parent_step_ids().len())
        .sum();
    require_budget("Step graph edges", edge_count, history_edges())?;
    let mut pending: Vec<_> = steps.values().cloned().collect();
    while let Some(step) = pending.pop() {
        for parent in step.parent_step_ids() {
            if steps.contains_key(parent) {
                continue;
            }
            let value = reader
                .get_step(parent)?
                .ok_or_else(|| StoreError::NotFound {
                    kind: "Step parent",
                    id: parent.to_string(),
                })?;
            require_budget("Step graph nodes", steps.len() + 1, history_nodes())?;
            edge_count = edge_count
                .checked_add(value.parent_step_ids().len())
                .ok_or(StoreError::AdmissionBudgetExceeded {
                    resource: "Step graph edges",
                    limit: history_edges(),
                })?;
            require_budget("Step graph edges", edge_count, history_edges())?;
            pending.push(value.clone());
            steps.insert(parent.clone(), value);
        }
    }
    Ok(steps)
}

fn load_operation_closure(
    reader: &dyn ScmReader,
    batch: &WriteBatch,
    durable_heads: &BTreeMap<SpaceId, Vec<OperationId>>,
) -> Result<BTreeMap<OperationId, Operation>> {
    let mut operations: BTreeMap<_, _> = batch
        .entity_records()
        .iter()
        .filter_map(|record| match record {
            EntityRecord::Operation(value) => Some((value.id().clone(), value.clone())),
            _ => None,
        })
        .collect();
    for id in durable_heads.values().flatten() {
        if operations.contains_key(id) {
            continue;
        }
        let value = reader
            .get_operation(id)?
            .ok_or_else(|| StoreError::Corruption {
                message: format!("durable Operation head {id} is missing"),
            })?;
        operations.insert(id.clone(), value);
    }
    load_ancestors(
        reader,
        &mut operations,
        ["Operation graph nodes", "Operation graph edges"],
        |_, parent| StoreError::NotFound {
            kind: "Operation parent",
            id: parent.to_string(),
        },
    )?;
    Ok(operations)
}

/// Adds the ancestors of `operations` they lack, within the bounds on history:
/// `resources` names its nodes and edges, `missing` is the error of a parent
/// that is not there.
fn load_ancestors(
    reader: &dyn ScmReader,
    operations: &mut BTreeMap<OperationId, Operation>,
    [nodes, edges]: [&'static str; 2],
    missing: impl Fn(&Operation, &OperationId) -> StoreError,
) -> Result<()> {
    require_budget(nodes, operations.len(), history_nodes())?;
    let parents_of = |operation: &Operation| operation.parent_operation_ids().len();
    let mut edge_count = operations.values().map(parents_of).sum::<usize>();
    require_budget(edges, edge_count, history_edges())?;
    let mut pending: Vec<_> = operations.values().cloned().collect();
    while let Some(operation) = pending.pop() {
        for parent in operation.parent_operation_ids() {
            if operations.contains_key(parent) {
                continue;
            }
            let value = reader
                .get_operation(parent)?
                .ok_or_else(|| missing(&operation, parent))?;
            require_budget(nodes, operations.len() + 1, history_nodes())?;
            edge_count = edge_count.saturating_add(parents_of(&value));
            require_budget(edges, edge_count, history_edges())?;
            pending.push(value.clone());
            operations.insert(parent.clone(), value);
        }
    }
    Ok(())
}

/// Loads exactly the durable ancestry rooted at the persisted current heads.
/// Batch entities are intentionally invisible here: a durable Operation that
/// is referenced only by an imported historical branch is not a current head
/// and must never enter publication-frontier calculation.
fn load_durable_frontier_closure(
    reader: &dyn ScmReader,
    durable_heads: &BTreeMap<SpaceId, Vec<OperationId>>,
) -> Result<BTreeMap<OperationId, Operation>> {
    let mut operations = BTreeMap::new();
    for (space_id, heads) in durable_heads {
        for id in heads {
            let operation = reader
                .get_operation(id)?
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("durable Operation head {id} is missing"),
                })?;
            if operation.space_id() != space_id {
                return Err(StoreError::Corruption {
                    message: format!(
                        "durable Operation head {id} belongs to {}, not {space_id}",
                        operation.space_id()
                    ),
                });
            }
            operations.insert(id.clone(), operation);
        }
    }
    load_ancestors(
        reader,
        &mut operations,
        [
            "durable frontier Operation graph nodes",
            "durable frontier Operation graph edges",
        ],
        |operation, parent| StoreError::Corruption {
            message: format!(
                "durable Operation {} has missing parent {parent}",
                operation.id()
            ),
        },
    )?;
    Ok(operations)
}
