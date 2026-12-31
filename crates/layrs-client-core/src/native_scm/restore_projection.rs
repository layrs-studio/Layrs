//! Restore metadata refers to verified CAS files; no whole-file reconstruction.
use super::Result;
use super::*;
use layrs_core::scm::*;
use layrs_store::scm::{CanonicalObject, ScmReader};
use layrs_store_local::scm_v1::checkout::{CheckoutProjectionContent, CheckoutProjectionEntry};
use layrs_store_local::scm_v1::materialize::StageContent;
use std::collections::HashMap;

/// `target`, or with a `path` only what it holds there, over the rest of
/// `before`.
pub(super) fn selected(
    before: &[CheckoutProjectionEntry],
    mut target: Vec<CheckoutProjectionEntry>,
    path: Option<&RepoPath>,
) -> Result<Vec<CheckoutProjectionEntry>> {
    let Some(path) = path else {
        return Ok(target);
    };
    let inside = format!("{path}/");
    let at_path = |entry: &CheckoutProjectionEntry| {
        entry.path == path.as_str() || entry.path.starts_with(&inside)
    };
    let kept: Vec<_> = before.iter().filter(|e| !at_path(e)).cloned().collect();
    target.retain(at_path);
    if target.is_empty() && kept.len() == before.len() {
        return Err(NativeClientError::InvalidState(
            "neither that Step nor the folder holds a file at this path",
        ));
    }
    target.extend(kept);
    target.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(target)
}

/// Shared Store capabilities for a whole checkout staging phase, usable from
/// several staging threads and released together by `end` (materialization
/// calls it before any exclusive journal phase). Each concurrent writer
/// checks out its own reading, so its own SQLite connection: the per-file
/// metadata queries run in parallel instead of queueing on one connection.
pub(super) struct SharedStagingStore<F> {
    open: F,
    /// Idle sessions, each holding its catalog's pack files for the whole
    /// staging (a bulk read): released by `end`.
    idle: std::sync::Mutex<
        Vec<(
            layrs_store_local::scm_v1::NativeStoreReading,
            layrs_store_local::scm_v1::PackFileHold,
        )>,
    >,
    ended: std::sync::atomic::AtomicBool,
}

impl<F> SharedStagingStore<F>
where
    F: Fn() -> Result<layrs_store_local::scm_v1::NativeStoreOpen> + Sync,
{
    pub(super) fn new(open: F) -> Self {
        Self {
            open,
            idle: std::sync::Mutex::new(Vec::new()),
            ended: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(super) fn with_reader<T>(
        &self,
        read: impl FnOnce(&layrs_store_local::scm_v1::NativeScmReader<'_>) -> std::io::Result<T>,
    ) -> std::io::Result<T> {
        let poisoned = || std::io::Error::other("staging Store lock poisoned");
        let ended = || std::io::Error::other("checkout staging already ended");
        if self.ended.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ended());
        }
        let checked_out = self.idle.lock().map_err(|_| poisoned())?.pop();
        let reading = match checked_out {
            Some(reading) => reading,
            None => {
                let reading = layrs_store_local::scm_v1::NativeStoreReading::new(
                    (self.open)().map_err(std::io::Error::other)?,
                )
                .map_err(std::io::Error::other)?;
                let hold = reading.hold_pack_files().map_err(std::io::Error::other)?;
                (reading, hold)
            }
        };
        let result = read(&reading.0.reader());
        // A reading returned after `end` is dropped at once, never kept.
        let mut idle = self.idle.lock().map_err(|_| poisoned())?;
        if !self.ended.load(std::sync::atomic::Ordering::Acquire) {
            idle.push(reading);
        }
        result
    }

    pub(super) fn end(&self) {
        self.ended.store(true, std::sync::atomic::Ordering::Release);
        if let Ok(mut idle) = self.idle.lock() {
            idle.clear();
        }
    }
}

/// Stages every entry of `entries` (files), from `overlay` (a batch's own new
/// objects) or the Store.
pub(super) fn write_files(
    reader: &layrs_store_local::scm_v1::NativeScmReader,
    overlay: &[CanonicalObject],
    entries: &[&CheckoutProjectionEntry],
    stage: &mut StageContent<'_>,
) -> std::io::Result<()> {
    fn error(value: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::other(value.to_string())
    }
    let (mut manifests, mut chunks) = (HashMap::new(), HashMap::new());
    for object in overlay {
        match object {
            CanonicalObject::FileManifest(manifest) => {
                manifests.entry(manifest.file_id()).or_insert(manifest);
            }
            CanonicalObject::ChunkRaw(chunk) => {
                chunks.insert(chunk.id(), chunk);
            }
            _ => {}
        }
    }
    for (position, entry) in entries.iter().enumerate() {
        let CheckoutProjectionContent::File {
            file_id,
            byte_length,
            ..
        } = &entry.content
        else {
            return Err(error("file source is not a file"));
        };
        let overlaid = manifests.get(file_id).copied().cloned();
        // The manifest from metadata only: every chunk below goes through
        // `manifest.verifier()`, which proves the FileId, so a separate full
        // pre-read and re-hash of the file is redundant.
        let manifest = match overlaid {
            Some(manifest) => manifest,
            None => {
                let _span = layrs_store_local::perf::span("restore.manifest");
                reader
                    .first_file_manifest(file_id)
                    .map_err(error)?
                    .ok_or_else(|| error("missing admitted file"))?
            }
        };
        if manifest.file_id() != file_id || manifest.byte_length() != *byte_length {
            return Err(error("file source identity mismatch"));
        }
        stage(position, &mut |output| {
            let mut verifier = manifest.verifier();
            for part in manifest.chunks() {
                let overlaid = chunks.get(part.chunk_id()).copied().cloned();
                let chunk = match overlaid {
                    Some(chunk) => chunk,
                    None => {
                        let _span = layrs_store_local::perf::span("restore.chunk");
                        reader
                            .get_chunk(part.chunk_id())
                            .map_err(error)?
                            .ok_or_else(|| error("missing file chunk"))?
                    }
                };
                verifier.push(chunk.bytes()).map_err(error)?;
                output.write_all(chunk.bytes())?;
            }
            verifier.finish().map_err(error)
        })?;
    }
    Ok(())
}
