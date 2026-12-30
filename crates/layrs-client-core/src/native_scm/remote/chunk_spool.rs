//! Private temporary chunk storage; every read verifies its immutable identity.
use super::*;
use std::io::{Seek, SeekFrom};
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct ChunkSpool {
    file: Mutex<Option<std::fs::File>>,
    /// The length of each chunk, and where its bytes are once spooled: the
    /// others are named only, and stay in the Store they were verified in.
    entries: BTreeMap<ChunkId, (Option<u64>, u64)>,
    length: u64,
}

impl ChunkSpool {
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) fn contains(&self, id: &ChunkId) -> bool {
        self.entries.contains_key(id)
    }
    pub(super) fn descriptors(&self) -> Vec<(ChunkId, u64)> {
        self.entries
            .iter()
            .map(|(id, (_, length))| (id.clone(), *length))
            .collect()
    }

    pub(super) fn is_spooled(&self, id: &ChunkId) -> bool {
        matches!(self.entries.get(id), Some((Some(_), _)))
    }

    pub(super) fn name(&mut self, id: ChunkId, length: u64) {
        self.entries.entry(id).or_insert((None, length));
    }

    /// The bytes of the others stay in the file, where nothing finds them.
    pub(super) fn retain(&mut self, kept: impl Fn(&ChunkId) -> bool) {
        self.entries.retain(|id, _| kept(id));
    }

    pub(super) fn insert(&mut self, chunk: &Chunk) -> RemoteResult<()> {
        if self.is_spooled(chunk.id()) {
            return Ok(());
        }
        let length = chunk.byte_length();
        let next = self
            .length
            .checked_add(length)
            .ok_or(NativeRemoteError::Invalid("chunk spool length overflow"))?;
        let file = self.file.get_mut().map_err(interrupted)?;
        if file.is_none() {
            *file = Some(download::temporary_file()?);
        }
        let file = file.as_mut().expect("private spool opened");
        file.seek(SeekFrom::Start(self.length))?;
        file.write_all(chunk.bytes())?;
        self.entries
            .insert(chunk.id().clone(), (Some(self.length), length));
        self.length = next;
        Ok(())
    }

    pub(super) fn get(&self, id: &ChunkId) -> RemoteResult<Chunk> {
        let Some(&(Some(offset), length)) = self.entries.get(id) else {
            return Err(NativeRemoteError::Invalid("missing spooled chunk"));
        };
        if length > MAX_OBJECT {
            return Err(NativeRemoteError::Invalid("spooled chunk exceeds limit"));
        }
        let mut bytes = vec![0; length as usize];
        {
            let mut file = self.file.lock().map_err(interrupted)?;
            let file = file
                .as_mut()
                .ok_or(NativeRemoteError::Invalid("missing chunk spool"))?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
        }
        let chunk = Chunk::new(bytes)?;
        if chunk.id() != id {
            return Err(NativeRemoteError::Invalid("chunk spool identity mismatch"));
        }
        Ok(chunk)
    }
}

fn interrupted<T>(_: std::sync::PoisonError<T>) -> NativeRemoteError {
    NativeRemoteError::Invalid("chunk spool interrupted")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_spool_rechecks_bytes_and_preserves_distinct_chunks() {
        let mut spool = ChunkSpool::default();
        let first = Chunk::new(b"first".to_vec()).unwrap();
        let second = Chunk::new(b"second".to_vec()).unwrap();
        spool.insert(&first).unwrap();
        spool.insert(&second).unwrap();
        spool.insert(&first).unwrap();
        assert_eq!(spool.len(), 2);
        assert_eq!(spool.length, 11);
        assert_eq!(spool.get(second.id()).unwrap(), second);
        assert_eq!(spool.get(first.id()).unwrap(), first);
        let file = spool.file.get_mut().unwrap().as_mut().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(b"wrong").unwrap();
        assert!(spool.get(first.id()).is_err());
        assert_eq!(spool.get(second.id()).unwrap(), second);
        let file = spool.file.get_mut().unwrap().as_mut().unwrap();
        file.set_len(6).unwrap();
        assert!(spool.get(second.id()).is_err());
    }
}
