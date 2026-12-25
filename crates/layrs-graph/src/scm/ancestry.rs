use layrs_core::scm::StepId;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// How some heads relate through the Steps above them. Parents are read one
/// Step at a time, and only until every branch still open is common to all the
/// heads: a long shared history costs nothing.
#[derive(Debug, Default)]
pub struct Ancestry {
    heads: Vec<StepId>,
    /// The parents of each Step read.
    parents: BTreeMap<StepId, Vec<StepId>>,
    /// The heads (by position) that are, or descend from, each Step met.
    reached_by: BTreeMap<StepId, BTreeSet<usize>>,
}

impl Ancestry {
    /// `parents_of` is asked at most once for each Step.
    pub fn read<E>(
        heads: &[StepId],
        mut parents_of: impl FnMut(&StepId) -> Result<Vec<StepId>, E>,
    ) -> Result<Self, E> {
        let mut ancestry = Self {
            heads: heads.to_vec(),
            ..Self::default()
        };
        for (position, head) in heads.iter().enumerate() {
            let reached_by = ancestry.reached_by.entry(head.clone()).or_default();
            reached_by.insert(position);
        }
        // First in, first out: branches advance together and soon meet.
        let mut unread = VecDeque::from(heads.to_vec());
        while let Some(id) = unread.pop_front() {
            if !ancestry.is_common(&id) && !ancestry.parents.contains_key(&id) {
                let parents = parents_of(&id)?;
                ancestry.parents.insert(id.clone(), parents);
                unread.extend(ancestry.spread(id));
            }
        }
        Ok(ancestry)
    }

    /// Passes on, through the Steps already read, the heads that reach `id`.
    /// Returns the unread Steps that learned of one.
    fn spread(&mut self, id: StepId) -> Vec<StepId> {
        let mut unread = Vec::new();
        let mut changed = vec![id];
        while let Some(id) = changed.pop() {
            let Some(parents) = self.parents.get(&id) else {
                unread.push(id);
                continue;
            };
            let heads = self.reached_by[&id].clone();
            for parent in parents {
                let reached_by = self.reached_by.entry(parent.clone()).or_default();
                let known = reached_by.len();
                reached_by.extend(&heads);
                if reached_by.len() > known {
                    changed.push(parent.clone());
                }
            }
        }
        unread
    }

    fn is_common(&self, id: &StepId) -> bool {
        self.reached_by[id].len() == self.heads.len()
    }

    /// Whether one head is a strict ancestor of another.
    pub fn precedes(&self, ancestor: &StepId, head: &StepId) -> bool {
        ancestor != head
            && self.reached_by.get(ancestor).is_some_and(|reached_by| {
                (reached_by.iter()).any(|position| self.heads[*position] == *head)
            })
    }

    /// The heads, in order, that are no ancestor of another one.
    pub fn maximal(&self) -> Vec<StepId> {
        let maximal = |head: &&StepId| self.reached_by[*head].len() == 1;
        self.heads.iter().filter(maximal).cloned().collect()
    }

    /// All maximal common ancestors of the heads, sorted.
    pub fn merge_bases<E>(
        &self,
        parents_of: impl FnMut(&StepId) -> Result<Vec<StepId>, E>,
    ) -> Result<Vec<StepId>, E> {
        let common = || self.reached_by.keys().filter(|id| self.is_common(id));
        let above: BTreeSet<_> = common()
            .filter_map(|id| self.parents.get(id))
            .flatten()
            .collect();
        let bases: Vec<_> = common().filter(|id| !above.contains(id)).cloned().collect();
        // Two of them may still be related by Steps that were not read.
        Ok(Self::read(&bases, parents_of)?.maximal())
    }
}

/// Held Steps read for each Step found: reading one costs much less than giving
/// one again with all that it names.
pub const READS_PER_STEP: usize = 256;

