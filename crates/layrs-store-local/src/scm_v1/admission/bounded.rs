//! Admission that reads no history: what the batch carries and the durable
//! records it names directly.
//!
//! Durably validated history is closed by induction: its Steps and Operations
//! are acyclic, their parents exist in their Space, and a durable record never
//! names one this batch introduces. So the batch's new Steps and Operations are
//! checked against their direct parents only, a cycle can only lie among them,
//! and the publication frontier moves algebraically: `H' = (H - parents(o)) ∪
//! {o}`, or `H' = {o}` for an integration of exactly `H`. Ancestry is asked
//! only where a rule needs it, by walking parents from the descendant (the
//! durable frontier's membership is walked once, from the heads, and
//! remembered), and a merge's history only up to its base. The complete
//! resolver stays for a Store with an unreadable pack.
use super::*;
use std::collections::VecDeque;
use std::sync::Arc;

/// What a batch adds to history; the rest is read where a rule asks for it.
pub(super) struct BoundedHistory {
    /// The batch's Steps that are not durable yet.
    pub(super) steps: BTreeMap<StepId, Step>,
    /// Their positions in a topological order, parents first.
    pub(super) step_ranks: HashMap<StepId, usize>,
    pub(super) frontier: LazyFrontier,
    /// Per new Step asked about, what it rests on.
    pub(super) below: Mutex<HashMap<StepId, Arc<Below>>>,
    /// Per resulting View, the new Steps its heads reach.
    pub(super) new_results: Mutex<HashMap<RepositoryViewId, Arc<HashSet<StepId>>>>,
    /// Per resulting View, the walk down from its heads.
    pub(super) results: Mutex<HashMap<RepositoryViewId, ResultWalk>>,
}

/// What a new Step rests on.
pub(super) struct Below {
    /// The new Steps below it.
    pub(super) new: HashSet<StepId>,
    /// The durable parents of these and of the Step itself.
    pub(super) durable: Vec<StepId>,
}

/// A walk down from the heads of a View, resumed where the last question left
/// it.
pub(super) struct ResultWalk {
    pub(super) reached: HashSet<StepId>,
    pub(super) pending: Vec<StepId>,
}

impl BoundedHistory {
    pub(super) fn read(
        reader: &dyn ScmReader,
        batch: &WriteBatch,
        new_operations: &BTreeMap<OperationId, Operation>,
        durable_heads: &BTreeMap<SpaceId, Vec<OperationId>>,
    ) -> Result<Self> {
        let (steps, step_ranks) = new_batch_steps(reader, batch)?;
        validate_operations(reader, new_operations)?;
        Ok(Self {
            steps,
            step_ranks,
            frontier: LazyFrontier::new(durable_heads.clone()),
            below: Mutex::default(),
            new_results: Mutex::default(),
            results: Mutex::default(),
        })
    }
}

/// The batch's Steps that are not durable yet, and their positions in an order
/// that puts parents first. Each has no duplicate or self parent, and every
/// parent in the batch or durable; none lies on a cycle.
fn new_batch_steps(
    reader: &dyn ScmReader,
    batch: &WriteBatch,
) -> Result<(BTreeMap<StepId, Step>, HashMap<StepId, usize>)> {
    let carried: BTreeMap<_, _> = batch
        .canonical_objects()
        .iter()
        .filter_map(|object| match object {
            CanonicalObject::Step(value) => Some((value.id().clone(), value)),
            _ => None,
        })
        .collect();
    let mut new_steps = BTreeMap::new();
    for (id, step) in &carried {
        match reader.get_step(id) {
            Ok(Some(_)) => continue,
            // The carried Step replaces a copy that does not read.
            Ok(None) | Err(StoreError::Corruption { .. }) => {}
            Err(error) => return Err(error),
        }
        let mut seen = BTreeSet::new();
        for parent in step.parent_step_ids() {
            if !seen.insert(parent) {
                return Err(graph_corruption(format!(
                    "Step {id} has duplicate parent {parent}"
                )));
            }
            if parent == id {
                return Err(graph_corruption(format!("Step {id} is its own parent")));
            }
            if !carried.contains_key(parent) && reader.get_step(parent)?.is_none() {
                return Err(StoreError::NotFound {
                    kind: "Step parent",
                    id: parent.to_string(),
                });
            }
        }
        new_steps.insert(id.clone(), (*step).clone());
    }
    let parents = new_steps.iter().map(|(id, step)| {
        let parents = step.parent_step_ids().iter();
        (
            id,
            parents.filter(|id| new_steps.contains_key(id)).collect(),
        )
    });
    let order = parents_first(parents.collect())
        .ok_or_else(|| graph_corruption("new Steps form a cycle"))?;
    let ranks = order.into_iter().cloned().zip(0..).collect();
    Ok((new_steps, ranks))
}

/// The durable publication frontier of each Space, answered without loading
/// its history: its heads, and the Operations proven reachable from them,
/// found by one remembered walk from the heads.
pub(super) struct LazyFrontier {
    heads: BTreeMap<SpaceId, Vec<OperationId>>,
    walks: Mutex<HashMap<SpaceId, FrontierWalk>>,
}

