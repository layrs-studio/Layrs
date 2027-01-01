//! Exact-value movement analysis. No similarity threshold or candidate ordering
//! can select a destination. Captured Trees are never rewritten by inference.
use super::*;

mod model;
mod shape;
pub use model::RenameMerge;
pub(super) use shape::check as check_shape;

pub const POLICY_ID: &str = "layrs.exact-value-rename.v1";
/// Paths one conflict may place.
const MAX_PLACEMENTS: usize = 4096;
type Inventory = BTreeMap<RepoPath, TreeEntry>;
/// What a file or a link holds, whatever its mode.
type Content = (u8, String);
type Identity = (Content, bool);

/// A Step and every path it holds.
struct Snapshot {
    step: StepId,
    entries: Inventory,
}

impl Snapshot {
    fn read(objects: &MergeObjects, step: &StepId, limits: GraphMergeLimits) -> MergeResult<Self> {
        let mut entries = Inventory::new();
        let root = objects.steps[step].root_tree_id();
        inventory_tree(objects, root, "", 0, &mut entries, limits)?;
        let step = step.clone();
        Ok(Self { step, entries })
    }
}

/// The values the sides moved, by exact value.
struct Movements {
    base: Snapshot,
    /// In the order of their Steps.
    sides: Vec<Snapshot>,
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
        let [base] = bases else {
            return Ok(());
        };
        // A conflict of moved files names one base.
        if self.join || self.plan.merge_bases != bases {
            let (objects, limits) = (self.objects, self.plan.limits);
            let movements = Movements::read(objects, base, sides, limits)?;
            for path in movements.iter().flat_map(Movements::diverging).flatten() {
                let id = self.join.then(|| self.undecided(path.as_str()));
                self.moved.insert(path.to_string(), id.transpose()?);
            }
            return Ok(());
        }
        for conflict in conflicts(self.objects, base, sides, self.plan.limits)? {
            let (id, paths) = (conflict.id(), conflict.anchor_paths()?);
            if sides.len() > 2 {
                let is_open = |path: &str| self.moved.contains_key(path);
                // Two of them may have settled it, or have it in a conflict of a folder.
                if !paths.iter().any(|path| is_open(path.as_str())) {
                    continue;
                }
                let is_in_one = |path: &RepoPath| {
                    let mut folders = path.as_str().match_indices('/');
                    folders.any(|(end, _)| is_open(&path.as_str()[..end]))
                };
                if paths.iter().any(is_in_one) {
                    for path in paths {
                        self.moved.entry(path.to_string()).or_default();
                    }
                    continue;
                }
            }
            for path in paths {
                let other = self.moved.insert(path.to_string(), Some(id.clone()));
                if other.flatten().is_some() {
                    return Err(invalid("overlapping rename conflict anchors"));
                }
            }
            self.charge(conflict.canonical_bytes()?.len())?;
            self.plan.conflicts.insert(id, conflict);
        }
        Ok(())
    }

    /// The places of the values that two sides hold and that the result `root` lost,
    /// or has twice though a base had them: the join of several bases does not tell
    /// which side moved them.
    /// A loss that the sides made is left, as with one base: a base had every copy and
    /// each side removed those of the other, or each wrote something else over them.
    pub(super) fn misplaced(
        &self,
        root: &TreeId,
        sides: &[StepId],
    ) -> MergeResult<BTreeSet<RepoPath>> {
        let mut paths = BTreeSet::new();
        let ([one, other], [_, _, ..]) = (sides, &self.plan.merge_bases[..]) else {
            return Ok(paths);
        };
        let (objects, limits) = (self.objects, self.plan.limits);
        let [a, b] = [one, other].map(|side| objects.steps[side].root_tree_id());
        let apart = &values_only_in(objects, a, b, true, content, limits)?
            & &values_only_in(objects, b, a, true, content, limits)?;
        if apart.is_empty() {
            return Ok(paths);
        }
        let read = |step| {
            let files = Snapshot::read(objects, step, limits)?.entries;
            Ok(occurrences(&files, content))
        };
        let bases = self.plan.merge_bases.iter().map(read);
        let bases = bases.collect::<MergeResult<Vec<_>>>()?;
        let (in_one, in_other) = (read(one)?, read(other)?);
        let placed = |path: &RepoPath| self.placed(root, path);
        let wrote = |side, path: &RepoPath| {
            let entry = objects.entry_at(side, path.as_str());
            entry.and_then(content).is_some()
        };
        // One that this merge made has what both sides hold there.
        let is_open = |entry: &TreeEntry| {
            let conflict = entry.target().conflict_id();
            let is_made = conflict.is_some_and(|id| self.plan.conflicts.contains_key(id));
            is_made || self.is_undecided(entry)
        };
        for value in &apart {
            let (a, b) = (&in_one[value], &in_other[value]);
            // All sorted.
            let had: Vec<_> = bases.iter().filter_map(|base| base.get(value)).collect();
            let had_all = |held: &&Vec<_>| {
                a.iter()
                    .chain(b)
                    .all(|path| held.binary_search(path).is_ok())
            };
            let has = |places: &[RepoPath]| {
                let mut placed = places.iter().filter_map(placed);
                placed.any(|entry| content(entry).as_ref() == Some(value))
            };
            let is_misplaced = match (has(a), has(b)) {
                (false, false) => {
                    let is_edited = a.iter().all(|path| wrote(other, path))
                        && b.iter().all(|path| wrote(one, path));
                    let is_removed = is_edited || had.iter().any(had_all);
                    !is_removed && !a.iter().chain(b).filter_map(placed).any(is_open)
                }
                (true, true) => {
                    !had.is_empty() && !a.iter().any(|path| b.binary_search(path).is_ok())
                }
                _ => false,
            };
            if is_misplaced {
                paths.extend(a.iter().chain(b).cloned());
            }
        }
        Ok(paths)
    }

    /// What the result `root` has at `path`, or the Conflict that it has above.
    pub(super) fn placed(&self, root: &TreeId, path: &RepoPath) -> Option<&TreeEntry> {
        let tree = |id| self.plan.trees.get(id).or(self.objects.trees.get(id));
        let (mut folder, mut found) = (tree(root), None);
        for name in path.as_str().split('/') {
            found = folder?.entry_named(name);
            folder = found?.target().tree_id().and_then(tree);
            if found.is_some_and(is_conflict) {
                break;
            }
        }
        found
    }
}

