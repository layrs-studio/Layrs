//! What Trees put in a checkout, from metadata only: file bytes are verified
//! where they are used.
use super::{NativeClientError, Result};
use layrs_core::scm::{FileId, Tree, TreeEntry, TreeEntryTarget, TreeId, MAX_CHECKOUT_ENTRIES};
use layrs_store::scm::ScmReader;
use layrs_store_local::scm_v1::{
    checkout::{CheckoutProjectionContent, CheckoutProjectionEntry},
    NativeScmReader,
};
use layrs_weave::graph_merge::InstallationBundle;
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
};

const MAX_DEPTH: usize = 128;

/// Reads Trees and file lengths from the Store, and from a result that is not
/// in it yet.
pub(super) struct TreeProjector<'a> {
    reader: &'a NativeScmReader<'a>,
    proposed: HashMap<&'a TreeId, &'a Tree>,
    lengths: HashMap<FileId, u64>,
}

impl<'a> TreeProjector<'a> {
    pub(super) fn new(reader: &'a NativeScmReader<'a>) -> Self {
        Self {
            reader,
            proposed: HashMap::new(),
            lengths: HashMap::new(),
        }
    }

    pub(super) fn with_result(
        reader: &'a NativeScmReader<'a>,
        result: &'a InstallationBundle,
    ) -> Self {
        Self {
            reader,
            proposed: result.trees.iter().map(|tree| (tree.id(), tree)).collect(),
            lengths: result
                .file_manifests
                .iter()
                .map(|manifest| (manifest.file_id().clone(), manifest.byte_length()))
                .collect(),
        }
    }

    /// The entries that only one of two Trees holds, or holds otherwise: those
    /// of `old`, then those of `new`, each sorted by path. A folder equal in
    /// both is not read. Without `old`, everything `new` holds.
    pub(super) fn differences(
        &mut self,
        old: Option<&TreeId>,
        new: &TreeId,
    ) -> Result<[Vec<CheckoutProjectionEntry>; 2]> {
        let mut found = [Vec::new(), Vec::new()];
        if old == Some(new) {
            return Ok(found);
        }
        let mut pending = vec![(String::new(), [old.cloned(), Some(new.clone())], 0)];
        while let Some((folder, ids, depth)) = pending.pop() {
            if depth > MAX_DEPTH
                || found
                    .iter()
                    .any(|entries| entries.len() + pending.len() > MAX_CHECKOUT_ENTRIES)
            {
                return Err(NativeClientError::InvalidState(
                    "checkout projection exceeds limits",
                ));
            }
            let trees = [self.tree(&ids[0])?, self.tree(&ids[1])?];
            let mut folders = BTreeMap::<String, [Option<TreeId>; 2]>::new();
            for (side, tree) in trees.iter().enumerate() {
                let Some(tree) = tree else { continue };
                let entries = unlike(tree, trees[1 - side].as_deref());
                self.read_lengths(&entries)?;
                for entry in entries {
                    let path = match folder.as_str() {
                        "" => entry.name().as_str().to_owned(),
                        folder => format!("{folder}/{}", entry.name().as_str()),
                    };
                    if let TreeEntryTarget::Tree { tree_id } = entry.target() {
                        folders.entry(path).or_default()[side] = Some(tree_id.clone());
                    } else if let Some(content) = self.content(entry)? {
                        found[side].push(CheckoutProjectionEntry { path, content });
                    }
                }
            }
            pending.extend(
                folders
                    .into_iter()
                    .map(|(path, ids)| (path, ids, depth + 1)),
            );
        }
        for entries in &mut found {
            entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        Ok(found)
    }

    fn tree(&self, id: &Option<TreeId>) -> Result<Option<Cow<'a, Tree>>> {
        let Some(id) = id else { return Ok(None) };
        if let Some(tree) = self.proposed.get(id) {
            return Ok(Some(Cow::Borrowed(*tree)));
        }
        let stored = self.reader.get_tree(id)?;
        Ok(Some(Cow::Owned(
            stored.ok_or(NativeClientError::Missing("Tree"))?,
        )))
    }

    /// One query for the files of a folder, not one for each.
    fn read_lengths(&mut self, entries: &[&TreeEntry]) -> Result<()> {
        let unknown: Vec<&FileId> = entries
            .iter()
            .filter_map(|entry| entry.target().file_id())
            .filter(|file| !self.lengths.contains_key(file))
            .collect();
        if !unknown.is_empty() {
            self.lengths
                .extend(self.reader.file_lengths_metadata(unknown)?);
        }
        Ok(())
    }

    /// What `entry` puts in a checkout: nothing for a Tombstone.
    fn content(&self, entry: &TreeEntry) -> Result<Option<CheckoutProjectionContent>> {
        Ok(match entry.target() {
            TreeEntryTarget::File { file_id } => Some(CheckoutProjectionContent::File {
                file_id: file_id.clone(),
                byte_length: *self
                    .lengths
                    .get(file_id)
                    .ok_or(NativeClientError::Missing("File"))?,
                executable: entry.executable(),
            }),
            TreeEntryTarget::Symlink { symlink_id } => Some(CheckoutProjectionContent::Symlink {
                target: self
                    .reader
                    .get_symlink(symlink_id)?
                    .ok_or(NativeClientError::Missing("Symlink"))?
                    .target()
                    .to_owned(),
            }),
            TreeEntryTarget::Tree { .. } | TreeEntryTarget::Tombstone { .. } => None,
            TreeEntryTarget::Conflict { .. } => {
                return Err(NativeClientError::InvalidState(
                    "this Step has a conflict that is not resolved: `layrs weave conflicts --layer LAYER` lists those of a Layer",
                ))
            }
        })
    }
}

/// The entries of `tree` that `other` does not hold as they are.
fn unlike<'t>(tree: &'t Tree, other: Option<&Tree>) -> Vec<&'t TreeEntry> {
    tree.entries()
        .iter()
        .filter(|entry| {
            other.and_then(|other| other.entry_named(entry.name().as_str())) != Some(entry)
        })
        .collect()
}