struct FrontierWalk {
    reached: HashSet<OperationId>,
    pending: VecDeque<OperationId>,
}

impl LazyFrontier {
    pub(super) fn new(heads: BTreeMap<SpaceId, Vec<OperationId>>) -> Self {
        Self {
            heads,
            walks: Mutex::new(HashMap::new()),
        }
    }

    /// Whether the durable `operation` is a head of its Space or one of
    /// their ancestors.
    /// Breadth first from the heads: recent Operations are found first.
    pub(super) fn retains(&self, reader: &dyn ScmReader, operation: &Operation) -> Result<bool> {
        let space = operation.space_id();
        let mut walks = self.walks.lock().map_err(|_| poisoned_frontier())?;
        let walk = walks.entry(space.clone()).or_insert_with(|| FrontierWalk {
            reached: HashSet::new(),
            pending: self
                .heads
                .get(space)
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
        });
        loop {
            if walk.reached.contains(operation.id()) {
                return Ok(true);
            }
            let Some(next) = walk.pending.pop_front() else {
                return Ok(false);
            };
            if !walk.reached.insert(next.clone()) {
                continue;
            }
            let value = reader
                .get_operation(&next)?
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("durable frontier Operation {next} is missing"),
                })?;
            if value.space_id() != space {
                return Err(StoreError::Corruption {
                    message: format!("durable frontier Operation {next} belongs to another Space"),
                });
            }
            for parent in value.parent_operation_ids() {
                if !walk.reached.contains(parent) {
                    walk.pending.push_back(parent.clone());
                }
            }
        }
    }

    /// Whether `ancestor` is `descendant` or one of its durable ancestors.
    pub(super) fn is_ancestor_or_equal(
        &self,
        reader: &dyn ScmReader,
        ancestor: &OperationId,
        descendant: &OperationId,
    ) -> Result<bool> {
        if ancestor == descendant {
            return Ok(reader.get_operation(descendant)?.is_some());
        }
        let mut seen = HashSet::new();
        let mut pending = VecDeque::from([descendant.clone()]);
        while let Some(id) = pending.pop_front() {
            let Some(value) = reader.get_operation(&id)? else {
                // Retained Operations are durable: one missing is damage, not a
                // refusal.
                return Err(StoreError::Corruption {
                    message: format!("durable Operation {id} is missing"),
                });
            };
            for parent in value.parent_operation_ids() {
                if parent == ancestor {
                    return Ok(true);
                }
                if seen.insert(parent.clone()) {
                    pending.push_back(parent.clone());
                }
            }
        }
        Ok(false)
    }

    /// The Space's heads once the new `operation` is published over the
    /// complete durable `heads`, or why it cannot be (the complete DAG's
    /// `insert_batch` / `insert_integration` rules).
    pub(super) fn publish(
        &self,
        reader: &dyn ScmReader,
        operation: &Operation,
        heads: &[OperationId],
    ) -> Result<std::result::Result<Vec<OperationId>, String>> {
        let id = operation.id();
        let parents = operation.parent_operation_ids();
        if operation.kind() == OperationKind::IntegrateOperations {
            // The parents are exactly the complete current heads, in order.
            let expected: BTreeSet<_> = heads.iter().collect();
            if expected.len() != heads.len() {
                return Ok(Err(format!("duplicate integration parent in {heads:?}")));
            }
            let expected: Vec<_> = expected.into_iter().cloned().collect();
            if parents != expected.as_slice() {
                return Ok(Err(format!(
                    "integration parents {parents:?} differ from the current heads {expected:?}"
                )));
            }
            if parents.len() < 2 {
                return Ok(Err(format!("integration {id} requires multiple parents")));
            }
            return Ok(Ok(vec![id.clone()]));
        }
        match operation.kind() {
            OperationKind::Initialize if !parents.is_empty() => {
                return Ok(Err(format!("Initialize Operation {id} has parents")));
            }
            OperationKind::Initialize => {}
            _ if parents.is_empty() => {
                return Ok(Err(format!("Operation {id} requires a parent")));
            }
            _ => {}
        }
        for parent in parents {
            if parent == id {
                return Ok(Err(format!("Operation {id} is its own parent")));
            }
            let Some(value) = reader.get_operation(parent)? else {
                return Ok(Err(format!("Operation {id} references missing {parent}")));
            };
            if value.space_id() != operation.space_id() {
                return Ok(Err(format!(
                    "Operation {id} has parent {parent} in another Space"
                )));
            }
            if !self.retains(reader, &value)? {
                return Ok(Err(format!(
                    "Operation {id} references {parent}, outside the durable frontier"
                )));
            }
        }
        let mut next: BTreeSet<OperationId> = heads
            .iter()
            .filter(|head| !parents.contains(head))
            .cloned()
            .collect();
        next.insert(id.clone());
        Ok(Ok(next.into_iter().collect()))
    }
}

fn poisoned_frontier() -> StoreError {
    StoreError::Backend {
        message: "durable frontier walk poisoned".into(),
    }
}
