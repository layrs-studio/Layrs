//! What a side chose, and a merge would drop: the bases do not always tell what a side
//! changed. One may have again what another had replaced, and what a side chose since then
//! looks like an old version. The history tells it: where the result does not have what a
//! Step beyond the bases chose, and that its side still has, the file is a Conflict. A
//! merge without a conflict chooses nothing.
use super::text::is_mergeable;
use super::*;
use layrs_graph::scm::steps_beyond;
use layrs_lens_text::{Block, Piece, changed_lines, changes_touch, merge};
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;

type Paths = BTreeSet<RepoPath>;
type Text = Vec<u8>;

/// The Steps that a side has beyond the bases, by the path that they touched.
type Beyond = BTreeMap<RepoPath, Vec<StepId>>;

/// What the Steps have at one path.
struct PathHistory<'p> {
    planner: &'p Planner<'p>,
    path: &'p RepoPath,
    side: &'p StepId,
    /// All the paths to look at: the history is read once for all.
    asked: &'p Paths,
    beyond: &'p OnceCell<Beyond>,
}

impl Planner<'_> {
    /// The paths where the result `root` drops what one of the `sides` chose.
    pub(super) fn overruled(&self, root: &TreeId, sides: &[StepId]) -> MergeResult<Paths> {
        let mut overruled = Paths::new();
        if !self.join && self.plan.merge_bases.len() < 2 && self.objects.conflicts.is_empty() {
            return Ok(overruled);
        }
        for side in sides {
            let paths = self.differing("", &[self.root_of(side)?, Some(root.clone())], None)?;
            let beyond = OnceCell::new();
            for path in &paths - &overruled {
                let history = PathHistory {
                    planner: self,
                    path: &path,
                    side,
                    asked: &paths,
                    beyond: &beyond,
                };
                let is_dropped = history.drops(self.placed(root, &path));
                self.files.release();
                // What is not there may be a choice.
                if matches!(is_dropped, Err(GraphMergeError::Missing(_))) || is_dropped? {
                    overruled.insert(path);
                }
            }
        }
        Ok(overruled)
    }

    /// The paths, but those of folders, that are not the same in all `folders`, which are at
    /// `prefix`. With `asked`, looks only for those paths.
    fn differing(
        &self,
        prefix: &str,
        folders: &[Option<TreeId>],
        asked: Option<&Paths>,
    ) -> MergeResult<Paths> {
        let mut paths = Paths::new();
        let read = |id: &Option<_>| id.as_ref().map(|id| self.folder(id)).transpose();
        let trees = each(folders, read)?;
        let entries = trees.iter().flatten().flat_map(|tree| tree.entries());
        let mut entries: Vec<_> = entries.collect();
        entries.sort_by_key(|entry| entry.name());
        for named in entries.chunk_by(|one, other| one.name() == other.name()) {
            if named.len() == trees.len() && named.iter().all(|entry| *entry == named[0]) {
                continue;
            }
            let path = joined(prefix, named[0].name().as_str());
            let path = RepoPath::parse(path).map_err(invalid)?;
            // It, and those inside.
            let is_near = |next: &&RepoPath| next.as_str().starts_with(path.as_str());
            let is_in = |next: &&RepoPath| Path::new(next.as_str()).starts_with(path.as_str());
            let near = asked.map(|asked| asked.range(&path..).take_while(is_near).filter(is_in));
            let near = near.map(Vec::from_iter);
            if near.as_ref().is_some_and(Vec::is_empty) {
                continue;
            }
            let mut inside = vec![None; trees.len() - named.len()];
            inside.extend(named.iter().map(|entry| entry.target().tree_id().cloned()));
            paths.extend(self.differing(path.as_str(), &inside, asked)?);
            if named.iter().any(|entry| is_conflict(entry)) {
                // It is one on all that is inside.
                paths.extend(near.into_iter().flatten().cloned());
            }
            let has_file = named.iter().any(|entry| entry.target().tree_id().is_none());
            if asked.map_or(has_file, |asked| asked.contains(&path)) {
                paths.insert(path);
            }
        }
        Ok(paths)
    }

    fn step(&self, id: &StepId) -> MergeResult<Step> {
        let known = self.objects.steps.get(id).cloned();
        known.map_or_else(|| self.files.step(id), Ok)
    }

    fn parents_of(&self, id: &StepId) -> MergeResult<Vec<StepId>> {
        Ok(self.step(id)?.parent_step_ids().to_vec())
    }

    fn root_of(&self, id: &StepId) -> MergeResult<Option<TreeId>> {
        Ok(Some(self.step(id)?.root_tree_id().clone()))
    }

    fn folder(&self, id: &TreeId) -> MergeResult<Rc<Tree>> {
        let known = self.objects.trees.get(id).or(self.plan.trees.get(id));
        self.files.tree(id, known)
    }

    /// The Conflict that an entry of the history is, with room for its text.
    fn conflict_in(&self, entry: Option<&TreeEntry>) -> MergeResult<Option<PlannedConflict>> {
        let Some(id) = entry.and_then(|entry| entry.target().conflict_id()) else {
            return Ok(None);
        };
        self.files.release();
        let (input, merged) = (&self.objects.conflicts, &self.plan.conflicts);
        let known = input.get(id).or(merged.get(id)).cloned();
        known.map_or_else(|| self.files.conflict(id), Ok).map(Some)
    }
}

