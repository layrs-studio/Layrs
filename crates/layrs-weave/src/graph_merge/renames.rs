//! Exact-value movement analysis. No similarity threshold or candidate ordering
//! can select a destination. Captured Trees are never rewritten by inference.
use super::*;

mod model;
mod shape;
pub use model::{PlannedRenameConflict, RenameMerge};
pub(super) use shape::parse as parse_shape;

pub const POLICY_ID: &str = "layrs.exact-value-rename.v1";
/// Paths one conflict may place.
const MAX_PLACEMENTS: usize = 4096;
type Inventory = BTreeMap<RepoPath, TreeEntry>;
type Identity = (u8, String, bool);

/// A Step and every path it holds.
struct Snapshot {
    step: StepId,
    entries: Inventory,
}

/// The values the sides moved, by exact value.
#[derive(Default)]
struct Movements {
    /// Each path, joined to others that must be resolved with it.
    links: BTreeMap<RepoPath, BTreeSet<RepoPath>>,
    sources: BTreeSet<RepoPath>,
    destinations: BTreeSet<RepoPath>,
}

impl Planner<'_> {
    pub(super) fn install_renames(
        &mut self,
        bases: &[StepId],
        sides: &[StepId],
    ) -> MergeResult<()> {
        if bases.len() != 1 || sides.len() != 2 {
            return Ok(());
        }
        for proposal in conflicts(self.objects, &bases[0], sides, self.plan.limits)? {
            let conflict = PlannedConflict::from_canonical_bytes(&proposal.canonical_bytes()?)?;
            let id = conflict.id();
            for path in conflict.anchor_paths()? {
                if self
                    .rename_overrides
                    .insert(path.to_string(), id.clone())
                    .is_some()
                {
                    return Err(invalid("overlapping rename conflict anchors"));
                }
            }
            self.charge(conflict.canonical_bytes()?.len())?;
            self.plan.conflicts.insert(id, conflict);
        }
        Ok(())
    }
}

fn identity(entry: &TreeEntry) -> Option<Identity> {
    match entry.target() {
        TreeEntryTarget::File { file_id } => Some((0, file_id.to_string(), entry.executable())),
        TreeEntryTarget::Symlink { symlink_id } => Some((1, symlink_id.to_string(), false)),
        _ => None,
    }
}

fn occurrences(inventory: &Inventory) -> BTreeMap<Identity, Vec<RepoPath>> {
    let mut index = BTreeMap::<_, Vec<_>>::new();
    for (path, entry) in inventory {
        if let Some(id) = identity(entry) {
            index.entry(id).or_default().push(path.clone());
        }
    }
    index
}

/// What one side moved and the other changed otherwise, on validated input. The
/// paths of one conflict must never be resolved independently.
pub(super) fn conflicts(
    objects: &MergeObjects,
    base: &StepId,
    sides: &[StepId],
    limits: GraphMergeLimits,
) -> MergeResult<Vec<PlannedRenameConflict>> {
    if !moves_a_value(objects, base, sides, limits)? {
        return Ok(vec![]);
    }
    let snapshot = |step: &StepId| -> MergeResult<Snapshot> {
        let mut entries = Inventory::new();
        let root = objects.steps[step].root_tree_id();
        inventory_tree(objects, root, "", 0, &mut entries, limits)?;
        Ok(Snapshot {
            step: step.clone(),
            entries,
        })
    };
    let base = snapshot(base)?;
    let mut sides = sides
        .iter()
        .map(snapshot)
        .collect::<MergeResult<Vec<_>>>()?;
    sides.sort_by(|a, b| a.step.cmp(&b.step));
    let mut movements = Movements::default();
    let before = occurrences(&base.entries);
    for side in &sides {
        movements.add(&before, &base.entries, &side.entries);
    }
    movements.join_changed_parents(&base, &sides)?;
    movements.conflicts(&base, &sides, limits)
}

