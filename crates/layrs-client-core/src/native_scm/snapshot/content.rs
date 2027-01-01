//! What a capture reads, on its way to the Store.
use super::super::filesystem::file_ids;
use super::spool::MEMORY_BYTES;
use super::*;
use layrs_core::scm::ChunkId;
use layrs_store_local::scm_v1::{checkout::ReadContent, SpaceContent, MAX_BATCH_OBJECTS};
use std::collections::{BTreeSet, HashSet};
use std::io;

/// Up to so many files and chunks, and `MEMORY_BYTES`, all that is read is kept:
/// that costs less than to ask what the Space holds. Past either, what it holds is
/// left out.
const FEW_FILES: usize = 64;

/// What a capture stores at once, ahead of the Step that will name it.
#[derive(Default)]
pub(in super::super) struct Lot {
    pub(in super::super) objects: Vec<CanonicalObject>,
    pub(in super::super) chunks: SnapshotChunkSpool,
}

impl Lot {
    const OBJECTS: usize = 125_000;

    /// The objects and chunks of a full lot, and the bytes of its chunks: what a
    /// capture holds of new content, whatever the size of the folder.
    pub(super) fn limits() -> (usize, u64) {
        #[cfg(test)]
        if let Some(limits) = TEST_LOT.get() {
            return limits;
        }
        (Self::OBJECTS, 1 << 30)
    }
}

/// The batch of a Step also carries the last files, and the last folders and
/// links.
const _: () = assert!(2 * Lot::OBJECTS < MAX_BATCH_OBJECTS);

/// Stores a lot.
type StoreLot<'a> = dyn FnMut(Lot) -> Result<()> + 'a;

/// The new files a capture read: their manifests, and their chunks in a private
/// spool. Each full lot is stored at once, and only the last one kept here.
#[derive(Default)]
pub(in super::super) struct CapturedContent<'a> {
    files: BTreeMap<FileId, FileManifest>,
    chunks: SnapshotChunkSpool,
    held: Option<SpaceContent>,
    /// Reads `held`, once `first` is past `FEW_FILES` or `MEMORY_BYTES`, and again
    /// after each lot.
    read_held: Option<Box<dyn Fn() -> Result<SpaceContent> + 'a>>,
    first: Vec<ReadContent>,
    /// Chunks of large files whose manifest is still to come, and how many times
    /// it will name each.
    ahead: BTreeMap<ChunkId, usize>,
    /// Without it, everything is kept.
    store: Option<&'a mut StoreLot<'a>>,
}

impl<'a> CapturedContent<'a> {
    pub(in super::super) fn new(read_held: impl Fn() -> Result<SpaceContent> + 'a) -> Self {
        Self {
            read_held: Some(Box::new(read_held)),
            ..Self::default()
        }
    }

    /// With `store` for each full lot.
    pub(in super::super) fn in_lots(mut self, store: &'a mut StoreLot<'a>) -> Self {
        self.store = Some(store);
        self
    }

    pub(in super::super) fn add(&mut self, read: ReadContent) -> io::Result<()> {
        if self.held.is_some() || self.read_held.is_none() {
            self.keep(read)?;
        } else {
            self.first.push(read);
            let bytes = self.first.iter().map(|read| match read {
                ReadContent::Chunk(chunk) | ReadContent::File(_, Some(chunk)) => {
                    chunk.bytes().len()
                }
                ReadContent::File(_, None) => 0,
            });
            if self.first.len() > FEW_FILES || bytes.sum::<usize>() as u64 > MEMORY_BYTES {
                self.read_held().map_err(io::Error::other)?;
                self.keep_first()?;
            }
        }
        let (objects, bytes) = Lot::limits();
        let full = self.files.len() + self.chunks.len() >= objects || self.chunks.bytes() >= bytes;
        if full && self.store.is_some() {
            self.store_files().map_err(io::Error::other)?;
        }
        Ok(())
    }

    fn read_held(&mut self) -> Result<()> {
        self.held = self.read_held.as_ref().map(|read| read()).transpose()?;
        Ok(())
    }

