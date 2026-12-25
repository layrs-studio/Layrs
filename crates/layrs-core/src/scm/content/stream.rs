//! Incremental file identity construction/verification. Only chunk descriptors
//! are retained; content bytes belong to the caller and are never accumulated
//! (`hash_beside` shares at most two chunks with its thread).
use super::*;
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{Builder, JoinHandle};

pub(super) fn hasher(domain: &str) -> blake3::Hasher {
    let mut value = blake3::Hasher::new();
    value.update(domain.as_bytes());
    value.update(&[0]);
    value
}
fn invalid(reason: &str) -> ScmError {
    ScmError::InvalidField {
        field: "fileStream",
        reason: reason.into(),
    }
}
fn hash_stopped() -> ScmError {
    invalid("file hash stopped")
}

/// The thread of `hash_beside`. It never outlives its builder: dropping it
/// joins the thread.
struct HashThread {
    chunks: Option<SyncSender<Arc<Vec<u8>>>>,
    thread: Option<JoinHandle<blake3::Hasher>>,
}
impl HashThread {
    fn update(&self, chunk: &Chunk) -> Option<()> {
        self.chunks.as_ref()?.send(chunk.bytes.clone()).ok()
    }
    fn finish(&mut self) -> Option<blake3::Hasher> {
        self.chunks = None;
        self.thread.take()?.join().ok()
    }
}
impl Drop for HashThread {
    fn drop(&mut self) {
        self.finish();
    }
}

pub struct FileManifestBuilder {
    chunking: ChunkingDescriptor,
    chunks: Vec<FileChunk>,
    hash: blake3::Hasher,
    beside: Option<HashThread>,
    bytes: u64,
    max_bytes: u64,
    max_chunks: usize,
    failed: bool,
}
impl FileManifestBuilder {
    pub fn new(chunking: ChunkingDescriptor, max_bytes: u64, max_chunks: usize) -> Result<Self> {
        chunking.validate()?;
        Ok(Self {
            chunking,
            chunks: Vec::new(),
            hash: hasher(FILE_DOMAIN),
            beside: None,
            bytes: 0,
            max_bytes,
            max_chunks,
            failed: false,
        })
    }
    /// Hashes the file on another thread while the caller reads and names the
    /// next chunk: its bytes are hashed twice (each chunk, and the file) in
    /// about the time of once. To call before the first chunk. The hash stays on
    /// the caller's thread if none can be started.
    pub fn hash_beside(&mut self) {
        let mut hash = self.hash.clone();
        // One chunk waits while another one is hashed.
        let (sender, chunks) = sync_channel::<Arc<Vec<u8>>>(1);
        let work = move || {
            for bytes in chunks {
                hash.update(&bytes);
            }
            hash
        };
        self.beside = Builder::new().spawn(work).ok().map(|thread| HashThread {
            chunks: Some(sender),
            thread: Some(thread),
        });
    }
    pub fn push_chunk(&mut self, chunk: &Chunk) -> Result<()> {
        if self.failed {
            return Err(invalid("builder previously failed"));
        }
        self.failed = true;
        // A `whole` manifest takes its one chunk named in the file domain;
        // every other recipe takes chunks named in the chunk domain.
        if chunk.is_whole() != self.chunking.is_whole()
            || (self.chunking.is_whole() && !self.chunks.is_empty())
        {
            return Err(invalid("chunk domain differs from the recipe"));
        }
        let next = self
            .bytes
            .checked_add(chunk.byte_length())
            .ok_or_else(|| invalid("file length overflow"))?;
        if next > self.max_bytes || self.chunks.len() >= self.max_chunks {
            return Err(invalid("file stream exceeds caller budget"));
        }
        let entry = FileChunk::new(chunk.id().clone(), self.bytes, chunk.byte_length())?;
        // A whole chunk's id is already the FileId's digest.
        if !chunk.is_whole() {
            match &self.beside {
                Some(thread) => thread.update(chunk).ok_or_else(hash_stopped)?,
                None => {
                    self.hash.update(chunk.bytes());
                }
            }
        }
        self.chunks.push(entry);
        self.bytes = next;
        self.failed = false;
        Ok(())
    }
    pub fn finish(mut self) -> Result<FileManifest> {
        if self.failed {
            return Err(invalid("builder previously failed"));
        }
        if let Some(mut thread) = self.beside.take() {
            self.hash = thread.finish().ok_or_else(hash_stopped)?;
        }
        // Every chunk id and the FileId were hashed here from the same bytes
        // (a whole file's once: its chunk id is its FileId's digest).
        let file_id = match self.chunks.as_slice() {
            [chunk] if self.chunking.is_whole() => {
                FileId::from_digest_bytes(&chunk.chunk_id().digest_bytes())
            }
            _ => FileId::from_digest(self.hash.finalize()),
        };
        FileManifest::new(file_id, self.bytes, self.chunking, self.chunks)
            .map(FileManifest::into_proven)
    }
}

