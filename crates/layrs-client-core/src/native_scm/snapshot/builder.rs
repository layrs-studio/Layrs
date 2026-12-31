//! Snapshots of files in memory, for tests.
use super::*;
use layrs_core::scm::{Chunk, ChunkingDescriptor, RepoPath};

/// The chunks of its files are objects of its batch.
#[derive(Default)]
pub struct SnapshotBuilder {
    entries: Vec<CheckoutProjectionEntry>,
    objects: BTreeMap<String, CanonicalObject>,
}

impl SnapshotBuilder {
    pub fn add_file(&mut self, path: RepoPath, bytes: &[u8], executable: bool) -> Result<()> {
        const CHUNK_BYTES: usize = 64 * 1024;
        let (chunking, chunks) = if layrs_core::scm::capture_chunking(bytes.len() as u64).is_whole()
        {
            let chunk = Chunk::whole(bytes.to_vec())?;
            (ChunkingDescriptor::whole(), vec![chunk])
        } else {
            let chunks = bytes.chunks(CHUNK_BYTES).map(Chunk::new);
            (
                ChunkingDescriptor::deterministic_fixed(CHUNK_BYTES as u64)?,
                chunks.collect::<std::result::Result<Vec<_>, _>>()?,
            )
        };
        let manifest = FileManifest::from_chunks(chunking, &chunks)?;
        self.entries.push(CheckoutProjectionEntry {
            path: path.to_string(),
            content: CheckoutProjectionContent::File {
                file_id: manifest.file_id().clone(),
                byte_length: manifest.byte_length(),
                executable,
            },
        });
        let chunks = chunks.into_iter().map(CanonicalObject::ChunkRaw);
        for object in chunks.chain([CanonicalObject::FileManifest(manifest)]) {
            let id = object.object_id().as_str().to_owned();
            self.objects.insert(id, object);
        }
        Ok(())
    }

    pub fn finish(self) -> Result<PreparedSnapshot> {
        let mut snapshot = PreparedSnapshot::of(&self.entries)?;
        snapshot.objects.extend(self.objects.into_values());
        Ok(snapshot)
    }
}