    fn keep_first(&mut self) -> io::Result<()> {
        let first = std::mem::take(&mut self.first);
        first.into_iter().try_for_each(|read| self.keep(read))
    }

    /// Keeps `read`, unless the Space is known to hold it.
    fn keep(&mut self, read: ReadContent) -> io::Result<()> {
        if let ReadContent::File(manifest, None) = &read {
            self.finish(manifest);
        }
        let held = match (&self.held, &read) {
            (None, _) => Ok(false),
            (Some(held), ReadContent::Chunk(chunk)) => held.has_chunk(chunk.id()),
            (Some(held), ReadContent::File(manifest, _)) => held.has_file(manifest.file_id()),
        };
        if held.map_err(|error| io::Error::other(NativeClientError::from(error)))? {
            return Ok(());
        }
        match read {
            ReadContent::Chunk(chunk) => {
                self.chunks.insert(&chunk)?;
                *self.ahead.entry(chunk.id().clone()).or_default() += 1;
            }
            ReadContent::File(manifest, only) => {
                self.files.insert(manifest.file_id().clone(), *manifest);
                only.iter()
                    .try_for_each(|chunk| self.chunks.insert(chunk))?;
            }
        }
        Ok(())
    }

    /// The file of `manifest`, whose chunks came before it, is read.
    fn finish(&mut self, manifest: &FileManifest) {
        for chunk in manifest.chunks() {
            if let Some(times) = self.ahead.get_mut(chunk.chunk_id()) {
                *times -= 1;
                if *times == 0 {
                    self.ahead.remove(chunk.chunk_id());
                }
            }
        }
    }

    /// Stores the files read whole. The chunks of the others wait for the next lot,
    /// since the Space may hold their file in another form, unless they fill half
    /// of this one.
    fn store_files(&mut self) -> Result<()> {
        let files = self.files.values().flat_map(|manifest| manifest.chunks());
        let mut kept: BTreeSet<_> = files.map(|chunk| chunk.chunk_id()).collect();
        let mut ahead = self.chunks.descriptors();
        ahead.retain(|(id, _)| !kept.contains(id) && self.ahead.contains_key(id));
        let bytes: u64 = ahead.iter().map(|(_, bytes)| bytes).sum();
        let (full, full_bytes) = Lot::limits();
        let mut next = SnapshotChunkSpool::default();
        for (id, _) in &ahead {
            if ahead.len() >= full / 2 || bytes >= full_bytes / 2 {
                kept.insert(id);
            } else {
                next.insert(&self.chunks.chunk(id)?)?;
            }
        }
        self.chunks.retain(&kept);
        self.store_lot(&mut BTreeMap::new())?;
        self.chunks = next;
        self.read_held()
    }

    /// Stores all it holds, with the folders and links of `objects`, which may
    /// name it.
    pub(super) fn store_lot(
        &mut self,
        objects: &mut BTreeMap<String, CanonicalObject>,
    ) -> Result<()> {
        let Some(store) = &mut self.store else {
            return Ok(());
        };
        let files = std::mem::take(&mut self.files).into_values();
        let files = files.map(CanonicalObject::FileManifest);
        let objects = files.chain(std::mem::take(objects).into_values());
        store(Lot {
            objects: objects.collect(),
            chunks: std::mem::take(&mut self.chunks),
        })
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

    /// The snapshot of the Tree `root_tree_id`, whose folders and links not
    /// stored yet are `objects`.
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
thread_local! {
    /// The limits of the lots of this thread.
    pub(super) static TEST_LOT: std::cell::Cell<Option<(usize, u64)>> =
        const { std::cell::Cell::new(None) };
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

        // Of what a lot stored, a second pass keeps nothing.
        TEST_LOT.set(Some((10, u64::MAX)));
        let mut store = |lot| workspace.client().store_lot(&space, lot);
        let content = CapturedContent::new(|| workspace.client().space_content(&space));
        let mut content = content.in_lots(&mut store);
        for read in (100..105).chain(100..104).map(full) {
            content.add(read).unwrap();
        }
        assert_eq!((content.files.len(), content.chunks.len()), (0, 0));
    }
}
