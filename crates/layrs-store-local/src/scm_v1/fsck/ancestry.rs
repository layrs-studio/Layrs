//! Walks over the parents of Steps, or of Operations.
use super::records::{Number, Records};
use std::collections::HashSet;

/// The most records the walks of one graph visit. A real history takes a few for
/// each Operation; a forged one, where each walk crosses all of it, must end.
const MAX_VISITS: u64 = 1 << 32;

/// Depths a record has before its parents have theirs, and on a cycle or after
/// one.
const UNPLACED: u32 = u32::MAX - 1;
const CYCLIC: u32 = u32::MAX;

/// The records of one kind that name parents of the same kind.
pub(super) struct Ancestry<'a> {
    records: &'a Records,
    code: u8,
    /// How far each record is from the start of its history: every parent is
    /// nearer, so a walk ends at the depth of what it looks for.
    depths: Vec<u32>,
    /// Whether an ancestor could not be read: what a record does not reach is
    /// then unknown.
    incomplete: Vec<bool>,
    /// The last walk that met each record.
    met: Vec<u32>,
    walk: u32,
    visits_left: u64,
}

impl<'a> Ancestry<'a> {
    pub(super) fn new(records: &'a Records, code: u8) -> Self {
        let mut ancestry = Self {
            records,
            code,
            depths: vec![UNPLACED; records.len()],
            incomplete: vec![false; records.len()],
            met: vec![0; records.len()],
            walk: 0,
            visits_left: MAX_VISITS,
        };
        for number in records.all().filter(|number| records.code(*number) == code) {
            ancestry.place(number);
        }
        ancestry
    }

    fn parents(&self, number: Number) -> impl Iterator<Item = Number> + use<'a> {
        let (records, code) = (self.records, self.code);
        records
            .names(number)
            .filter(move |parent| records.code(*parent) == code)
    }

    /// Gives a record its depth, once its ancestors have theirs. One met again
    /// before that is on a cycle.
    fn place(&mut self, number: Number) {
        let mut pending = vec![(number, false)];
        while let Some((number, parents_placed)) = pending.pop() {
            let at = number as usize;
            if parents_placed {
                let deepest = self
                    .parents(number)
                    .map(|parent| self.depths[parent as usize]);
                self.depths[at] = match deepest.max() {
                    Some(CYCLIC) => CYCLIC,
                    Some(depth) => depth + 1,
                    None => 0,
                };
                self.incomplete[at] = !self.records.is_sound(number)
                    || self
                        .parents(number)
                        .any(|parent| self.incomplete[parent as usize]);
            } else if self.depths[at] == UNPLACED {
                self.depths[at] = CYCLIC;
                pending.push((number, true));
                pending.extend(self.parents(number).map(|parent| (parent, false)));
            }
        }
    }

    /// The records on a cycle or after one.
    pub(super) fn cyclic(&self) -> impl Iterator<Item = Number> + '_ {
        self.records
            .all()
            .filter(|number| self.depths[*number as usize] == CYCLIC)
    }

    pub(super) fn is_incomplete(&self, number: Number) -> bool {
        self.incomplete[number as usize]
    }

    /// Those of `wanted` that no record of `from` is or descends from; none once
    /// the walks visited too many records.
    pub(super) fn unreached(
        &mut self,
        from: impl IntoIterator<Item = Number>,
        wanted: impl IntoIterator<Item = Number>,
    ) -> Option<HashSet<Number>> {
        let mut wanted: HashSet<Number> = wanted.into_iter().collect();
        let depth = |number: &Number| self.depths[*number as usize];
        let nearest = wanted.iter().map(depth).min().unwrap_or(CYCLIC);
        self.walk += 1;
        let mut pending: Vec<Number> = from.into_iter().collect();
        while let Some(number) = pending.pop() {
            let at = number as usize;
            if wanted.is_empty() {
                break;
            }
            if self.depths[at] < nearest || self.met[at] == self.walk {
                continue;
            }
            self.met[at] = self.walk;
            self.visits_left = self.visits_left.checked_sub(1)?;
            wanted.remove(&number);
            pending.extend(self.parents(number));
        }
        Some(wanted)
    }

    /// Those of `heads` that are an ancestor of another; none once the walks
    /// visited too many records.
    pub(super) fn ancestors_among(&mut self, heads: &[Number]) -> Option<Vec<Number>> {
        let parents: Vec<Number> = heads.iter().flat_map(|head| self.parents(*head)).collect();
        let apart = self.unreached(parents, heads.iter().copied())?;
        let reached = heads.iter().filter(|head| !apart.contains(head));
        Some(reached.copied().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scm_v1::cas::OPERATION_KIND;

    /// Operations numbered from 0, each with its parents.
    fn history(parents: &[&[Number]]) -> Records {
        let mut records = Records::default();
        for number in 0..parents.len() {
            let number = records.history_number(OPERATION_KIND, &number.to_string());
            records.mark_sound(number);
        }
        for (number, parents) in parents.iter().enumerate() {
            for parent in *parents {
                records.add_name(number as Number, *parent);
            }
        }
        records.seal();
        records
    }

    #[test]
    fn a_walk_finds_ancestors_and_heads_that_are_not_apart() {
        // 0 - 1 - 2 - 4, and 3 from 1.
        let records = history(&[&[], &[0], &[1], &[1], &[2]]);
        let mut ancestry = Ancestry::new(&records, OPERATION_KIND);
        assert_eq!(ancestry.unreached([4], [0, 2, 3]), Some([3].into()));
        assert_eq!(ancestry.unreached([4], [4]), Some([].into()));
        assert_eq!(ancestry.ancestors_among(&[3, 4]), Some(vec![]));
        assert_eq!(ancestry.ancestors_among(&[1, 3, 4]), Some(vec![1]));
        assert_eq!(ancestry.cyclic().count(), 0);
    }

    #[test]
    fn a_cycle_holds_its_descendants_and_ends_every_walk() {
        // 1 and 2 name each other; 3 comes after them; 0 before.
        let records = history(&[&[], &[0, 2], &[1], &[2]]);
        let mut ancestry = Ancestry::new(&records, OPERATION_KIND);
        assert_eq!(ancestry.cyclic().collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(ancestry.unreached([3], [0, 1]), Some([].into()));
    }

    #[test]
    fn walks_stop_at_their_bound() {
        let records = history(&[&[], &[0], &[1], &[2]]);
        let mut ancestry = Ancestry::new(&records, OPERATION_KIND);
        ancestry.visits_left = 5;
        assert_eq!(ancestry.unreached([3], [0]), Some([].into()));
        assert_eq!(ancestry.unreached([3], [0]), None);
    }
}