/// Brings `sides` together over `base`, with what `conflict` gives where they conflict.
fn together(base: &[u8], sides: [&[u8]; 2], conflict: impl Fn(&Block) -> Text) -> Text {
    let mut text = vec![];
    for piece in merge(base, sides) {
        match piece {
            Piece::Merged { side, lines } => text.extend_from_slice(&sides[side][lines]),
            Piece::Conflict(block) => text.extend(conflict(&block)),
        }
    }
    text
}

fn lines(text: &[u8]) -> impl Iterator<Item = &[u8]> {
    text.split_inclusive(|byte| *byte == b'\n')
}

/// What a merge replaces of what a side has.
struct Replaced<'t> {
    has: &'t [u8],
    places: Vec<Range<usize>>,
    /// The lines that only one of both has, and whether it is the side.
    lines: HashMap<&'t [u8], bool>,
}

impl<'t> Replaced<'t> {
    fn new(has: &'t [u8], merged: &'t [u8]) -> Self {
        let [own, new] = [has, merged].map(|text| lines(text).collect::<HashSet<_>>());
        let changed = own.symmetric_difference(&new);
        let lines = changed.map(|line| (*line, own.contains(line))).collect();
        let places = changed_lines(has, merged);
        Self { has, places, lines }
    }

    /// Whether both texts have those lines, and what the side has there and beside, alike.
    fn is_far_from(&self, texts: [&[u8]; 2]) -> bool {
        let has: Vec<_> = lines(self.has).collect();
        let beside = |at: &Range<usize>| has[at.start.max(1) - 1..].iter().take(at.len() + 2);
        let near = self.places.iter().flat_map(beside).chain(self.lines.keys());
        let near: HashSet<_> = near.collect();
        let is_near = |(one, next): &(&[u8], &[u8])| near.contains(one) || near.contains(next);
        let [before, own] = texts.map(|text| lines(text).zip(lines(text).skip(1)).filter(is_near));
        before.eq(own)
    }

    /// Whether the change of `before` to `own`, which the side has, made some of it, or what
    /// is beside. The place of a line that was moved, or is there twice, is not sure: it
    /// counts wherever it is.
    fn has_some_of(&self, before: &[u8], own: &[u8]) -> bool {
        let replaced = |line: &&[u8]| self.lines.contains_key(line);
        let texts = [before, own].map(|text| lines(text).filter(replaced));
        let [old, new] = texts.map(HashSet::<_>::from_iter);
        let mut changed = new.symmetric_difference(&old);
        if changed.any(|line| new.contains(line) == self.lines[line]) {
            return true;
        }
        // What the side would have without that change.
        let old = |block: &Block| before[block.sides[0].clone()].to_vec();
        let without = together(own, [before, self.has], old);
        changes_touch(&changed_lines(self.has, &without), &self.places)
    }
}

