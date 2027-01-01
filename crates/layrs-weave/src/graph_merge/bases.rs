//! One base for a merge whose sides have several merge bases.
//!
//! None of these alone tells what a side changed: what only one of them holds
//! would look added by both sides. They are merged with each other first, over
//! their own merge bases, as `git` does. The result stays in memory, and only
//! decides: receipts and Conflicts name the real bases. Each Conflict in it has an ID
//! of its own (`undecided`): where two texts conflict, on a line (`open_line`); where
//! anything else does, as the entry.
//!
//! More than two sides are merged two at a time in the same way, with what makes sure
//! that two sides lose nothing.
use super::choices::{PathHistory, Paths, each, lines};
use super::*;
use std::collections::HashSet;

/// Merges of bases that one of two sides may make. Bases beyond it are read as they
/// are: an entry that differs between the sides is then a Conflict.
const MAX_JOINS: usize = 64;

impl<'a> Planner<'a> {
    /// Stands for the Conflict of the entry at `path`, if the result is only a base. No
    /// other one has this ID: whatever a side has there is a change, in a base of this
    /// one too, and so is the folder that it is in.
    pub(super) fn undecided(&self, path: &str) -> MergeResult<ConflictId> {
        let name = json!([path, self.plan.target_heads]);
        let id = digest("layrs-undecided-v1", &name)?;
        ConflictId::parse(id.as_str()).map_err(invalid)
    }

    /// Whether `entry` is one of these, or has a line of one.
    pub(super) fn is_undecided(&self, entry: &TreeEntry) -> bool {
        match entry.target() {
            TreeEntryTarget::File { file_id } => self.files.is_open(file_id),
            target => {
                let conflict = target.conflict_id();
                conflict.is_some_and(|id| !self.objects.conflicts.contains_key(id))
            }
        }
    }

    /// Merges many `sides`, as merging two at a time does. What is in conflict there, or
    /// between any two of them alone, is in a Conflict of them all, and so is what none
    /// of the others alone would change of what a side has.
    pub(super) fn of_all(
        &mut self,
        given: &'a MergeObjects,
        bases: &MergeBases,
        sides: &[StepId],
    ) -> MergeResult<TreeId> {
        let objects = self.objects;
        let joins = bases.joins.iter().filter(|join| join.of_heads);
        for join in joins {
            self.mark_open(given, objects.steps[&join.id].root_tree_id(), "")?;
        }
        let root = objects.steps[&bases.walked[0]].root_tree_id();
        for path in self.unexplained(bases, sides, root)? {
            self.moved.insert(path.to_string(), None);
        }
        self.install_renames(&bases.steps, sides)?;
        self.joined = Some((given, root.clone()));
        self.root(&bases.steps, sides)
    }

    /// The paths where the result `root` drops or brings a line that merging one of many
    /// `sides` with any one of the others leaves as it is.
    fn unexplained(
        &self,
        bases: &MergeBases,
        sides: &[StepId],
        root: &TreeId,
    ) -> MergeResult<Paths> {
        let mut paths = Paths::new();
        let (asked, beyond) = Default::default();
        let root_of = |id| self.objects.steps[id].root_tree_id();
        for side in sides {
            let is_pair = |join: &&Join| {
                join.sides.contains(side) && join.sides.iter().all(|side| sides.contains(side))
            };
            let pairs: Vec<_> = bases.joins.iter().filter(is_pair).collect();
            let changed = [side, &bases.walked[0]].map(|id| Some(root_of(id).clone()));
            for path in self.differing("", &changed, None)? {
                let history = PathHistory {
                    planner: self,
                    path: &path,
                    side,
                    asked: &asked,
                    beyond: &beyond,
                };
                let merged = self.placed(root, &path);
                let given = pairs
                    .iter()
                    .map(|join| self.placed(root_of(&join.id), &path));
                let given: Vec<_> = given.collect();
                let is_open = |entry: &Option<&_>| entry.is_some_and(|e| self.is_undecided(e));
                if given.contains(&merged) || given.iter().chain([&merged]).any(is_open) {
                    continue;
                }
                let texts = each(&given, |entry| history.lines_of(*entry, None))?;
                let given: Vec<HashSet<_>> =
                    texts.iter().map(|text| lines(text).collect()).collect();
                let (has, merged) = (history.lines_at(side)?, history.lines_of(merged, None)?);
                let [has, merged] = [&has, &merged].map(|text| lines(text).collect::<HashSet<_>>());
                let is_changed = |line: &&[u8]| {
                    given
                        .iter()
                        .any(|one| one.contains(line) != has.contains(line))
                };
                if !has.symmetric_difference(&merged).all(is_changed) {
                    paths.insert(path);
                }
                self.files.release();
            }
        }
        Ok(paths)
    }

    /// Marks the paths that are undecided in the Tree `id` of a join.
    fn mark_open(&mut self, given: &MergeObjects, id: &TreeId, prefix: &str) -> MergeResult<()> {
        if given.trees.contains_key(id) {
            return Ok(());
        }
        let objects = self.objects;
        for entry in objects.trees[id].entries() {
            let path = joined(prefix, entry.name().as_str());
            if let Some(id) = entry.target().tree_id() {
                self.mark_open(given, id, &path)?;
            } else if self.is_undecided(entry) {
                self.moved.insert(path, None);
            }
        }
        Ok(())
    }

