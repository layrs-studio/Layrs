//! What a side chose, and a merge over several bases would drop.
//!
//! These bases do not always tell what a side changed: one of them may have again what
//! another had replaced, and what a side chose since then looks like an old version. The
//! history tells it: where the result has what a base had, and not what a Step of one side
//! alone chose and this side still has, the file is a Conflict. A merge without a conflict
//! chooses nothing.
use super::text::is_mergeable;
use super::*;
use layrs_graph::scm::steps_beyond;
use layrs_lens_text::{Block, Piece, merge};
use std::cell::RefCell;
use std::rc::Rc;

type Paths = BTreeSet<RepoPath>;

/// A result with a change that it does not have, and as it is.
type Dropped = [Vec<u8>; 2];

/// The Steps that a side has beyond some bases, by the path that they touched.
type Beyond = Rc<BTreeMap<RepoPath, Vec<StepId>>>;

/// What the Steps have at one path.
struct Versions<'p> {
    planner: &'p Planner<'p>,
    path: &'p RepoPath,
    /// All the paths to look at: the history is read once for all.
    asked: &'p Paths,
    beyond: &'p RefCell<BTreeMap<(StepId, Vec<StepId>), Beyond>>,
    /// Whether each merge would have dropped a choice.
    whole: RefCell<BTreeMap<StepId, bool>>,
}

impl Planner<'_> {
    /// The paths where the result `root` drops what one of the `sides` chose.
    pub(super) fn overruled(&self, root: &TreeId, sides: &[StepId]) -> MergeResult<Paths> {
        let bases = &self.plan.merge_bases;
        let mut paths = Paths::new();
        if bases.len() > 1 {
            for side in each(sides, |side| self.root_of(side))? {
                // Elsewhere the result has all that this side changed since any of them.
                let mut changed = Paths::new();
                for base in each(bases, |base| self.root_of(base))? {
                    changed.extend(self.differing("", &[side.clone(), base], None)?);
                }
                let roots = [side, Some(root.clone())];
                paths.extend(self.differing("", &roots, Some(&changed))?);
            }
        }
        let beyond = RefCell::default();
        let is_overruled = |path: &&RepoPath| {
            let versions = Versions {
                planner: self,
                path,
                asked: &paths,
                beyond: &beyond,
                whole: RefCell::default(),
            };
            let drops = || -> MergeResult<bool> {
                let merged = self.lines_of(self.placed(root, path))?;
                let dropped = each(sides, |side| versions.drops(&merged, side, bases))?;
                Ok(dropped.contains(&true))
            };
            // What cannot be read may be a choice.
            let is_overruled = drops().unwrap_or(true);
            self.files.release();
            is_overruled
        };
        Ok(paths.iter().filter(is_overruled).cloned().collect())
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
            if inside.iter().any(Option::is_some) {
                paths.extend(self.differing(path.as_str(), &inside, asked)?);
            }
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

    /// The text of an entry, also of a Conflict by blocks. `None` if it has none.
    fn text_at(&self, entry: &TreeEntry) -> MergeResult<Option<Vec<u8>>> {
        if let Some(conflict) = entry.target().conflict_id() {
            if let Some(conflict) = self.plan.conflicts.get(conflict) {
                return conflict.text_as_base(&Files::new(&self.plan.files, None, usize::MAX));
            }
        }
        let text = self.as_base(entry)?;
        let Some(id) = text.as_ref().unwrap_or(entry).target().file_id() else {
            return Ok(None);
        };
        let bytes = match self.plan.files.get(id) {
            Some(bytes) => bytes.clone(),
            None => {
                if !self.files.has_room_for([id].into_iter())? {
                    self.files.release();
                }
                self.files.get(id, "File content ID mismatch")?.to_vec()
            }
        };
        Ok(Some(bytes).filter(|bytes| text.is_some() || is_mergeable(bytes)))
    }

    /// An entry as one text, to compare and merge all that it is by lines: whether it is
    /// there and executable, then its content, far enough for a change of one not to touch
    /// the other.
    fn lines_of(&self, entry: Option<&TreeEntry>) -> MergeResult<Vec<u8>> {
        let whole = format!("\0{:?}\n", entry.map(TreeEntry::target)).into_bytes();
        let mut lines = match entry {
            Some(entry) if !is_conflict(entry) => format!("\0{}\n", entry.executable()).into(),
            _ => whole.clone(),
        };
        lines.extend(b"\0 1\n\0 2\n\0 3\n\0 4\n");
        let text = entry.map(|entry| self.text_at(entry)).transpose()?;
        lines.extend(text.flatten().unwrap_or(whole));
        Ok(lines)
    }
}

/// Brings `sides` together over `base`, with what `conflict` gives where they conflict.
fn together(base: &[u8], sides: [&[u8]; 2], conflict: impl Fn(&Block) -> Vec<u8>) -> Vec<u8> {
    let mut text = vec![];
    for piece in merge(base, sides) {
        match piece {
            Piece::Merged { side, lines } => text.extend_from_slice(&sides[side][lines]),
            Piece::Conflict(block) => text.extend(conflict(&block)),
        }
    }
    text
}

/// `text` with what `other` changed since `base`, but where both changed it.
fn with_changes(base: &[u8], text: &[u8], other: &[u8]) -> Vec<u8> {
    let as_text = |block: &Block| text[block.sides[0].clone()].to_vec();
    together(base, [text, other], as_text)
}

