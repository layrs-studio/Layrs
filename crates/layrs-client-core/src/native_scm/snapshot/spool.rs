use crate::native_scm::Result;
use layrs_core::scm::{Chunk, ChunkId};
use layrs_store_local::scm_v1::MAX_BATCH_OBJECTS;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    sync::Mutex,
};

/// Prepared content, of a capture or an import, is accessible only through this
/// private capability. No pathname is exported or trusted when accepting a
/// prepared mutation.
#[derive(Debug, Default)]
pub struct SnapshotChunkSpool {
    /// The first `MEMORY_BYTES` stay in memory: a capture that reads little
    /// (most captures: a few edited files) creates no file. Created when they
    /// would grow past it, with what memory held.
    file: Mutex<Option<File>>,
    memory: Vec<u8>,
    /// Offset, length, and whether the chunk is a `whole` file's (named in
    /// the file domain).
    entries: BTreeMap<ChunkId, (u64, usize, bool)>,
    length: u64,
}

/// Spooled bytes kept in memory before a private file is created.
pub(super) const MEMORY_BYTES: u64 = 4 * 1024 * 1024;

impl SnapshotChunkSpool {
    pub fn insert(&mut self, chunk: &Chunk) -> io::Result<()> {
        if self.entries.contains_key(chunk.id()) {
            return Ok(());
        }
        let next = self
            .length
            .checked_add(chunk.bytes().len() as u64)
            .ok_or_else(|| io::Error::other("capture spool length overflow"))?;
        if self.entries.len() >= MAX_BATCH_OBJECTS {
            return Err(io::Error::other("more new chunks than one batch stores"));
        }
        if chunk.bytes().len() as u64 > layrs_core::scm::MAX_FIXED_CHUNK_BYTES {
            return Err(io::Error::other("spooled chunk is too large"));
        }
        let file = (self.file.get_mut()).map_err(|_| io::Error::other("capture spool poisoned"))?;
        append(file, &mut self.memory, self.length, chunk.bytes()).map_err(|e| {
            let folder = std::env::temp_dir();
            io::Error::other(format!("temporary folder {}: {e}", folder.display()))
        })?;
        self.entries.insert(
            chunk.id().clone(),
            (self.length, chunk.bytes().len(), chunk.is_whole()),
        );
        self.length = next;
        Ok(())
    }
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
    /// The bytes it takes on the disk.
    pub(super) fn bytes(&self) -> u64 {
        self.length
    }
    pub fn descriptors(&self) -> Vec<(ChunkId, u64)> {
        self.entries
            .iter()
            .map(|(id, (_, len, _))| (id.clone(), *len as u64))
            .collect()
    }
    pub fn contains(&self, id: &ChunkId) -> bool {
        self.entries.contains_key(id)
    }
    pub fn read(&self, id: &ChunkId) -> layrs_store::scm::Result<Vec<u8>> {
        let chunk = self.chunk(id);
        let chunk = chunk.map_err(|e| layrs_store::scm::StoreError::Corruption {
            message: e.to_string(),
        })?;
        Ok(chunk.bytes().to_vec())
    }
    pub(super) fn chunk(&self, id: &ChunkId) -> io::Result<Chunk> {
        let (offset, len, whole) = self
            .entries
            .get(id)
            .ok_or_else(|| io::Error::other("prepared chunk absent"))?;
        let mut file = self
            .file
            .lock()
            .map_err(|_| io::Error::other("capture spool poisoned"))?;
        let bytes = match file.as_mut() {
            Some(file) => {
                file.seek(SeekFrom::Start(*offset))?;
                let mut bytes = vec![0; *len];
                file.read_exact(&mut bytes)?;
                bytes
            }
            None => usize::try_from(*offset)
                .ok()
                .and_then(|start| self.memory.get(start..start.checked_add(*len)?))
                .ok_or_else(|| io::Error::other("prepared chunk absent"))?
                .to_vec(),
        };
        Chunk::verified(id, bytes, *whole)
            .map_err(|_| io::Error::other("prepared chunk identity changed"))
    }
    pub(super) fn retain(&mut self, ids: &BTreeSet<&ChunkId>) {
        self.entries.retain(|id, _| ids.contains(id));
    }
    /// The chunks that are not `known`, with their lengths: a chunk that the target
    /// Space holds is neither read nor installed again.
    pub(crate) fn unknown(
        &self,
        mut known: impl FnMut(&ChunkId) -> Result<bool>,
    ) -> Result<Vec<(ChunkId, u64)>> {
        let mut unknown = Vec::new();
        for (id, (_, length, _)) in &self.entries {
            if !known(id)? {
                unknown.push((id.clone(), *length as u64));
            }
        }
        Ok(unknown)
    }
}

/// Adds `bytes` to the `length` ones already in `memory`, or in `file` once it is
/// created.
fn append(
    file: &mut Option<File>,
    memory: &mut Vec<u8>,
    length: u64,
    bytes: &[u8],
) -> io::Result<()> {
    match file {
        None if length + bytes.len() as u64 <= MEMORY_BYTES => memory.extend_from_slice(bytes),
        None => {
            let mut created = layrs_store_local::private_spool_file()?;
            created.write_all(memory)?;
            created.write_all(bytes)?;
            *memory = Vec::new();
            *file = Some(created);
        }
        Some(file) => {
            file.seek(SeekFrom::Start(length))?;
            file.write_all(bytes)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(spool: &mut SnapshotChunkSpool) -> &mut Option<File> {
        spool.file.get_mut().unwrap()
    }

    #[test]
    fn small_spools_stay_in_memory_and_spill_whole() {
        let small = Chunk::new(b"small".to_vec()).unwrap();
        let mut spool = SnapshotChunkSpool::default();
        spool.insert(&small).unwrap();
        assert!(file(&mut spool).is_none());
        assert_eq!(spool.read(small.id()).unwrap(), small.bytes());
        let large = Chunk::new(vec![7; MEMORY_BYTES as usize]).unwrap();
        spool.insert(&large).unwrap();
        assert!(file(&mut spool).is_some());
        assert!(spool.memory.is_empty());
        assert_eq!(spool.read(small.id()).unwrap(), small.bytes());
        assert_eq!(spool.read(large.id()).unwrap(), large.bytes());
    }

    #[test]
    fn capture_spool_rehashes_private_content_and_rejects_truncation() {
        let chunk = Chunk::new(b"prepared bytes".to_vec()).unwrap();
        let mut spool = SnapshotChunkSpool::default();
        spool.insert(&chunk).unwrap();
        spool.insert(&chunk).unwrap();
        assert_eq!(spool.descriptors().len(), 1);
        assert_eq!(spool.read(chunk.id()).unwrap(), chunk.bytes());
        // In memory, a damaged byte is refused the same way.
        spool.memory[0] ^= 1;
        assert!(spool.read(chunk.id()).is_err());
        spool.memory[0] ^= 1;
        // Spilled to the private file by a larger chunk.
        let large = Chunk::new(vec![9; MEMORY_BYTES as usize]).unwrap();
        spool.insert(&large).unwrap();
        assert_eq!(spool.read(chunk.id()).unwrap(), chunk.bytes());
        let bytes = file(&mut spool).as_mut().unwrap();
        bytes.seek(SeekFrom::Start(0)).unwrap();
        bytes.write_all(b"!").unwrap();
        assert!(spool.read(chunk.id()).is_err());
        file(&mut spool).as_mut().unwrap().set_len(0).unwrap();
        assert!(spool.read(chunk.id()).is_err());
    }
}
