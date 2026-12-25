//! The snapshot of a capture whose base Tree is known: only the folders that
//! changed, and those above them, are built.
use super::*;
use layrs_store_local::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use std::{cmp::Ordering, collections::BTreeSet};

/// The folder of a checkout path (`""` at the root), and its name there.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The folders where two sorted projections differ, with those above them.
fn changed_folders<'a>(
    base: &'a [CheckoutProjectionEntry],
    entries: &'a [CheckoutProjectionEntry],
) -> BTreeSet<&'a str> {
    let mut changed = BTreeSet::new();
    let (mut left, mut right) = (base.iter().peekable(), entries.iter().peekable());
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => return changed,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(old), Some(new)) => old.path.cmp(&new.path),
        };
        let old = order.is_le().then(|| left.next()).flatten();
        let new = order.is_ge().then(|| right.next()).flatten();
        if old.map(|entry| &entry.content) == new.map(|entry| &entry.content) {
            continue;
        }
        let mut path = new.or(old).map_or("", |entry| &entry.path);
        // A folder already there has the ones above it there.
        while !path.is_empty() && changed.insert(split(path).0) {
            path = split(path).0;
        }
    }
}

struct ChangedFolders<'a> {
    /// The files and the symlinks of each changed folder.
    leaves: BTreeMap<&'a str, Vec<&'a CheckoutProjectionEntry>>,
    /// The names of its subfolders.
    folders: BTreeMap<&'a str, BTreeSet<&'a str>>,
    changed: BTreeSet<&'a str>,
    manifests: BTreeMap<FileId, FileManifest>,
    read_tree: &'a mut dyn FnMut(&TreeId) -> Result<Tree>,
    objects: BTreeMap<String, CanonicalObject>,
    /// The chunks the manifests of `objects` name.
    chunks: BTreeSet<ChunkId>,
}

impl<'a> ChangedFolders<'a> {
    fn add(&mut self, entry: &'a CheckoutProjectionEntry) {
        let mut folder = split(&entry.path).0;
        if self.changed.contains(folder) {
            self.leaves.entry(folder).or_default().push(entry);
        }
        while !folder.is_empty() {
            let (parent, name) = split(folder);
            if self.changed.contains(parent)
                && !self.folders.entry(parent).or_default().insert(name)
            {
                break;
            }
            folder = parent;
        }
    }

    fn object(&mut self, object: CanonicalObject) {
        self.objects
            .entry(object.object_id().as_str().to_owned())
            .or_insert(object);
    }

    /// Builds the changed folder `path`, whose Tree was `base`.
    fn build(&mut self, path: &str, base: Option<&TreeId>) -> Result<TreeId> {
        let mut children = Vec::new();
        for entry in self.leaves.remove(path).unwrap_or_default() {
            children.push(self.leaf(entry)?);
        }
        let folders = self.folders.remove(path).unwrap_or_default();
        let base = match base {
            Some(base) if !folders.is_empty() => Some((self.read_tree)(base)?),
            _ => None,
        };
        for name in folders {
            let base = base
                .as_ref()
                .and_then(|tree| tree.entry_named(name)?.target().tree_id());
            let path = if path.is_empty() {
                name.to_owned()
            } else {
                format!("{path}/{name}")
            };
            let tree = if self.changed.contains(path.as_str()) {
                self.build(&path, base)?
            } else {
                base.cloned().ok_or(NativeClientError::InvalidState(
                    "an unchanged folder is missing from its base Tree",
                ))?
            };
            children.push(TreeEntry::new(
                RepoPathComponent::parse(name)?,
                TreeEntryTarget::tree(tree),
                false,
            ));
        }
        let tree = Tree::new(children)?;
        let id = tree.id().clone();
        self.object(CanonicalObject::Tree(tree));
        Ok(id)
    }

    fn leaf(&mut self, entry: &CheckoutProjectionEntry) -> Result<TreeEntry> {
        let (target, executable) = match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => {
                if let Some(manifest) = self.manifests.get(file_id).cloned() {
                    if manifest.byte_length() != *byte_length {
                        return Err(NativeClientError::InvalidState(
                            "streamed file length changed",
                        ));
                    }
                    let chunks = manifest.chunks().iter();
                    self.chunks.extend(chunks.map(|c| c.chunk_id().clone()));
                    self.object(CanonicalObject::FileManifest(manifest));
                }
                (TreeEntryTarget::file(file_id.clone()), *executable)
            }
            CheckoutProjectionContent::Symlink { target } => {
                let link = Symlink::new(target)?;
                let id = link.id().clone();
                self.object(CanonicalObject::Symlink(link));
                (TreeEntryTarget::symlink(id), false)
            }
        };
        let name = RepoPathComponent::parse(split(&entry.path).1)?;
        Ok(TreeEntry::new(name, target, executable))
    }
}

impl PreparedSnapshot {
    /// As `from_streaming_referencing`, building only the folders where
    /// `entries` differs from `base` (and those above them): every other
    /// folder keeps its base Tree, read from the base Tree of its parent
    /// (`read_tree`), so a capture costs its changed folders, not the whole
    /// checkout. `base_root` is the Tree of `base` as a projection (no
    /// Tombstone, Conflict or empty folder: the caller checked it). The same
    /// Trees as the full construction.
    pub(in super::super) fn incremental<'a>(
        base: &'a [CheckoutProjectionEntry],
        base_root: &TreeId,
        entries: &'a [CheckoutProjectionEntry],
        manifests: Vec<FileManifest>,
        mut chunks: SnapshotChunkSpool,
        read_tree: &'a mut dyn FnMut(&TreeId) -> Result<Tree>,
    ) -> Result<Self> {
        let _span = layrs_store_local::perf::span("snapshot.incremental");
        let mut folders = ChangedFolders {
            leaves: BTreeMap::new(),
            folders: BTreeMap::new(),
            changed: changed_folders(base, entries),
            manifests: manifests
                .into_iter()
                .map(|manifest| (manifest.file_id().clone(), manifest))
                .collect(),
            read_tree,
            objects: BTreeMap::new(),
            chunks: BTreeSet::new(),
        };
        for entry in entries {
            folders.add(entry);
        }
        let root_tree_id = folders.build("", Some(base_root))?;
        chunks.retain(&folders.chunks);
        Ok(Self {
            root_tree_id,
            objects: folders.objects.into_values().collect(),
            chunks: Some(std::sync::Arc::new(chunks)),
        })
    }
}