/// `lines` where there was a change, in a form to compare: what they have elsewhere does
/// not count.
fn compared(lines: &[u8], [with, without]: &Dropped) -> Vec<u8> {
    together(lines, [with, without], |block| {
        let own = block.base.clone().unwrap_or(0..lines.len());
        [b"\0", &lines[own]].concat()
    })
}

fn each<I, T>(ids: &[I], read: impl Fn(&I) -> MergeResult<T>) -> MergeResult<Vec<T>> {
    ids.iter().map(read).collect()
}

impl Versions<'_> {
    fn lines_at(&self, step: &StepId) -> MergeResult<Vec<u8>> {
        let (mut folder, mut found) = (self.planner.root_of(step)?, None);
        for name in self.path.as_str().split('/') {
            let tree = folder.map(|id| self.planner.folder(&id)).transpose()?;
            found = tree.and_then(|tree| tree.entry_named(name).cloned());
            let target = found.as_ref().map(TreeEntry::target);
            folder = target.and_then(|target| target.tree_id().cloned());
        }
        self.planner.lines_of(found.as_ref())
    }

    /// Whether `merged` drops what `side` chose since the `bases`.
    fn drops(&self, merged: &[u8], side: &StepId, bases: &[StepId]) -> MergeResult<bool> {
        let has = self.lines_at(side)?;
        let mut dropped = vec![];
        for base in bases {
            let with = with_changes(&self.lines_at(base)?, merged, &has);
            if with != merged {
                dropped.push([with, merged.to_vec()]);
            }
        }
        if dropped.is_empty() {
            return Ok(false);
        }
        let beyond = self.beyond(side, bases)?;
        for step in beyond.get(self.path).into_iter().flatten() {
            if self.chose(step, &has, &dropped)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn beyond(&self, side: &StepId, bases: &[StepId]) -> MergeResult<Beyond> {
        let key = (side.clone(), bases.to_vec());
        if let Some(known) = self.beyond.borrow().get(&key) {
            return Ok(known.clone());
        }
        let mut beyond = BTreeMap::<_, Vec<_>>::new();
        let bases = bases.iter().cloned().collect();
        let parents_of = |id: &StepId| self.planner.parents_of(id);
        for step in steps_beyond(vec![side.clone()], &bases, parents_of)? {
            let mut roots = each(&parents_of(&step)?, |id| self.planner.root_of(id))?;
            // Before the first Step, there was nothing.
            roots.resize(roots.len().max(1), None);
            roots.push(self.planner.root_of(&step)?);
            let touched = self.planner.differing("", &roots, Some(self.asked))?;
            for path in touched {
                beyond.entry(path).or_default().push(step.clone());
            }
        }
        let beyond = Rc::new(beyond);
        self.beyond.borrow_mut().insert(key, beyond.clone());
        Ok(beyond)
    }

    /// Whether whoever made `step` wrote some of what a side `has` and was `dropped`, or
    /// settled a conflict on it: a merge of the parents does not give it.
    fn chose(&self, step: &StepId, has: &[u8], dropped: &[Dropped]) -> MergeResult<bool> {
        // Merged as bases are.
        let parents = self.planner.parents_of(step)?;
        let merge = MergeBases::of(parents, |id| self.planner.parents_of(id))?;
        let was_whole = self.was_whole(step, &merge)?;
        let own = self.lines_at(step)?;
        for change in dropped {
            let [own, side] = [&own, has].map(|lines| compared(lines, change));
            let others = match was_whole {
                true => each(&merge.steps, |parent| {
                    Ok(compared(&self.lines_at(parent)?, change))
                })?,
                false => vec![self.brought(&merge, |lines| compared(&lines, change))?],
            };
            // Would another version have become what the side has?
            let is_chosen = |other: &Vec<u8>| with_changes(&own, other, &side) != side;
            if others.iter().any(is_chosen) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the whole file was in conflict in the merge `step`, because it would have
    /// dropped a choice.
    fn was_whole(&self, step: &StepId, merge: &MergeBases) -> MergeResult<bool> {
        if let Some(known) = self.whole.borrow().get(step) {
            return Ok(*known);
        }
        let mut is_whole = false;
        if let Some(last) = merge.joins.last().filter(|last| last.bases.len() > 1) {
            let merged = self.brought(merge, |lines| lines)?;
            for side in &last.sides {
                is_whole = is_whole || self.drops(&merged, side, &last.bases)?;
            }
        }
        self.whole.borrow_mut().insert(step.clone(), is_whole);
        Ok(is_whole)
    }

    /// What `merge` gives of the lines that each Step has, `seen` so.
    fn brought(
        &self,
        merge: &MergeBases,
        seen: impl Fn(Vec<u8>) -> Vec<u8>,
    ) -> MergeResult<Vec<u8>> {
        let mut joined = BTreeMap::new();
        let held = |joined: &BTreeMap<&StepId, Vec<u8>>, step: Option<&StepId>| {
            let Some(step) = step else {
                return Ok(vec![]);
            };
            let known = joined.get(step).cloned();
            known.map_or_else(|| Ok(seen(self.lines_at(step)?)), Ok)
        };
        for join in &merge.joins {
            let base = held(&joined, join.walked.first())?;
            let [one, other] = [0, 1].map(|side| held(&joined, join.sides.get(side)));
            let conflict = |_: &Block| format!("\0\0{}\n", join.id).into_bytes();
            let lines = together(&base, [&one?, &other?], conflict);
            joined.insert(&join.id, lines);
        }
        held(&joined, merge.walked.last())
    }
}
