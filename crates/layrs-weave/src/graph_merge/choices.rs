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

/// A result with a change that it does not have, and as it is.
type Dropped = [Vec<u8>; 2];

/// The Steps that a side has beyond some bases.
type Beyond = BTreeMap<(StepId, Vec<StepId>), Rc<[StepId]>>;

/// What the Steps have at one path.
struct Versions<'p> {
    planner: &'p Planner<'p>,
    path: &'p RepoPath,
    beyond: &'p RefCell<Beyond>,
    read: RefCell<BTreeMap<StepId, Option<TreeEntry>>>,
    /// Whether each merge would have dropped a choice.
    whole: RefCell<BTreeMap<StepId, bool>>,
}

impl Planner<'_> {
    /// The paths where the result `root` drops what one of the `sides` chose.
    pub(super) fn overruled(
        &self,
        root: &TreeId,
        sides: &[StepId],
    ) -> MergeResult<BTreeSet<RepoPath>> {
        let mut paths = BTreeSet::new();
        if self.plan.merge_bases.len() > 1 {
            let root = |side| self.objects.steps[side].root_tree_id();
            let roots = sides
                .iter()
                .map(|side| Some(&self.objects.trees[root(side)]));
            self.differing("", &roots.collect::<Vec<_>>(), &mut paths)?;
        }
        let beyond = RefCell::default();
        paths.retain(|path| {
            let merged = self.placed(root, path);
            let versions = Versions {
                planner: self,
                path,
                beyond: &beyond,
                read: RefCell::default(),
                whole: RefCell::default(),
            };
            let drops = |side| -> MergeResult<bool> {
                let is_same = versions.at(side)?.as_ref() == merged;
                let bases = &self.plan.merge_bases;
                Ok(!is_same && versions.drops(&self.lines_of(merged)?, side, bases)?)
            };
            // What cannot be read may be a choice.
            sides.iter().any(|side| drops(side).unwrap_or(true))
        });
        Ok(paths)
    }

    /// Adds the paths, but those of folders, where `folders` do not all have the same.
    fn differing(
        &self,
        prefix: &str,
        folders: &[Option<&Tree>],
        paths: &mut BTreeSet<RepoPath>,
    ) -> MergeResult<()> {
        let names = folders.iter().flatten().flat_map(|tree| tree.entries());
        for name in names.map(TreeEntry::name).collect::<BTreeSet<_>>() {
            let entries = folders
                .iter()
                .map(|tree| (*tree)?.entry_named(name.as_str()));
            let entries: Vec<_> = entries.collect();
            if entries.iter().all(|entry| *entry == entries[0]) {
                continue;
            }
            let path = joined(prefix, name.as_str());
            let ids = entries.iter().map(|entry| (*entry)?.target().tree_id());
            let inside: Vec<_> = ids.map(|id| Some(&self.objects.trees[id?])).collect();
            if inside.iter().any(Option::is_some) {
                self.differing(&path, &inside, paths)?;
            }
            if entries.iter().flatten().count() > inside.iter().flatten().count() {
                paths.insert(RepoPath::parse(&path).map_err(invalid)?);
            }
        }
        Ok(())
    }

    fn parents_of(&self, id: &StepId) -> MergeResult<Vec<StepId>> {
        Ok(self.step(id)?.parent_step_ids().to_vec())
    }

    fn step(&self, id: &StepId) -> MergeResult<Step> {
        let known = self.objects.steps.get(id).cloned();
        known.map_or_else(|| self.files.step(id), Ok)
    }

    fn entry_named(&self, folder: &TreeId, name: &str) -> MergeResult<Option<TreeEntry>> {
        Ok(match self.objects.trees.get(folder) {
            Some(tree) => tree.entry_named(name).cloned(),
            None => self.files.tree(folder)?.entry_named(name).cloned(),
        })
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
            None => self.files.get(id, "File content ID mismatch")?.to_vec(),
        };
        Ok(Some(bytes).filter(|bytes| text.is_some() || is_mergeable(bytes)))
    }

    /// An entry as one text, to compare and merge all that it is by lines: whether it is
    /// there and executable, then its content, far enough for a change of one not to touch
    /// the other.
    fn lines_of(&self, entry: Option<&TreeEntry>) -> MergeResult<Vec<u8>> {
        let whole = format!("\0{:?}\n", entry.map(TreeEntry::target)).into_bytes();
        let mode = match entry.is_some_and(is_conflict) {
            true => whole.clone(),
            false => format!("\0{:?}\n", entry.map(TreeEntry::executable)).into_bytes(),
        };
        let between = b"\0 1\n\0 2\n\0 3\n\0 4\n".to_vec();
        let text = entry.map(|entry| self.text_at(entry)).transpose()?;
        self.files.release();
        Ok([mode, between, text.flatten().unwrap_or(whole)].concat())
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

fn each<T>(steps: &[StepId], read: impl Fn(&StepId) -> MergeResult<T>) -> MergeResult<Vec<T>> {
    steps.iter().map(read).collect()
}

impl Versions<'_> {
    fn at(&self, step: &StepId) -> MergeResult<Option<TreeEntry>> {
        if let Some(entry) = self.read.borrow().get(step) {
            return Ok(entry.clone());
        }
        let mut folder = Some(self.planner.step(step)?.root_tree_id().clone());
        let mut found = None;
        for name in self.path.as_str().split('/') {
            let named = folder.map(|folder| self.planner.entry_named(&folder, name));
            found = named.transpose()?.flatten();
            let target = found.as_ref().map(TreeEntry::target);
            folder = target.and_then(|target| target.tree_id().cloned());
        }
        self.read.borrow_mut().insert(step.clone(), found.clone());
        Ok(found)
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
        let key = (side.clone(), bases.to_vec());
        if !self.beyond.borrow().contains_key(&key) {
            let bases = bases.iter().cloned().collect();
            let parents_of = |id: &StepId| self.planner.parents_of(id);
            let beyond = steps_beyond(vec![side.clone()], &bases, parents_of)?;
            self.beyond.borrow_mut().insert(key.clone(), beyond.into());
        }
        let beyond = self.beyond.borrow()[&key].clone();
        for step in beyond.iter() {
            if self.chose(step, &has, &dropped)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether whoever made `step` wrote some of what a side `has` and was `dropped`, or
    /// settled a conflict on it: a merge of the parents does not give it.
    fn chose(&self, step: &StepId, has: &[u8], dropped: &[Dropped]) -> MergeResult<bool> {
        let parents = self.planner.parents_of(step)?;
        let (entry, had) = (self.at(step)?, each(&parents, |parent| self.at(parent))?);
        if !had.is_empty() && had.iter().all(|had| *had == entry) {
            return Ok(false);
        }
        // Merged as bases are.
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

    fn lines_at(&self, step: &StepId) -> MergeResult<Vec<u8>> {
        self.planner.lines_of(self.at(step)?.as_ref())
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