/// The Steps from `heads` up that are not in `held` nor above one of them, each
/// after its parents. The walk stops at the held Steps, so it also finds those
/// that lie between two of them, on a branch that left there. The history of
/// the held Steps tells which; when it is longer than `READS_PER_STEP` allows,
/// some of them may be returned.
pub fn steps_beyond<E>(
    heads: Vec<StepId>,
    held: &BTreeSet<StepId>,
    mut parents_of: impl FnMut(&StepId) -> Result<Vec<StepId>, E>,
) -> Result<Vec<StepId>, E> {
    let mut beyond = Vec::new();
    let mut met = BTreeSet::new();
    let mut stops = BTreeSet::new();
    let mut reached_first_step = false;
    let mut open = vec![(None, heads.into_iter())];
    while let Some((_, parents)) = open.last_mut() {
        match parents.next() {
            Some(id) if held.contains(&id) => drop(stops.insert(id)),
            Some(id) if !met.insert(id.clone()) => (),
            Some(id) => {
                let parents = parents_of(&id)?;
                reached_first_step |= parents.is_empty();
                open.push((Some(id), parents.into_iter()));
            }
            None => beyond.extend(open.pop().and_then(|(id, _)| id)),
        }
    }
    // Where every branch stopped, nothing that was found is above.
    let below_all = |id: &&StepId| !reached_first_step && stops.len() == 1 && stops.contains(*id);
    let mut unread: VecDeque<_> = held.iter().filter(|id| !below_all(id)).cloned().collect();
    let mut included = held.clone();
    for _ in 0..beyond.len() * READS_PER_STEP {
        let Some(id) = unread.pop_front() else {
            break;
        };
        for parent in parents_of(&id)? {
            if included.insert(parent.clone()) {
                unread.push_back(parent);
            }
        }
    }
    beyond.retain(|id| !included.contains(id));
    Ok(beyond)
}

#[cfg(test)]
mod tests {
    use super::super::StepDag;
    use super::*;
    use layrs_core::scm::{Step, TreeId};
    use std::convert::Infallible;

    fn step(parents: &[&Step], seed: u64) -> Step {
        Step::new(
            parents.iter().map(|parent| parent.id().clone()).collect(),
            TreeId::parse(format!("blake3:{seed:064x}")).unwrap(),
        )
        .unwrap()
    }

    /// The parents of each Step, and how many Steps were asked for.
    struct History {
        parents: BTreeMap<StepId, Vec<StepId>>,
        reads: usize,
    }
    impl History {
        fn new(steps: &[Step]) -> Self {
            let parents = |step: &Step| (step.id().clone(), step.parent_step_ids().to_vec());
            Self {
                parents: steps.iter().map(parents).collect(),
                reads: 0,
            }
        }
        fn parents_of(&mut self, id: &StepId) -> Result<Vec<StepId>, Infallible> {
            self.reads += 1;
            Ok(self.parents[id].clone())
        }
        fn merge_bases(&mut self, heads: &[StepId]) -> Vec<StepId> {
            let Ok(ancestry) = Ancestry::read(heads, |id| self.parents_of(id));
            let Ok(bases) = ancestry.merge_bases(|id| self.parents_of(id));
            bases
        }
    }

    #[test]
    fn a_shared_history_is_not_read_beyond_the_merge_base() {
        let mut steps = vec![step(&[], 0)];
        for seed in 1..2_000 {
            steps.push(step(&[steps.last().unwrap()], seed));
        }
        let base = steps.last().unwrap().clone();
        let left = step(&[&base], 5_000);
        let mut right = step(&[&base], 6_000);
        steps.push(left.clone());
        for seed in 6_001..6_010 {
            steps.push(right.clone());
            right = step(&[&right], seed);
        }
        steps.push(right.clone());

        let mut history = History::new(&steps);
        let heads = [left.id().clone(), right.id().clone()];
        assert_eq!(history.merge_bases(&heads), [base.id().clone()]);
        assert!(history.reads < 25, "{} Steps read", history.reads);
    }