pub struct FileManifestVerifier<'a> {
    manifest: &'a FileManifest,
    hash: blake3::Hasher,
    next: usize,
    bytes: u64,
    failed: bool,
}
impl FileManifestVerifier<'_> {
    /// One complete chunk, in manifest order. An error permanently invalidates
    /// this verifier; callers cannot ignore a bad chunk and finish successfully.
    pub fn push(&mut self, bytes: &[u8]) -> Result<()> {
        if self.failed {
            return Err(invalid("verifier previously failed"));
        }
        self.failed = true;
        let entry = self
            .manifest
            .chunks
            .get(self.next)
            .ok_or_else(|| invalid("extra chunk after file end"))?;
        if bytes.len() as u64 != entry.byte_length {
            return Err(ScmError::InvalidChunk(entry.chunk_id.to_string()));
        }
        if entry.offset != self.bytes {
            return Err(invalid("chunk offset differs from manifest"));
        }
        let mut chunk_hash = hasher(self.manifest.chunk_domain());
        chunk_hash.update(bytes);
        if ChunkId::from_digest(chunk_hash.finalize()) != entry.chunk_id {
            return Err(ScmError::InvalidChunk(entry.chunk_id.to_string()));
        }
        let next = self
            .bytes
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| invalid("file length overflow"))?;
        if next > self.manifest.byte_length {
            return Err(invalid("file length exceeds manifest"));
        }
        // A whole chunk was just hashed in the file domain: its id is the
        // FileId's digest, compared in `finish`.
        if !self.manifest.chunks_are_whole() {
            self.hash.update(bytes);
        }
        self.bytes = next;
        self.next += 1;
        self.failed = false;
        Ok(())
    }
    pub fn finish(self) -> Result<()> {
        if self.failed {
            return Err(invalid("verifier previously failed"));
        }
        if self.next != self.manifest.chunks.len() || self.bytes != self.manifest.byte_length {
            return Err(invalid("file ended before manifest coverage"));
        }
        let computed = match self.manifest.chunks.as_slice() {
            [chunk] if self.manifest.chunks_are_whole() => {
                FileId::from_digest_bytes(&chunk.chunk_id.digest_bytes())
            }
            _ => FileId::from_digest(self.hash.finalize()),
        };
        if computed != self.manifest.file_id {
            return Err(ScmError::IdentityMismatch {
                claimed: self.manifest.file_id.to_string(),
                computed: computed.to_string(),
            });
        }
        Ok(())
    }
}
impl FileManifest {
    pub fn verifier(&self) -> FileManifestVerifier<'_> {
        FileManifestVerifier {
            manifest: self,
            hash: hasher(FILE_DOMAIN),
            next: 0,
            bytes: 0,
            failed: false,
        }
    }
    /// Reads at most one owned chunk at a time. The resolver must separately
    /// enforce its I/O, authorization and individual allocation budgets.
    pub fn verify_chunks<F>(&self, mut resolve: F) -> Result<()>
    where
        F: FnMut(&ChunkId) -> Option<Vec<u8>>,
    {
        let mut verifier = self.verifier();
        for entry in &self.chunks {
            let bytes = resolve(&entry.chunk_id)
                .ok_or_else(|| ScmError::MissingChunk(entry.chunk_id.to_string()))?;
            verifier.push(&bytes)?;
        }
        verifier.finish()
    }
}
