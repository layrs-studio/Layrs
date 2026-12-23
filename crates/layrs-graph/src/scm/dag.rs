use super::error::{GraphObjectKind, ScmGraphError};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Display;

/// The identifier of one kind of graph node, with its error vocabulary.
pub trait DagId: Clone + Ord + Display {
    const KIND: GraphObjectKind;

    fn missing(owner: &Self, referenced: &Self) -> ScmGraphError;
}

#[derive(Debug, Clone)]
pub(super) struct Node<Id, Data> {
    pub(super) data: Data,
    pub(super) parents: BTreeSet<Id>,
    pub(super) children: BTreeSet<Id>,
}

/// A deterministic in-memory index of one immutable DAG.
#[derive(Debug, Clone)]
pub struct Dag<Id, Data> {
    pub(super) nodes: BTreeMap<Id, Node<Id, Data>>,
}

impl<Id, Data> Default for Dag<Id, Data> {
    fn default() -> Self {
        Self {
            nodes: BTreeMap::new(),
        }
    }
}

impl<Id: DagId, Data: Clone> Dag<Id, Data> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Atomically links validated nodes and returns the topological order of
    /// the result. Every failure leaves the graph unchanged.
    pub(super) fn attach(
        &mut self,
        incoming: BTreeMap<Id, (Data, BTreeSet<Id>)>,
    ) -> Result<Vec<Id>, ScmGraphError> {
        let mut candidate = self.clone();
        let mut edges = Vec::with_capacity(incoming.len());
        for (id, (data, parents)) in incoming {
            let node = Node {
                data,
                parents: parents.clone(),
                children: BTreeSet::new(),
            };
            candidate.nodes.insert(id.clone(), node);
            edges.push((id, parents));
        }
        for (id, parents) in edges {
            for parent in parents {
                candidate
                    .nodes
                    .get_mut(&parent)
                    .ok_or(ScmGraphError::InternalInvariant(
                        "validated parent disappeared",
                    ))?
                    .children
                    .insert(id.clone());
            }
        }
        let order = candidate.topological()?;
        *self = candidate;
        Ok(order)
    }

    pub fn contains(&self, id: &Id) -> bool {
        self.nodes.contains_key(id)
    }

    pub fn parents(&self, id: &Id) -> Result<Vec<Id>, ScmGraphError> {
        self.node(id)
            .map(|node| node.parents.iter().cloned().collect())
    }

    pub fn is_ancestor(&self, ancestor: &Id, descendant: &Id) -> Result<bool, ScmGraphError> {
        self.node(ancestor)?;
        self.node(descendant)?;
        if ancestor == descendant {
            return Ok(false);
        }
        let mut visited = BTreeSet::new();
        let mut pending = VecDeque::from([descendant.clone()]);
        while let Some(current) = pending.pop_front() {
            for parent in &self.node(&current)?.parents {
                if parent == ancestor {
                    return Ok(true);
                }
                if visited.insert(parent.clone()) {
                    pending.push_back(parent.clone());
                }
            }
        }
        Ok(false)
    }

    pub fn is_ancestor_or_equal(
        &self,
        ancestor: &Id,
        descendant: &Id,
    ) -> Result<bool, ScmGraphError> {
        self.node(ancestor)?;
        self.node(descendant)?;
        Ok(ancestor == descendant || self.is_ancestor(ancestor, descendant)?)
    }

    pub fn ancestors(&self, id: &Id) -> Result<Vec<Id>, ScmGraphError> {
        self.node(id)?;
        let mut visited = BTreeSet::new();
        let mut pending = VecDeque::from([id.clone()]);
        while let Some(current) = pending.pop_front() {
            for parent in &self.node(&current)?.parents {
                if visited.insert(parent.clone()) {
                    pending.push_back(parent.clone());
                }
            }
        }
        Ok(visited.into_iter().collect())
    }

    /// Returns every node in deterministic parent-before-child order.
    pub fn topological(&self) -> Result<Vec<Id>, ScmGraphError> {
        let mut indegrees: BTreeMap<_, _> = self
            .nodes
            .iter()
            .map(|(id, node)| (id.clone(), node.parents.len()))
            .collect();
        let mut ready: BTreeSet<_> = indegrees
            .iter()
            .filter_map(|(id, degree)| (*degree == 0).then_some(id.clone()))
            .collect();
        let mut result = Vec::with_capacity(self.nodes.len());
        while let Some(id) = ready.pop_first() {
            result.push(id.clone());
            for child in &self.node(&id)?.children {
                let degree = indegrees
                    .get_mut(child)
                    .ok_or(ScmGraphError::InternalInvariant("child has no indegree"))?;
                *degree = degree
                    .checked_sub(1)
                    .ok_or(ScmGraphError::InternalInvariant("indegree underflow"))?;
                if *degree == 0 {
                    ready.insert(child.clone());
                }
            }
        }
        if result.len() != self.nodes.len() {
            let remaining: BTreeSet<_> = indegrees
                .into_iter()
                .filter_map(|(id, degree)| (degree != 0).then_some(id))
                .collect();
            let witness = remaining
                .iter()
                .find(|id| self.reaches_itself(&remaining, id))
                .ok_or(ScmGraphError::InternalInvariant("cycle has no witness"))?;
            return Err(ScmGraphError::Cycle {
                kind: Id::KIND,
                id: witness.to_string(),
            });
        }
        Ok(result)
    }

    pub(super) fn node(&self, id: &Id) -> Result<&Node<Id, Data>, ScmGraphError> {
        self.nodes.get(id).ok_or_else(|| Id::missing(id, id))
    }

    fn reaches_itself(&self, remaining: &BTreeSet<Id>, start: &Id) -> bool {
        let mut visited = BTreeSet::new();
        let mut pending = VecDeque::from([start.clone()]);
        while let Some(current) = pending.pop_front() {
            let Some(node) = self.nodes.get(&current) else {
                return false;
            };
            for child in &node.children {
                if child == start {
                    return true;
                }
                if remaining.contains(child) && visited.insert(child.clone()) {
                    pending.push_back(child.clone());
                }
            }
        }
        false
    }
}

/// Collects distinct parents, or returns the first repeated one.
pub(super) fn distinct_parents<Id: DagId>(ids: &[Id]) -> Result<BTreeSet<Id>, Id> {
    let mut parents = BTreeSet::new();
    for id in ids {
        if !parents.insert(id.clone()) {
            return Err(id.clone());
        }
    }
    Ok(parents)
}
