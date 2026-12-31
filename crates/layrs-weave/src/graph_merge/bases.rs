//! One base for a merge whose sides have several merge bases.
//!
//! None of these alone tells what a side changed: what only one of them holds
//! would look added by both sides. They are merged with each other first, over
//! their own merge bases, as `git` does. The result stays in memory, and only
//! decides: receipts and Conflicts name the real bases. Each Conflict in it has an ID
//! of its own (`undecided`): where two texts conflict, on a line (`open_line`); where
//! anything else does, as the entry.
use super::*;

/// Merges of bases that one plan may make. Bases beyond it are read as they are:
/// an entry that differs between the sides is then a Conflict.
const MAX_JOINS: usize = 64;

impl Planner<'_> {
    /// Stands for the Conflict of the entry at `path`, if the result is only a base. No
    /// other one has this ID: whatever a side has there is a change, in a base of this
    /// one too, and so is the folder that it is in.
    pub(super) fn undecided(&self, path: &str) -> MergeResult<ConflictId> {
        let name = json!([path, self.plan.target_heads]);
        let id = digest("layrs-undecided-v1", &name)?;
        ConflictId::parse(id.as_str()).map_err(invalid)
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

/// Two bases merged into one, under an ID that no Step has.
pub(super) struct Join {
    pub(super) id: StepId,
    pub(super) sides: Vec<StepId>,
    pub(super) bases: Vec<StepId>,
    pub(super) walked: Vec<StepId>,
}

impl MergeBases {
    /// Reads no Tree, so that who loads them for a merge finds which it needs.
    pub fn of<E>(
        steps: Vec<StepId>,
        parents_of: impl FnMut(&StepId) -> std::result::Result<Vec<StepId>, E>,
    ) -> std::result::Result<Self, E> {
        let mut joiner = Joiner {
            parents_of,
            joins: vec![],
            left: MAX_JOINS,
        };
        let walked = joiner.join(&steps)?;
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
            let mut planner = Planner::new(objects, files, None, plan);
            planner.join = true;
            planner.install_renames(&join.walked, &join.sides)?;
            let root = planner.root(&join.walked, &join.sides)?;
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
    fn join(&mut self, bases: &[StepId]) -> std::result::Result<Vec<StepId>, E> {
        if bases.len() < 2 || bases.len() > self.left {
            return Ok(bases.to_vec());
        }
        self.left -= bases.len() - 1;
        let mut joined = bases[0].clone();
        for other in &bases[1..] {
            let mut sides = vec![joined, other.clone()];
            sides.sort();
            let id = digest("layrs-joined-bases-v1", &json!(sides)).expect("two IDs");
            let id = StepId::parse(id.as_str()).expect("a valid ID");
            if self.joins.iter().all(|join| join.id != id) {
                let bases = self.merge_bases(&sides)?;
                let walked = self.join(&bases)?;
                self.joins.push(Join {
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
