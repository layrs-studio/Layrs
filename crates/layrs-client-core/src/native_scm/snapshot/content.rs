//! What a capture reads, on its way to the Store.
use super::super::filesystem::file_ids;
use super::spool::MEMORY_BYTES;
use super::*;
use layrs_store_local::scm_v1::{checkout::ReadContent, SpaceContent};
use std::collections::HashSet;
use std::io;

/// Up to so many files and chunks, and `MEMORY_BYTES`, all that is read is kept:
/// that costs less than to ask what the Space holds. Past either, what it holds is
/// left out.
const FEW_FILES: usize = 64;

/// The new files a capture read: their manifests, and their chunks in a private
/// spool.
#[derive(Default)]
pub(in super::super) struct CapturedContent<'a> {
    files: BTreeMap<FileId, FileManifest>,
    chunks: SnapshotChunkSpool,
    held: Option<SpaceContent>,
    /// Reads `held`, once `first` is past `FEW_FILES` or `MEMORY_BYTES`.
    read_held: Option<Box<dyn FnOnce() -> Result<SpaceContent> + 'a>>,
    first: Vec<ReadContent>,
}

impl<'a> CapturedContent<'a> {
    pub(in super::super) fn new(read_held: impl FnOnce() -> Result<SpaceContent> + 'a) -> Self {
        Self {
            read_held: Some(Box::new(read_held)),
            ..Self::default()
        }
    }

    pub(in super::super) fn add(&mut self, read: ReadContent) -> io::Result<()> {
        if self.read_held.is_none() {
            return self.keep(read);
        }
        self.first.push(read);
        let bytes = self.first.iter().map(|read| match read {
            ReadContent::Chunk(chunk) | ReadContent::File(_, Some(chunk)) => chunk.bytes().len(),
            ReadContent::File(_, None) => 0,
        });
        if self.first.len() > FEW_FILES || bytes.sum::<usize>() as u64 > MEMORY_BYTES {
            let held = self.read_held.take().map(|read| read());
            self.held = held.transpose().map_err(io::Error::other)?;
            self.keep_first()?;
        }
        Ok(())
    }

    fn keep_first(&mut self) -> io::Result<()> {
        let first = std::mem::take(&mut self.first);
        first.into_iter().try_for_each(|read| self.keep(read))
    }

    /// Keeps `read`, unless the Space is known to hold it.
    fn keep(&mut self, read: ReadContent) -> io::Result<()> {
        let held = match (&self.held, &read) {
            (None, _) => Ok(false),
            (Some(held), ReadContent::Chunk(chunk)) => held.has_chunk(chunk.id()),
            (Some(held), ReadContent::File(manifest, _)) => held.has_file(manifest.file_id()),
        };
        if held.map_err(|error| io::Error::other(NativeClientError::from(error)))? {
            return Ok(());
        }
        match read {
            ReadContent::Chunk(chunk) => self.chunks.insert(&chunk),
            ReadContent::File(manifest, only) => {
                self.files.insert(manifest.file_id().clone(), *manifest);
                only.iter().try_for_each(|chunk| self.chunks.insert(chunk))
            }
        }
    }

    /// Forgets what no entry names: a file that changed since it was read.
    pub(super) fn keep_named(&mut self, entries: &[CheckoutProjectionEntry]) -> Result<()> {
        self.keep_first()?;
        let named = file_ids(entries).filter(|id| self.files.contains_key(id));
        let named: HashSet<_> = named.collect();
        self.files.retain(|id, _| named.contains(id));
        let chunks = self.files.values().flat_map(|manifest| manifest.chunks());
        self.chunks
            .retain(&chunks.map(|chunk| chunk.chunk_id()).collect());
        Ok(())
    }

    /// The snapshot of the Tree `root_tree_id`, whose folders and links are
    /// `objects`.
    pub(super) fn into_snapshot(
        self,
        root_tree_id: TreeId,
        objects: BTreeMap<String, CanonicalObject>,
    ) -> PreparedSnapshot {
        let files = self.files.into_values().map(CanonicalObject::FileManifest);
        PreparedSnapshot {
            root_tree_id,
            objects: files.chain(objects.into_values()).collect(),
            chunks: self.chunks.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_scm::{temp_dir::TempDir, NativeWorkspace};
    use layrs_core::scm::{Chunk, ChunkingDescriptor};

    #[test]
    fn of_much_content_what_the_space_holds_is_not_kept() {
        let whole = |bytes: Vec<u8>| {
            let chunk = Chunk::whole(bytes).unwrap();
            let chunks = std::slice::from_ref(&chunk);
            let manifest = FileManifest::from_chunks(ChunkingDescriptor::whole(), chunks);
            ReadContent::File(manifest.unwrap().into(), Some(chunk))
        };
        let little = |n: u8| whole(vec![n]);
        let full = |n: u8| whole(vec![n; 1 << 20]);
        let part = |n: u8| ReadContent::Chunk(Chunk::new(vec![n; 1 << 20]).unwrap());
        let root = TempDir::new("held-content");
        for n in 0..200_u8 {
            std::fs::write(root.join(format!("little-{n}")), [n]).unwrap();
        }
        for n in 0..7_u8 {
            std::fs::write(root.join(format!("full-{n}")), vec![n; 1 << 20]).unwrap();
        }
        let large: Vec<_> = (0..7).flat_map(|n| vec![n; 1 << 20]).collect();
        std::fs::write(root.join("large"), large).unwrap();
        let workspace = NativeWorkspace::initialize(&*root, "Held").unwrap();
        let space = workspace.state().unwrap().space.id().clone();

        let kept = |read: Vec<ReadContent>| {
            let mut content = CapturedContent::new(|| workspace.client().space_content(&space));
            read.into_iter().for_each(|read| content.add(read).unwrap());
            let asked = content.held.is_some();
            content.keep_first().unwrap();
            let chunks = content.chunks.descriptors().len();
            (asked, content.files.len(), chunks)
        };
        // Each time, only the last content is new.
        let new = u8::MAX;
        let files = (0..200).chain([new]).map(little);
        assert_eq!(kept(files.collect()), (true, 1, 1));
        let files = (0..7).chain([new]).map(full);
        assert_eq!(kept(files.collect()), (true, 1, 1));
        let parts = (0..7).chain([new]).map(part);
        assert_eq!(kept(parts.collect()), (true, 0, 1));
        // So little is kept without asking.
        let files = (0..4).map(full);
        assert_eq!(kept(files.collect()), (false, 4, 4));
    }
}