fn content(entry: &TreeEntry) -> Option<Content> {
    match entry.target() {
        TreeEntryTarget::File { file_id } => Some((0, file_id.to_string())),
        TreeEntryTarget::Symlink { symlink_id } => Some((1, symlink_id.to_string())),
        _ => None,
    }
}

fn identity(entry: &TreeEntry) -> Option<Identity> {
    Some((content(entry)?, entry.executable()))
}

fn occurrences<Value: Ord>(
    inventory: &Inventory,
    value: fn(&TreeEntry) -> Option<Value>,
) -> BTreeMap<Value, Vec<RepoPath>> {
    let mut index = BTreeMap::<_, Vec<_>>::new();
    for (path, entry) in inventory {
        if let Some(id) = value(entry) {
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
) -> MergeResult<Vec<PlannedConflict>> {
    let movements = Movements::read(objects, base, sides, limits)?;
    movements.map_or(Ok(vec![]), |movements| movements.conflicts(limits))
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
        let removed = values_only_in(objects, base, side, false, identity, limits)?;
        let added = values_only_in(objects, side, base, false, identity, limits)?;
        if !removed.is_disjoint(&added) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Movements {
    /// `None` when no side moved a value.
    fn read(
        objects: &MergeObjects,
        base: &StepId,
        sides: &[StepId],
        limits: GraphMergeLimits,
    ) -> MergeResult<Option<Self>> {
        if !moves_a_value(objects, base, sides, limits)? {
            return Ok(None);
        }
        let snapshot = |step| Snapshot::read(objects, step, limits);
        let mut sides = sides
            .iter()
            .map(snapshot)
            .collect::<MergeResult<Vec<_>>>()?;
        sides.sort_by(|a, b| a.step.cmp(&b.step));
        let mut movements = Self {
            base: snapshot(base)?,
            sides: vec![],
            links: BTreeMap::new(),
            sources: BTreeSet::new(),
            destinations: BTreeSet::new(),
        };
        let before = occurrences(&movements.base.entries, identity);
        for side in &sides {
            movements.add(&before, &side.entries);
        }
        movements.sides = sides;
        movements.join_changed_parents()?;
        Ok(Some(movements))
    }

    /// Joins the paths of every value that `side` moved. Equal values are not
    /// told apart: all those that it left may be the source.
    fn add(&mut self, before: &BTreeMap<Identity, Vec<RepoPath>>, side: &Inventory) {
        let after = occurrences(side, identity);
        for (value, originals) in before {
            let gone = originals.iter().filter(|path| !side.contains_key(path));
            let gone: Vec<_> = gone.collect();
            let base = &self.base.entries;
            let added = after.get(value).into_iter().flatten();
            let added: Vec<_> = added.filter(|path| !base.contains_key(*path)).collect();
            if gone.is_empty() || added.is_empty() {
                continue;
            }
            self.sources.extend(gone.iter().copied().cloned());
            self.destinations.extend(added.iter().copied().cloned());
            // A star connects the component in linear space, including repeated
            // originals. Shared destinations unite competing value identities.
            for path in gone.iter().chain(&added) {
                self.join(gone[0], path);
            }
        }
    }

    fn join(&mut self, one: &RepoPath, other: &RepoPath) {
        for (from, to) in [(one, other), (other, one)] {
            let links = self.links.entry(from.clone()).or_default();
            links.insert(to.clone());
        }
    }

    /// Joins each path to the parents that are not a folder everywhere: the file
    /// there and those of the folder exclude each other.
    fn join_changed_parents(&mut self) -> MergeResult<()> {
        let leaves: Vec<_> = self.links.keys().cloned().collect();
        for leaf in leaves {
            for (at, _) in leaf.as_str().match_indices('/') {
                let parent = RepoPath::parse(&leaf.as_str()[..at]).map_err(invalid)?;
                let is_other = |snapshot: &Snapshot| {
                    let entry = snapshot.entries.get(&parent);
                    entry.is_some_and(|entry| entry.target().tree_id().is_none())
                };
                if self.sides.iter().chain([&self.base]).any(is_other) {
                    self.join(&leaf, &parent);
                }
            }
        }
        Ok(())
    }

    /// The groups of joined paths that both sides changed, each in its own way.
    fn diverging(&self) -> Vec<BTreeSet<&RepoPath>> {
        let mut visited = BTreeSet::new();
        let groups = self.links.keys();
        let groups = groups.map(|start| self.component(start, &mut visited));
        let diverge = |paths: &BTreeSet<_>| diverge(paths, &self.base, &self.sides);
        groups.filter(diverge).collect()
    }

    fn conflicts(&self, limits: GraphMergeLimits) -> MergeResult<Vec<PlannedConflict>> {
        let mut output_bytes = 0usize;
        let mut conflicts = vec![];
        // A path in Conflict cannot be a term of another one: those are merged
        // one by one.
        let in_conflict = |paths: &BTreeSet<&RepoPath>| {
            let mut snapshots = self.sides.iter().chain([&self.base]);
            snapshots.any(|snapshot| {
                let mut held = paths.iter().filter_map(|path| snapshot.entries.get(*path));
                held.any(is_conflict)
            })
        };
        for paths in self.diverging() {
            if in_conflict(&paths) {
                continue;
            }
            if paths.len() > MAX_PLACEMENTS {
                return Err(GraphMergeError::Limit(
                    "4096 paths in one conflict of moved files",
                ));
            }
            let conflict = model::conflict(&paths, self)?;
            output_bytes = output_bytes.saturating_add(conflict.canonical_bytes()?.len());
            if output_bytes > limits.max_output_bytes {
                return Err(GraphMergeError::Limit("rename output"));
            }
            conflicts.push(conflict);
        }
        conflicts.sort_by_key(PlannedConflict::id);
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

/// Whether two of the sides changed `paths`, each in its own way.
fn diverge(paths: &BTreeSet<&RepoPath>, base: &Snapshot, sides: &[Snapshot]) -> bool {
    let same = |a: &Snapshot, b: &Snapshot| {
        paths
            .iter()
            .all(|path| a.entries.get(*path) == b.entries.get(*path))
    };
    let changed: Vec<_> = sides.iter().filter(|side| !same(side, base)).collect();
    changed.iter().any(|side| !same(side, changed[0]))
}

/// Values of the leaves of `tree` at the paths that `other` does not have, and, if
/// `or_edited`, at those where it has something else. A pair of Trees is compared
/// once, wherever its paths are, and an equal one never.
fn values_only_in<Value: Ord>(
    objects: &MergeObjects,
    tree: &TreeId,
    other: &TreeId,
    or_edited: bool,
    value: fn(&TreeEntry) -> Option<Value>,
    limits: GraphMergeLimits,
) -> MergeResult<BTreeSet<Value>> {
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
                } else if same_path.is_none() || or_edited && same_path != Some(entry) {
                    values.extend(value(entry));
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