/// Whether a side holds, at a path it adds, a value of a path it removed.
/// Without any, no path needs to be listed.
fn moves_a_value(
    objects: &MergeObjects,
    base: &StepId,
    sides: &[StepId],
    limits: GraphMergeLimits,
) -> MergeResult<bool> {
    for side in sides {
        let [base, side] = [base, side].map(|id| objects.steps[id].root_tree_id());
        let removed = values_only_in(objects, base, side, limits)?;
        let added = values_only_in(objects, side, base, limits)?;
        if !removed.is_disjoint(&added) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Movements {
    /// Joins the paths of every value that `side` moved. Equal values are not
    /// told apart: all their paths in the base may be the source.
    fn add(
        &mut self,
        before: &BTreeMap<Identity, Vec<RepoPath>>,
        base: &Inventory,
        side: &Inventory,
    ) {
        let after = occurrences(side);
        for (value, originals) in before {
            if originals.iter().all(|path| side.contains_key(path)) {
                continue;
            }
            let added = after.get(value).into_iter().flatten();
            let added: Vec<_> = added.filter(|path| !base.contains_key(*path)).collect();
            if added.is_empty() {
                continue;
            }
            self.sources.extend(originals.iter().cloned());
            self.destinations.extend(added.iter().copied().cloned());
            // A star connects the component in linear space, including repeated
            // originals. Shared destinations unite competing value identities.
            for path in originals.iter().chain(added) {
                self.join(&originals[0], path);
            }
        }
    }

    fn join(&mut self, one: &RepoPath, other: &RepoPath) {
        for (from, to) in [(one, other), (other, one)] {
            let links = self.links.entry(from.clone()).or_default();
            links.insert(to.clone());
        }
    }

    /// Parent existence/type is part of the exact tree state too. Include only
    /// changed structural ancestors, not every changed Tree hash (which would
    /// couple unrelated edits in an otherwise existing directory).
    fn join_changed_parents(&mut self, base: &Snapshot, sides: &[Snapshot]) -> MergeResult<()> {
        let leaves: Vec<_> = self.links.keys().cloned().collect();
        for leaf in leaves {
            for (at, _) in leaf.as_str().match_indices('/') {
                let parent = RepoPath::parse(&leaf.as_str()[..at]).map_err(invalid)?;
                let is_folder = |snapshot: &Snapshot| {
                    let entry = snapshot.entries.get(&parent);
                    entry.is_some_and(|entry| entry.target().tree_id().is_some())
                };
                if !is_folder(base) || !sides.iter().all(is_folder) {
                    self.join(&leaf, &parent);
                }
            }
        }
        Ok(())
    }

    fn conflicts(
        &self,
        base: &Snapshot,
        sides: &[Snapshot],
        limits: GraphMergeLimits,
    ) -> MergeResult<Vec<PlannedRenameConflict>> {
        let mut visited = BTreeSet::new();
        let mut output_bytes = 0usize;
        let mut conflicts = vec![];
        for start in self.links.keys() {
            let paths = self.component(start, &mut visited);
            if !diverge(&paths, base, sides) {
                continue;
            }
            if paths.len() > MAX_PLACEMENTS {
                return Err(GraphMergeError::Limit(
                    "4096 paths in one conflict of moved files",
                ));
            }
            let conflict = model::conflict(base, sides, &paths, self)?;
            output_bytes = output_bytes.saturating_add(conflict.canonical_bytes()?.len());
            if output_bytes > limits.max_output_bytes {
                return Err(GraphMergeError::Limit("rename output"));
            }
            conflicts.push(conflict);
        }
        conflicts.sort_by_key(PlannedRenameConflict::id);
        Ok(conflicts)
    }

    /// The paths joined to `start`, itself included; none once visited.
    fn component<'a>(
        &'a self,
        start: &'a RepoPath,
        visited: &mut BTreeSet<&'a RepoPath>,
    ) -> BTreeSet<&'a RepoPath> {
        let mut pending = vec![start];
        let mut component = BTreeSet::new();
        while let Some(path) = pending.pop() {
            if visited.insert(path) {
                component.insert(path);
                pending.extend(
                    self.links[path]
                        .iter()
                        .filter(|path| !visited.contains(path)),
                );
            }
        }
        component
    }
}

/// Whether two sides changed `paths`, each in its own way.
fn diverge(paths: &BTreeSet<&RepoPath>, base: &Snapshot, sides: &[Snapshot]) -> bool {
    let same = |a: &Snapshot, b: &Snapshot| {
        paths
            .iter()
            .all(|path| a.entries.get(*path) == b.entries.get(*path))
    };
    let changed: Vec<_> = sides.iter().filter(|side| !same(side, base)).collect();
    matches!(changed[..], [one, other, ..] if !same(one, other))
}

/// Values of the leaves of `tree` whose paths `other` does not hold. A pair of
/// Trees is compared once, wherever its paths are, and an equal one never.
fn values_only_in(
    objects: &MergeObjects,
    tree: &TreeId,
    other: &TreeId,
    limits: GraphMergeLimits,
) -> MergeResult<BTreeSet<Identity>> {
    let load = |id: &TreeId| {
        let tree = objects.trees.get(id);
        tree.ok_or_else(|| GraphMergeError::Missing(id.to_string()))
    };
    let mut values = BTreeSet::new();
    let mut compared = BTreeSet::new();
    let mut level = BTreeSet::from([(tree, Some(other))]);
    let mut depth = 0;
    while !level.is_empty() {
        if depth > limits.max_depth {
            return Err(GraphMergeError::Limit("rename depth"));
        }
        depth += 1;
        for (tree, other) in std::mem::take(&mut level) {
            if Some(tree) == other || !compared.insert((tree, other)) {
                continue;
            }
            let other = other.map(load).transpose()?;
            let mut others = other.map_or(&[][..], Tree::entries).iter().peekable();
            for entry in load(tree)?.entries() {
                // Both lists are sorted by name.
                while others
                    .next_if(|other| other.name() < entry.name())
                    .is_some()
                {}
                let same_path = others
                    .next_if(|other| other.name() == entry.name())
                    .filter(|entry| !matches!(entry.target(), TreeEntryTarget::Tombstone { .. }));
                if let Some(tree) = entry.target().tree_id() {
                    let other = same_path.and_then(|entry| entry.target().tree_id());
                    level.insert((tree, other));
                } else if same_path.is_none() {
                    values.extend(identity(entry));
                }
            }
        }
    }
    Ok(values)
}

fn inventory_tree(
    objects: &MergeObjects,
    id: &TreeId,
    prefix: &str,
    depth: usize,
    output: &mut Inventory,
    limits: GraphMergeLimits,
) -> MergeResult<()> {
    if depth > limits.max_depth {
        return Err(GraphMergeError::Limit("rename depth"));
    }
    let tree = objects
        .trees
        .get(id)
        .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
    if tree.id() != id {
        return Err(invalid("rename source Tree identity mismatch"));
    }
    for entry in tree.entries() {
        if matches!(entry.target(), TreeEntryTarget::Tombstone { .. }) {
            continue;
        }
        if output.len() >= limits.max_input_paths {
            return Err(GraphMergeError::Limit("rename paths"));
        }
        let path = RepoPath::parse(joined(prefix, entry.name().as_str())).map_err(invalid)?;
        output.insert(path.clone(), entry.clone());
        if let Some(id) = entry.target().tree_id() {
            inventory_tree(objects, id, path.as_str(), depth + 1, output, limits)?;
        }
    }
    Ok(())
}
