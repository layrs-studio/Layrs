//! The Trees of a snapshot, from the list of its files and links.
use super::*;
use layrs_core::scm::{RepoPathComponent, Symlink, Tree, TreeEntry, TreeEntryTarget};
use layrs_store_local::scm_v1::checkout::{check_depth, check_entries, check_folder};
use std::collections::BTreeSet;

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
    for (old, new) in super::super::diff::changes(base, entries) {
        let mut folder = new.or(old).map_or("", |entry| split(&entry.path).0);
        // A folder already there has the ones above it there.
        while changed.insert(folder) && !folder.is_empty() {
            folder = split(folder).0;
        }
    }
    changed
}

type ReadTree<'a> = &'a mut dyn FnMut(&TreeId) -> Result<Tree>;

/// The projection a capture starts from: `entries`, which is exactly the Tree
/// `root` (no Tombstone, Conflict or empty folder: the caller checked it). Its
/// folders that did not change are kept.
pub(in super::super) struct Base<'a> {
    pub(in super::super) entries: &'a [CheckoutProjectionEntry],
    pub(in super::super) root: &'a TreeId,
    pub(in super::super) read_tree: ReadTree<'a>,
}

struct Folders<'a, 'c> {
    /// The files and the links of each folder to build.
    leaves: BTreeMap<&'a str, Vec<&'a CheckoutProjectionEntry>>,
    /// The names of its subfolders.
    subfolders: BTreeMap<&'a str, BTreeSet<&'a str>>,
    /// The folders that differ from the base, and what reads its Trees. Without a
    /// base, every folder is built.
    base: Option<(BTreeSet<&'a str>, ReadTree<'a>)>,
    content: CapturedContent<'c>,
    /// The Trees and the links not stored yet.
    objects: BTreeMap<String, CanonicalObject>,
}

impl<'a> Folders<'a, '_> {
    fn is_built(&self, folder: &str) -> bool {
        let base = self.base.as_ref();
        base.is_none_or(|(changed, _)| changed.contains(folder))
    }

    fn add(&mut self, entry: &'a CheckoutProjectionEntry) -> Result<()> {
        check_depth(&entry.path)?;
        let mut folder = split(&entry.path).0;
        if self.is_built(folder) {
            self.leaves.entry(folder).or_default().push(entry);
        }
        while !folder.is_empty() {
            let (parent, name) = split(folder);
            if self.is_built(parent) && !self.subfolders.entry(parent).or_default().insert(name) {
                break;
            }
            folder = parent;
        }
        Ok(())
    }

    fn object(&mut self, object: CanonicalObject) -> Result<()> {
        self.objects
            .entry(object.object_id().as_str().to_owned())
            .or_insert(object);
        if self.objects.len() >= Lot::limits().0 {
            self.content.store_lot(&mut self.objects)?;
        }
        Ok(())
    }

    /// Builds the folder `path`, whose Tree was `base`.
    fn build(&mut self, path: &str, base: Option<&TreeId>) -> Result<TreeId> {
        let subfolders = self.subfolders.remove(path).unwrap_or_default();
        let leaves = self.leaves.remove(path).unwrap_or_default();
        check_folder(path, leaves.len() + subfolders.len())?;
        let mut children = Vec::with_capacity(leaves.len() + subfolders.len());
        for entry in leaves {
            if subfolders.contains(split(&entry.path).1) {
                let both = format!("{}: both a file and a folder", entry.path);
                return Err(NativeClientError::InvalidSnapshot(both));
            }
            children.push(self.leaf(entry)?);
        }
        let base = match (&mut self.base, base) {
            (Some((_, read_tree)), Some(base)) if !subfolders.is_empty() => Some(read_tree(base)?),
            _ => None,
        };
        for name in subfolders {
            let base = base
                .as_ref()
                .and_then(|tree| tree.entry_named(name)?.target().tree_id());
            let path = match path {
                "" => name.to_owned(),
                _ => format!("{path}/{name}"),
            };
            let tree = if self.is_built(&path) {
                self.build(&path, base)?
            } else {
                base.cloned().ok_or(NativeClientError::InvalidState(
                    "an unchanged folder is missing from its base Tree",
                ))?
            };
            children.push(child(&path, TreeEntryTarget::tree(tree), false)?);
        }
        let tree = Tree::new(children)?;
        let id = tree.id().clone();
        self.object(CanonicalObject::Tree(tree))?;
        Ok(id)
    }

    fn leaf(&mut self, entry: &CheckoutProjectionEntry) -> Result<TreeEntry> {
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                executable,
                ..
            } => {
                let file = TreeEntryTarget::file(file_id.clone());
                child(&entry.path, file, *executable)
            }
            CheckoutProjectionContent::Symlink { target } => {
                let link = Symlink::new(target)?;
                let id = link.id().clone();
                self.object(CanonicalObject::Symlink(link))?;
                child(&entry.path, TreeEntryTarget::symlink(id), false)
            }
        }
    }
}

fn child(path: &str, target: TreeEntryTarget, executable: bool) -> Result<TreeEntry> {
    let name = split(path).1;
    if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
        let reserved = format!("{path}: reserved metadata path");
        return Err(NativeClientError::InvalidSnapshot(reserved));
    }
    let name = RepoPathComponent::parse(name)?;
    Ok(TreeEntry::new(name, target, executable))
}

impl PreparedSnapshot {
    /// The snapshot of `entries`, whose new files `content` holds. Any other
    /// file is a reference to content of the Space: stored ahead by this
    /// capture, or vouched for by its change index (ADR 0025). Admission of the
    /// Tree requires that content, so a stale reference fails the capture
    /// instead of producing a dangling Step. With a `base`, the folders that did
    /// not change keep the Tree they have there.
    pub(in super::super) fn from_streaming<'a>(
        entries: &'a [CheckoutProjectionEntry],
        mut content: CapturedContent<'_>,
        base: Option<Base<'a>>,
    ) -> Result<Self> {
        let _span = layrs_store_local::perf::span("snapshot.folders");
        check_entries(entries.len())?;
        content.keep_named(entries)?;
        let root = base.as_ref().map(|base| base.root);
        let base = base.map(|base| (changed_folders(base.entries, entries), base.read_tree));
        let mut folders = Folders {
            leaves: BTreeMap::new(),
            subfolders: BTreeMap::new(),
            base,
            content,
            objects: BTreeMap::new(),
        };
        for entry in entries {
            folders.add(entry)?;
        }
        let root_tree_id = folders.build("", root)?;
        Ok(folders.content.into_snapshot(root_tree_id, folders.objects))
    }

    /// The Trees and links of `entries`, whose files are in the Store.
    pub(in super::super) fn of(entries: &[CheckoutProjectionEntry]) -> Result<Self> {
        Self::from_streaming(entries, CapturedContent::default(), None)
    }
}