fn each<I, T>(ids: &[I], read: impl Fn(&I) -> MergeResult<T>) -> MergeResult<Vec<T>> {
    ids.iter().map(read).collect()
}

/// Whether one of them `is`, read up to this one.
fn any<I>(ids: impl Iterator<Item = I>, is: impl Fn(I) -> MergeResult<bool>) -> MergeResult<bool> {
    let found = ids.map(is).find(|is| !matches!(is, Ok(false)));
    found.unwrap_or(Ok(false))
}

impl PathHistory<'_> {
    /// What `step` has, or the Conflict that it has above.
    fn entry_at(&self, step: &StepId) -> MergeResult<Option<TreeEntry>> {
        let (mut folder, mut found) = (self.planner.root_of(step)?, None);
        for name in self.path.as_str().split('/') {
            let Some(id) = &folder else {
                return Ok(found.filter(is_conflict));
            };
            found = self.planner.folder(id)?.entry_named(name).cloned();
            let target = found.as_ref().map(TreeEntry::target);
            folder = target.and_then(|target| target.tree_id().cloned());
        }
        Ok(found)
    }

    /// An entry as one text, to compare and merge all that it is by lines: whether it is there
    /// and executable, then its content, far enough for a change of one not to touch the other.
    /// With a `side`, what is in conflict is as this one has it.
    fn lines_of(&self, entry: Option<&TreeEntry>, side: Option<&StepId>) -> MergeResult<Text> {
        let (planner, target) = (self.planner, entry.map(TreeEntry::target));
        let whole = format!("\0{target:?}\n");
        let (mut text, mut bit) = (None, entry.map(TreeEntry::executable));
        if let Some(id) = target.and_then(|target| target.file_id()) {
            let known = planner.plan.files.get(id).cloned();
            let read = || Ok(planner.files.get_if_room(id)?.map(|bytes| bytes.to_vec()));
            text = known.map_or_else(read, |bytes| Ok(Some(bytes)))?;
            text = text.filter(|bytes| is_mergeable(bytes));
        } else if let Some(conflict) = planner.conflict_in(entry)? {
            let merged = Files::new(&planner.plan.files, None, usize::MAX);
            let is_merged = planner.plan.conflicts.contains_key(&conflict.id());
            let files = if is_merged { &merged } else { planner.files };
            (text, bit) = conflict.file_with(side, files)?.unzip();
            if let (None, Some(side)) = (&text, side) {
                return self.lines_of(self.entry_at(side)?.as_ref(), None);
            }
        }
        let bit = bit.map_or(whole.clone(), |bit| bit.to_string());
        let bit = format!("\0{bit}\n\0 1\n\0 2\n\0 3\n\0 4\n");
        Ok([bit.as_bytes(), text.as_deref().unwrap_or(whole.as_bytes())].concat())
    }

    /// Whether a merge to this entry drops what the side chose since the bases. One base tells
    /// all that was changed, but for a conflict in it: each side has settled that. With many
    /// heads, one may have written alone what a base has from another.
    fn drops(&self, merged: Option<&TreeEntry>) -> MergeResult<bool> {
        let is_open = |entry| self.planner.is_undecided(entry);
        let is_left = || Ok(merged.is_some_and(is_open) || !self.beyond()?.contains_key(self.path));
        if self.planner.join && is_left()? {
            return Ok(false);
        }
        let bases = each(&self.planner.plan.merge_bases, |base| self.entry_at(base))?;
        let has = self.entry_at(self.side)?;
        let is_told = !self.planner.join && !bases.iter().flatten().any(is_conflict);
        if is_told && (bases.len() < 2 || bases.iter().all(|base| *base == has)) {
            return Ok(false);
        }
        let has = self.lines_of(has.as_ref(), None)?;
        let merged = self.lines_of(merged, Some(self.side))?;
        let replaced = Replaced::new(&has, &merged);
        let base = |base: &Option<_>| self.lines_of(base.as_ref(), None);
        let changed = |from| Ok(replaced.has_some_of(&base(from)?, &has));
        if is_told && !any(bases.iter(), changed)? {
            return Ok(false);
        }
        let steps = self.beyond()?.get(self.path).into_iter().flatten();
        any(steps, |step| self.chose(step, &replaced))
    }

    fn beyond(&self) -> MergeResult<&Beyond> {
        if let Some(known) = self.beyond.get() {
            return Ok(known);
        }
        let mut beyond = Beyond::new();
        let bases = self.planner.plan.merge_bases.iter().cloned().collect();
        let parents_of = |id: &StepId| self.planner.parents_of(id);
        for step in steps_beyond(vec![self.side.clone()], &bases, parents_of)? {
            let mut roots = each(&parents_of(&step)?, |id| self.planner.root_of(id))?;
            // Before the first Step, there was nothing.
            roots.resize(roots.len().max(1), None);
            roots.push(self.planner.root_of(&step)?);
            for path in self.planner.differing("", &roots, Some(self.asked))? {
                beyond.entry(path).or_default().push(step.clone());
            }
        }
        Ok(self.beyond.get_or_init(|| beyond))
    }

    /// Whether whoever made `step` wrote some of what is `replaced`, or settled a conflict
    /// on it: one of the versions that were there before does not have it.
    fn chose(&self, step: &StepId, replaced: &Replaced) -> MergeResult<bool> {
        let entry = self.entry_at(step)?;
        let left = self.planner.conflict_in(entry.as_ref())?;
        if left.is_some_and(|open| open.is_whole()) {
            return Ok(false);
        }
        let own = self.lines_of(entry.as_ref(), None)?;
        let made = |other: Text| {
            let is_far = self.planner.join && replaced.is_far_from([&other, &own]);
            Ok(!is_far && other != own && replaced.has_some_of(&other, &own))
        };
        let parents = self.planner.parents_of(step)?;
        let [parent] = &parents[..] else {
            // Merged as bases are.
            let merge = MergeBases::of(&[], parents, |id| self.planner.parents_of(id))?;
            return any(0..2, |side| made(self.brought(&merge, side)?));
        };
        let before = self.entry_at(parent)?;
        let Some(open) = self.planner.conflict_in(before.as_ref())? else {
            return made(self.lines_of(before.as_ref(), None)?);
        };
        let version = |side| self.lines_of(before.as_ref(), Some(side));
        any(open.sides()?.iter(), |side| made(version(side)?))
    }

    /// What `merge` gives, with the version of this `side` where it is in conflict.
    fn brought(&self, merge: &MergeBases, side: usize) -> MergeResult<Text> {
        let mut joined = BTreeMap::new();
        let held = |joined: &BTreeMap<&StepId, Text>, step: Option<&StepId>| {
            let Some(step) = step else { return Ok(vec![]) };
            let known = joined.get(step).cloned();
            known.map_or_else(|| self.lines_of(self.entry_at(step)?.as_ref(), None), Ok)
        };
        for join in &merge.joins {
            let base = held(&joined, join.walked.first())?;
            let sides = each(&join.sides, |side| held(&joined, Some(side)))?;
            let is_last = Some(&join.id) == merge.walked.last();
            let lines = together(&base, [&sides[0], &sides[1]], |block| match is_last {
                true => sides[side][block.sides[side].clone()].to_vec(),
                false => format!("\0\0{}\n", join.id).into_bytes(),
            });
            joined.insert(&join.id, lines);
        }
        held(&joined, merge.walked.last())
    }
}