    #[test]
    fn new_steps_are_found_without_reading_the_held_history() {
        let mut steps = vec![step(&[], 0)];
        for seed in 1..2_000 {
            steps.push(step(&[steps.last().unwrap()], seed));
        }
        let mut history = History::new(&steps);
        let ids: Vec<_> = steps.iter().map(|step| step.id().clone()).collect();
        let held = BTreeSet::from([ids[999].clone()]);
        let Ok(new) = steps_beyond(ids[1_999..].to_vec(), &held, |id| history.parents_of(id));
        assert_eq!(new, ids[1_000..]);
        assert_eq!(history.reads, 1_000);

        // With an older one too, a new Step is worth a bounded reading.
        history.reads = 0;
        let held = BTreeSet::from([ids[0].clone(), ids[1_998].clone()]);
        let Ok(new) = steps_beyond(ids[1_999..].to_vec(), &held, |id| history.parents_of(id));
        assert_eq!(new, ids[1_999..]);
        assert!(history.reads <= 1 + READS_PER_STEP);

        // A branch between two held Steps, near the older one.
        let branch = step(&[&steps[1_000]], 5_000);
        steps.push(branch.clone());
        let mut history = History::new(&steps);
        let held = BTreeSet::from([ids[990].clone(), ids[1_999].clone()]);
        let head = [branch.id().clone()];
        let Ok(new) = steps_beyond(head.to_vec(), &held, |id| history.parents_of(id));
        assert_eq!(new, head);
    }

    /// Numbers below a bound, always the same ones.
    fn random() -> impl FnMut(usize) -> usize {
        let mut random = 7_u64;
        move |bound| {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (random >> 33) as usize % bound
        }
    }
    fn any_history(below: &mut impl FnMut(usize) -> usize) -> Vec<Step> {
        let mut steps: Vec<Step> = Vec::new();
        for seed in 0..24 {
            let mut parents = BTreeMap::new();
            for _ in 0..below(4).min(steps.len()) {
                let parent = &steps[steps.len() - 1 - below(steps.len().min(6))];
                parents.insert(parent.id(), parent);
            }
            steps.push(step(&parents.into_values().collect::<Vec<_>>(), seed));
        }
        steps
    }

    #[test]
    fn new_steps_are_all_found_each_after_its_parents() {
        let mut below = random();
        for _ in 0..300 {
            let steps = any_history(&mut below);
            let mut some = |most: usize| -> BTreeSet<StepId> {
                (0..below(most + 1))
                    .map(|_| steps[below(steps.len())].id().clone())
                    .collect()
            };
            let (heads, held) = (Vec::from_iter(some(4)), some(4));
            let graph = StepDag::from_steps(&steps).unwrap();
            let includes =
                |head: &StepId, id: &StepId| head == id || graph.is_ancestor(id, head).unwrap();
            let expected: BTreeSet<_> = steps
                .iter()
                .map(Step::id)
                .filter(|id| heads.iter().any(|head| includes(head, id)))
                .filter(|id| !held.iter().any(|head| includes(head, id)))
                .cloned()
                .collect();

            let mut history = History::new(&steps);
            let Ok(new) = steps_beyond(heads.clone(), &held, |id| history.parents_of(id));
            for (position, id) in new.iter().enumerate() {
                let mut parents = history.parents[id].iter();
                assert!(parents.all(|p| !expected.contains(p) || new[..position].contains(p)));
            }
            assert_eq!(new.len(), expected.len());
            assert_eq!(BTreeSet::from_iter(new), expected);
        }
    }

    #[test]
    fn a_partial_reading_answers_as_the_complete_history() {
        let mut below = random();
        for _ in 0..300 {
            let steps = any_history(&mut below);
            let mut heads = BTreeSet::new();
            for _ in 0..1 + below(4) {
                heads.insert(steps[below(steps.len())].id().clone());
            }
            let heads: Vec<_> = heads.into_iter().collect();

            let graph = StepDag::from_steps(&steps).unwrap();
            let precedes = |a: &StepId, b: &StepId| graph.is_ancestor(a, b).unwrap();
            let is_common = |id: &StepId| heads.iter().all(|head| id == head || precedes(id, head));
            let common: BTreeSet<_> = steps
                .iter()
                .map(Step::id)
                .filter(|id| is_common(id))
                .collect();
            let maximal = |id: &&&StepId| !common.iter().any(|other| precedes(id, other));
            let bases: Vec<_> = common
                .iter()
                .filter(maximal)
                .map(|id| (*id).clone())
                .collect();

            let mut history = History::new(&steps);
            assert_eq!(history.merge_bases(&heads), bases);
            let Ok(ancestry) = Ancestry::read(&heads, |id| history.parents_of(id));
            for (a, b) in heads.iter().flat_map(|a| heads.iter().map(move |b| (a, b))) {
                assert_eq!(ancestry.precedes(a, b), precedes(a, b));
            }
        }
    }
}
