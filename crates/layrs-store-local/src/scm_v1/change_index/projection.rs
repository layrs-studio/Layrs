//! The checkout projection an index is bound to.
use super::super::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use super::super::varint::put_varint;
use layrs_core::scm::FileId;

/// Digest of a checkout projection, entries in path order: what binds an index
/// to exactly the projection it was compared against.
pub fn projection_digest(projection: &[CheckoutProjectionEntry]) -> [u8; 32] {
    // The same byte stream, its slices encoded on a few threads (decoding
    // each FileId's digest is most of the work) and hashed in order.
    const SLICE: usize = 8_192;
    let slices: Vec<&[CheckoutProjectionEntry]> = projection.chunks(SLICE).collect();
    let threads = crate::parallelism().clamp(1, 8).min(slices.len());
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs.change-index.projection.v1\0");
    if threads <= 1 {
        for slice in &slices {
            hasher.update(&digest_stream(slice));
        }
    } else {
        let per_thread = slices.len().div_ceil(threads);
        let streams: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let handles: Vec<_> = slices
                .chunks(per_thread)
                .map(|group| {
                    scope.spawn(move || {
                        let mut stream = Vec::new();
                        for slice in group {
                            stream.extend_from_slice(&digest_stream(slice));
                        }
                        stream
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| match handle.join() {
                    Ok(stream) => stream,
                    Err(panic) => std::panic::resume_unwind(panic),
                })
                .collect()
        });
        for stream in &streams {
            hasher.update(stream);
        }
    }
    *hasher.finalize().as_bytes()
}

/// `projection_digest`'s stream for `entries`.
fn digest_stream(entries: &[CheckoutProjectionEntry]) -> Vec<u8> {
    let mut buffer = Vec::with_capacity(entries.len() * 64);
    for entry in entries {
        put_varint(&mut buffer, entry.path.len() as u64);
        buffer.extend_from_slice(entry.path.as_bytes());
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => {
                buffer.push(0);
                buffer.extend_from_slice(&file_id.digest_bytes());
                put_varint(&mut buffer, *byte_length);
                buffer.push(u8::from(*executable));
            }
            CheckoutProjectionContent::Symlink { target } => {
                buffer.push(1);
                put_varint(&mut buffer, target.len() as u64);
                buffer.extend_from_slice(target.as_bytes());
            }
        }
    }
    buffer
}

/// Looks up a projection's files by path, for paths asked in increasing
/// order (a merge walk over two sorted sequences).
pub(super) struct ProjectionCursor<'a> {
    projection: &'a [CheckoutProjectionEntry],
    at: usize,
}

impl<'a> ProjectionCursor<'a> {
    pub(super) fn new(projection: &'a [CheckoutProjectionEntry]) -> Self {
        Self { projection, at: 0 }
    }

    /// The file content at `path`: FileId, length, executable bit.
    pub(super) fn file(&mut self, path: &str) -> Option<(&'a FileId, u64, bool)> {
        while self
            .projection
            .get(self.at)
            .is_some_and(|entry| entry.path.as_str() < path)
        {
            self.at += 1;
        }
        let entry = self.projection.get(self.at)?;
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } if entry.path == path => Some((file_id, *byte_length, *executable)),
            _ => None,
        }
    }

    /// The position in the projection of the last file found.
    pub(super) fn position(&self) -> usize {
        self.at
    }
}