    /// What a join decided, `entry`, with what the result has to hold for it.
    pub(super) fn taken(&mut self, given: &MergeObjects, entry: &TreeEntry) -> MergeResult<()> {
        let objects = self.objects;
        if let Some(id) = entry.target().file_id().filter(|id| self.files.is_kept(id)) {
            let text = self.files.get(id, "File content ID mismatch")?;
            self.output_file(id, &text)?;
        }
        let tree = entry.target().tree_id();
        let Some(id) = tree.filter(|id| !given.trees.contains_key(id)) else {
            return Ok(());
        };
        let tree = &objects.trees[id];
        for entry in tree.entries() {
            self.taken(given, entry)?;
        }
        self.output_tree(tree.clone())
    }
}

/// The merge bases of some heads, and how they become one.
pub struct MergeBases {
    pub(super) steps: Vec<StepId>,
    /// What the walk reads for `steps`: these, or the join that holds them all.
    pub(super) walked: Vec<StepId>,
    /// Each after those that it reads.
    pub(super) joins: Vec<Join>,
}

/// Two bases merged into one, or two of many heads, under an ID that no Step has.
pub(super) struct Join {
    of_heads: bool,
    pub(super) id: StepId,
    pub(super) sides: Vec<StepId>,
    pub(super) bases: Vec<StepId>,
    pub(super) walked: Vec<StepId>,
}

impl MergeBases {
    /// Those of `heads`, which are `steps`. Reads no Tree, so that who loads them for a
    /// merge finds which it needs.
    pub fn of<E>(
        heads: &[StepId],
        steps: Vec<StepId>,
        parents_of: impl FnMut(&StepId) -> std::result::Result<Vec<StepId>, E>,
    ) -> std::result::Result<Self, E> {
        let mut joiner = Joiner {
            parents_of,
            joins: vec![],
            left: MAX_JOINS,
        };
        let are_many = heads.len() > 2;
        for (at, one) in heads.iter().enumerate().filter(|_| are_many) {
            for other in &heads[..at] {
                joiner.join(&[other.clone(), one.clone()], true)?;
            }
        }
        let walked = joiner.join(if are_many { heads } else { &steps }, are_many)?;
        let joins = joiner.joins;
        Ok(Self {
            steps,
            walked,
            joins,
        })
    }

    /// The Steps whose Trees the merge reads, besides the heads.
    pub fn to_read(&self) -> BTreeSet<&StepId> {
        let older = self.joins.iter().flat_map(|join| &join.bases);
        self.steps.iter().chain(older).collect()
    }

    /// `objects` with the joins, if there is any.
    pub(super) fn merged(
        &self,
        objects: &MergeObjects,
        files: &Files,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
    ) -> MergeResult<Option<MergeObjects>> {
        let mut merged = (!self.joins.is_empty()).then(|| objects.clone());
        for join in &self.joins {
            let objects = merged.as_mut().expect("a join");
            let heads = [vec![], join.sides.clone()];
            let plan = GraphMergePlan::unmerged(heads, join.bases.clone(), file_policy, limits)?;
            let planner = || {
                let mut planner = Planner::new(objects, files, None, plan.clone());
                planner.join = true;
                planner
            };
            let (planner, root) = if join.of_heads {
                without_loss(planner, &join.walked, &join.sides)?
            } else {
                let mut planner = planner();
                planner.install_renames(&join.walked, &join.sides)?;
                let root = planner.root(&join.walked, &join.sides)?;
                (planner, root)
            };
            let trees = planner.plan.trees;
            let step = Step::new(join.sides.clone(), root).map_err(invalid)?;
            objects.trees.extend(trees);
            objects.steps.insert(join.id.clone(), step);
        }
        Ok(merged)
    }
}

struct Joiner<P> {
    parents_of: P,
    joins: Vec<Join>,
    left: usize,
}

impl<E, P: FnMut(&StepId) -> std::result::Result<Vec<StepId>, E>> Joiner<P> {
    fn join(&mut self, bases: &[StepId], of_heads: bool) -> std::result::Result<Vec<StepId>, E> {
        let [first, others @ ..] = bases else {
            return Ok(vec![]);
        };
        let mut joined = first.clone();
        for other in others {
            let mut sides = vec![joined, other.clone()];
            sides.sort();
            let id = digest("layrs-joined-bases-v1", &json!(sides)).expect("two IDs");
            let id = StepId::parse(id.as_str()).expect("a valid ID");
            if self.joins.iter().all(|join| join.id != id) {
                self.left = match self.left {
                    _ if of_heads => MAX_JOINS,
                    0 => return Ok(bases.to_vec()),
                    left => left - 1,
                };
                let bases = self.merge_bases(&sides)?;
                let walked = self.join(&bases, false)?;
                self.joins.push(Join {
                    of_heads,
                    id: id.clone(),
                    sides,
                    bases,
                    walked,
                });
            }
            joined = id;
        }
        Ok(vec![joined])
    }

    fn merge_bases(&mut self, sides: &[StepId]) -> std::result::Result<Vec<StepId>, E> {
        let mut parents_of = |id: &StepId| {
            let join = self.joins.iter().find(|join| join.id == *id);
            join.map_or_else(|| (self.parents_of)(id), |join| Ok(join.sides.clone()))
        };
        Ancestry::read(sides, &mut parents_of)?.merge_bases(parents_of)
    }
}
