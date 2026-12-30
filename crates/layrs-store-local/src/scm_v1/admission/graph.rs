//! What history must be whatever the resolver: acyclic, each Operation with the
//! parents its kind allows.
use super::*;

/// The ids of `parents` in an order that puts every parent first, or `None`
/// when some lie on a cycle. Each comes with its own parents, all of them keys
/// of the map.
pub(super) fn parents_first<'a, Id: Ord>(
    parents: BTreeMap<&'a Id, Vec<&'a Id>>,
) -> Option<Vec<&'a Id>> {
    let count = parents.len();
    let mut ready = Vec::new();
    // How many of its parents each id still waits for.
    let mut waiting = BTreeMap::new();
    let mut children = BTreeMap::<&Id, Vec<&Id>>::new();
    for (id, parents) in parents {
        match parents.len() {
            0 => ready.push(id),
            missing => {
                waiting.insert(id, missing);
            }
        }
        for parent in parents {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut ordered = Vec::with_capacity(count);
    while let Some(id) = ready.pop() {
        ordered.push(id);
        for child in children.remove(id).into_iter().flatten() {
            let missing = waiting.get_mut(child).expect("it has a parent");
            *missing -= 1;
            if *missing == 0 {
                ready.push(child);
            }
        }
    }
    (ordered.len() == count).then_some(ordered)
}

/// Checks `operations` whose other parents are durable: each has the parents
/// its kind allows, in its own Space; a Space has one Initialize; no cycle. A
/// cycle can only lie among them: durable history never names a record that is
/// not durable yet.
pub(super) fn validate_operations(
    reader: &dyn ScmReader,
    operations: &BTreeMap<OperationId, Operation>,
) -> Result<()> {
    let mut initializers = BTreeMap::new();
    let mut parents = BTreeMap::new();
    for (id, operation) in operations {
        check_parents(reader, operations, operation)?;
        let space = operation.space_id();
        if matches!(operation.kind(), OperationKind::Initialize) {
            if let Some(first) = initializers.insert(space, id) {
                return Err(candidate_graph_rejected(format!(
                    "Space {space} has multiple Initialize Operations: {first} and {id}"
                )));
            }
        }
        let among = operation.parent_operation_ids().iter();
        let among = among.filter(|parent| operations.contains_key(parent));
        parents.insert(id, among.collect());
    }
    match parents_first(parents) {
        Some(_) => Ok(()),
        None => Err(candidate_graph_rejected("Operations form a cycle")),
    }
}

fn check_parents(
    reader: &dyn ScmReader,
    operations: &BTreeMap<OperationId, Operation>,
    operation: &Operation,
) -> Result<()> {
    let id = operation.id();
    let parents = operation.parent_operation_ids();
    let unique: BTreeSet<_> = parents.iter().collect();
    let problem = match (operation.kind(), unique.len()) {
        _ if unique.len() != parents.len() => Some("has duplicate parents"),
        _ if unique.contains(id) => Some("is its own parent"),
        (OperationKind::Initialize, 0) => None,
        (OperationKind::Initialize, _) => Some("initializes a Space but has parents"),
        (_, 0) => Some("requires a parent"),
        (OperationKind::IntegrateOperations, 1) => Some("requires at least two parents"),
        _ => None,
    };
    if let Some(problem) = problem {
        return Err(candidate_graph_rejected(format!(
            "Operation {id} {problem}"
        )));
    }
    for parent in parents {
        let durable;
        let found = match operations.get(parent) {
            Some(found) => found,
            None => {
                durable = reader
                    .get_operation(parent)?
                    .ok_or_else(|| StoreError::NotFound {
                        kind: "Operation parent",
                        id: parent.to_string(),
                    })?;
                &durable
            }
        };
        if found.space_id() != operation.space_id() {
            return Err(candidate_graph_rejected(format!(
                "Operation {id} has parent {parent} in another Space"
            )));
        }
    }
    Ok(())
}
