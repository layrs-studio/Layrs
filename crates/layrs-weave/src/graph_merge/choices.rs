//! What a side chose, and a merge would drop: the bases do not always tell what a side
//! changed. One may have again what another had replaced, and what a side chose since then
//! looks like an old version. The history tells it: where the result does not have what a
//! Step of one side alone chose, and that this side still has, the file is a Conflict. A
//! merge without a conflict chooses nothing.
use super::text::is_mergeable;
use super::*;
use layrs_graph::scm::steps_beyond;
use layrs_lens_text::{Block, Piece, changed_lines, changes_touch, merge};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

type Paths = BTreeSet<RepoPath>;
type Text = Vec<u8>;

/// The Steps that a side has beyond some bases, by the path that they touched.
type Beyond = Rc<BTreeMap<RepoPath, Vec<StepId>>>;

/// What the Steps have at one path.
struct PathHistory<'p> {
    planner: &'p Planner<'p>,
    path: &'p RepoPath,
    /// All the paths to look at: the history is read once for all.
    asked: &'p Paths,
    beyond: &'p RefCell<BTreeMap<(StepId, BTreeSet<StepId>), Beyond>>,
    /// Whether each merge would have dropped a choice.
    whole: RefCell<BTreeMap<StepId, bool>>,
}

impl Planner<'_> {
    /// The paths where the result `root` drops what one of the `sides` chose.
    pub(super) fn overruled(&self, root: &TreeId, sides: &[StepId]) -> MergeResult<Paths> {
        let bases = &self.plan.merge_bases;
        let (mut paths, mut overruled) = (Paths::new(), Paths::new());
        if bases.len() < 2 && self.objects.conflicts.is_empty() {
            return Ok(overruled);
        }
        for side in each(sides, |side| self.root_of(side))? {
            // Elsewhere the result has all that this side changed since any of them.
            let mut changed = Paths::new();
            for base in bases {
                changed.extend(self.differing("", &[side.clone(), self.root_of(base)?], None)?);
            }
            paths.extend(self.differing("", &[side, Some(root.clone())], Some(&changed))?);
        }
        let beyond = RefCell::default();
        for path in &paths {
            let history = PathHistory {
                planner: self,
                path,
                asked: &paths,
                beyond: &beyond,
                whole: RefCell::default(),
            };
            let is_dropped = any(sides.iter(), |side| {
                let merged = history.merged_for(side, self.placed(root, path))?;
                history.drops(&merged, side, bases)
            });
            self.files.release();
            // What is not there may be a choice.
            if matches!(is_dropped, Err(GraphMergeError::Missing(_))) || is_dropped? {
                overruled.insert(path.clone());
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
            // Those inside come right after a folder.
            let is_near = |next: &RepoPath| next.as_str().starts_with(path.as_str());
            if asked.is_some_and(|asked| !asked.range(&path..).next().is_some_and(is_near)) {
                continue;
            }
            let mut inside = vec![None; trees.len() - named.len()];
            inside.extend(named.iter().map(|entry| entry.target().tree_id().cloned()));
            let has_file = named.iter().any(|entry| entry.target().tree_id().is_none());
            paths.extend(self.differing(path.as_str(), &inside, asked)?);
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

    fn lines_of(&self, entry: Option<&TreeEntry>) -> MergeResult<Text> {
        let target = entry.map(TreeEntry::target);
        let whole = format!("\0{target:?}\n");
        let (mut text, mut bit) = (None, entry.map(TreeEntry::executable));
        if let Some(id) = target.and_then(|target| target.file_id()) {
            let known = self.plan.files.get(id).cloned();
            let read = || Ok(self.files.get_if_room(id)?.map(|bytes| bytes.to_vec()));
            text = known.map_or_else(read, |bytes| Ok(Some(bytes)))?;
            text = text.filter(|bytes| is_mergeable(bytes));
        } else if let Some(id) = target.and_then(|target| target.conflict_id()) {
            let known = self.objects.conflicts.get(id).cloned();
            let conflict = known.map_or_else(|| self.files.conflict(id), Ok)?;
            self.files.release();
            (text, bit) = conflict.file_with(None, self.files)?.unzip();
        }
        let bit = bit.map_or(whole.clone(), |bit| bit.to_string());
        Ok(in_lines(&bit, text.as_deref().unwrap_or(whole.as_bytes())))
    }
}

/// An entry as one text, to compare and merge all that it is by lines: whether it is there
/// and executable, then its content, far enough for a change of one not to touch the other.
fn in_lines(bit: &str, text: &[u8]) -> Text {
    let bit = format!("\0{bit}\n\0 1\n\0 2\n\0 3\n\0 4\n");
    [bit.as_bytes(), text].concat()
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
fn any<I: Iterator>(ids: I, is: impl Fn(I::Item) -> MergeResult<bool>) -> MergeResult<bool> {
    let mut known = ids.map(is);
    let found = known.find(|is| !matches!(is, Ok(false)));
    found.unwrap_or(Ok(false))
}

impl PathHistory<'_> {
    fn entry_at(&self, step: &StepId) -> MergeResult<Option<TreeEntry>> {
        let (mut folder, mut found) = (self.planner.root_of(step)?, None);
        for name in self.path.as_str().split('/') {
            let Some(id) = &folder else { return Ok(None) };
            found = self.planner.folder(id)?.entry_named(name).cloned();
            let target = found.as_ref().map(TreeEntry::target);
            folder = target.and_then(|target| target.tree_id().cloned());
        }
        Ok(found)
    }

    fn lines_at(&self, step: &StepId) -> MergeResult<Text> {
        self.planner.lines_of(self.entry_at(step)?.as_ref())
    }

    fn is_open(&self, step: &StepId) -> MergeResult<bool> {
        Ok(self.entry_at(step)?.as_ref().is_some_and(is_conflict))
    }

    /// The Steps that `step` comes from. Whoever settles a conflict comes after the Step
    /// that has it, and chooses between what that one merges.
    fn sources(&self, step: &StepId) -> MergeResult<Vec<StepId>> {
        let parents = self.planner.parents_of(step)?;
        match &parents[..] {
            [open] if self.is_open(open)? => self.sources(open),
            _ => Ok(parents),
        }
    }

    /// The lines of a merged entry, with those of `side` where it is in conflict.
    fn merged_for(&self, side: &StepId, entry: Option<&TreeEntry>) -> MergeResult<Text> {
        let plan = &self.planner.plan;
        let conflict = entry.and_then(|entry| plan.conflicts.get(entry.target().conflict_id()?));
        let Some(conflict) = conflict else {
            return self.planner.lines_of(entry);
        };
        match conflict.file_with(Some(side), &Files::new(&plan.files, None, usize::MAX))? {
            Some((text, bit)) => Ok(in_lines(&bit.to_string(), &text)),
            None => self.lines_at(side),
        }
    }

    /// Whether `merged` drops what `side` chose since the `bases`. One base tells all that
    /// was changed, but for a conflict in it: each side has settled that.
    fn drops(&self, merged: &[u8], side: &StepId, bases: &[StepId]) -> MergeResult<bool> {
        let is_open = any(bases.iter(), |base| self.is_open(base))?;
        if bases.len() < 2 && !is_open {
            return Ok(false);
        }
        let has = self.lines_at(side)?;
        let replaced = Replaced::new(&has, merged);
        let changed = |base| Ok(replaced.has_some_of(&self.lines_at(base)?, &has));
        if has == merged || !is_open && !any(bases.iter(), changed)? {
            return Ok(false);
        }
        let beyond = self.beyond(side, bases)?;
        let steps = beyond.get(self.path).into_iter().flatten();
        any(steps, |step| self.chose(step, &replaced))
    }

    fn beyond(&self, side: &StepId, bases: &[StepId]) -> MergeResult<Beyond> {
        let key = (side.clone(), bases.iter().cloned().collect());
        if let Some(known) = self.beyond.borrow().get(&key) {
            return Ok(known.clone());
        }
        let mut beyond = BTreeMap::<_, Vec<_>>::new();
        let parents_of = |id: &StepId| self.planner.parents_of(id);
        for step in steps_beyond(vec![side.clone()], &key.1, parents_of)? {
            let mut roots = each(&parents_of(&step)?, |id| self.planner.root_of(id))?;
            // Before the first Step, there was nothing.
            roots.resize(roots.len().max(1), None);
            roots.push(self.planner.root_of(&step)?);
            for path in self.planner.differing("", &roots, Some(self.asked))? {
                beyond.entry(path).or_default().push(step.clone());
            }
        }
        let beyond = Rc::new(beyond);
        self.beyond.borrow_mut().insert(key, beyond.clone());
        Ok(beyond)
    }

    /// Whether whoever made `step` wrote some of what is `replaced`, or settled a conflict
    /// on it: the parents, merged as bases are, do not give it.
    fn chose(&self, step: &StepId, replaced: &Replaced) -> MergeResult<bool> {
        let merge = MergeBases::of(self.sources(step)?, |id| self.planner.parents_of(id))?;
        let sides = &[0, 1][..merge.steps.len().clamp(1, 2)];
        let mut others = each(sides, |side| self.brought(&merge, *side))?;
        // The whole file was in conflict where the merge would have dropped a choice. Of more
        // than two, nothing tells what was.
        let whole = || match (&merge.steps[..], merge.joins.last()) {
            ([_, _], Some(last)) => any(last.sides.iter().zip(&others), |(side, merged)| {
                self.drops(merged, side, &last.bases)
            }),
            (steps, _) => Ok(steps.len() > 2),
        };
        let known = self.whole.borrow().get(step).copied();
        let is_whole = known.map_or_else(whole, Ok)?;
        self.whole.borrow_mut().insert(step.clone(), is_whole);
        if is_whole {
            others = each(&merge.steps, |parent| self.lines_at(parent))?;
        }
        let own = self.lines_at(step)?;
        let made = |other: &Text| *other != own && replaced.has_some_of(other, &own);
        Ok(others.iter().any(made))
    }

    /// What `merge` gives, with the version of this `side` where it is in conflict.
    fn brought(&self, merge: &MergeBases, side: usize) -> MergeResult<Text> {
        let mut joined = BTreeMap::new();
        let held = |joined: &BTreeMap<&StepId, Text>, step: Option<&StepId>| {
            let Some(step) = step else { return Ok(vec![]) };
            let known = joined.get(step).cloned();
            known.map_or_else(|| self.lines_at(step), Ok)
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
