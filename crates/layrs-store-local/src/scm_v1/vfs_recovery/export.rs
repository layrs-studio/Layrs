//! The recovery export of a VFS checkout.
use super::*;
use crate::verified_writer::VerifiedWriter;
use layrs_core::scm::{FileId, RepoPath};

/// An ordinary, private recovery artifact. Files are create-new copies, never
/// links to the CAS or virtual checkout. Failure leaves the incomplete artifact
/// intact without a completion manifest.
pub struct VfsExportWriter {
    container: PinnedDirectory,
    tree: PinnedDirectory,
    root: PathBuf,
    files: std::collections::BTreeMap<RepoPath, (FileId, u64)>,
}
impl VfsExportWriter {
    pub fn create(parent: &Path, id: &str) -> io::Result<Self> {
        if !uuid_valid(id) {
            return Err(invalid("invalid VFS export ID"));
        }
        let parent_path = std::path::absolute(parent)?;
        let parent = PinnedDirectory::open(&parent_path)?;
        let name = format!("layrs-vfs-export-{id}");
        // create_file reserves the name first; the actual container has a
        // different suffix and owner-only ACL from its initial creation.
        let reservation = parent.create_file(format!("{name}.reservation").as_ref())?;
        reservation.file().sync_all()?;
        parent.sync()?;
        let container = parent.ensure_private_child(name.as_ref())?;
        let root = parent_path.join(&name);
        if std::fs::read_dir(&root)?.next().transpose()?.is_some() {
            return Err(invalid("VFS export directory already has entries"));
        }
        let tree = container.ensure_private_child("tree".as_ref())?;
        Ok(Self {
            container,
            tree,
            root,
            files: Default::default(),
        })
    }

    pub fn container_root(&self) -> &Path {
        &self.root
    }
    pub fn tree_root(&self) -> PathBuf {
        self.root.join("tree")
    }

    pub fn write_file(
        &mut self,
        path: &RepoPath,
        expected: &FileId,
        length: u64,
        produce: &mut dyn FnMut(&mut dyn Write) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.files.contains_key(path) || self.files.len() >= 100_000 {
            return Err(invalid("duplicate or excessive export paths"));
        }
        self.container.verify_path_identity()?;
        let (parent, name) = self.tree.components_to_parent(Path::new(path.as_str()))?;
        let mut file = parent.create_file(&name)?;
        let mut writer = VerifiedWriter::new(file.file_mut(), expected, length);
        produce(&mut writer)?;
        writer.finish()?;
        file.file().sync_all()?;
        parent.sync()?;
        // Re-read the published ordinary file and hash all its bytes before it
        // becomes eligible for a completed recovery manifest.
        let checked = parent.open_file(&name)?;
        if !checked.same_file(&file) {
            return Err(invalid("export file replaced"));
        }
        let mut sink = io::sink();
        let mut verifier = VerifiedWriter::new(&mut sink, expected, length);
        io::copy(&mut checked.file(), &mut verifier)?;
        verifier.finish()?;
        self.files.insert(path.clone(), (expected.clone(), length));
        Ok(())
    }

    pub fn finish(self, manifest: &[u8]) -> io::Result<PathBuf> {
        if manifest.len() > 32 * 1024 * 1024 {
            return Err(invalid("export manifest exceeds limit"));
        }
        self.container.verify_path_identity()?;
        self.tree.verify_path_identity()?;
        // Compare the whole ordinary namespace, including unexpected leaves.
        let mut pending = vec![(
            String::new(),
            self.container.open_child_for_traversal("tree".as_ref())?,
        )];
        let mut found = std::collections::BTreeSet::new();
        let mut visited = 0usize;
        while let Some((relative, directory)) = pending.pop() {
            for entry in std::fs::read_dir(self.tree_root().join(&relative))? {
                visited += 1;
                if visited > 200_000 {
                    return Err(invalid("export namespace exceeds limit"));
                }
                let entry = entry?;
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| invalid("export path is not Unicode"))?;
                let path = if relative.is_empty() {
                    name.clone()
                } else {
                    format!("{relative}/{name}")
                };
                if entry.file_type()?.is_dir() {
                    pending.push((path, directory.open_child_for_traversal(name.as_ref())?));
                } else {
                    let path = RepoPath::parse(path).map_err(io::Error::other)?;
                    let (expected, length) = self
                        .files
                        .get(&path)
                        .ok_or_else(|| invalid("unexpected export file"))?;
                    let file = directory.open_file(name.as_ref())?;
                    let mut sink = io::sink();
                    let mut verifier = VerifiedWriter::new(&mut sink, expected, *length);
                    io::copy(&mut file.file(), &mut verifier)?;
                    verifier.finish()?;
                    found.insert(path);
                }
            }
        }
        if found.len() != self.files.len() {
            return Err(invalid("export file disappeared"));
        }
        let mut file = self.container.create_file("manifest.pending".as_ref())?;
        file.file_mut().write_all(manifest)?;
        file.file().sync_all()?;
        self.container.sync()?;
        if file.rename_to(&self.container, "manifest.json".as_ref())? {
            return Err(invalid("export completion manifest collision"));
        }
        self.container.sync()?;
        self.container.verify_path_identity()?;
        Ok(self.tree_root())
    }
}
