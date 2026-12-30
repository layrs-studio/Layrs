//! Restore metadata refers to verified CAS files; no whole-file reconstruction.
use super::Result;
use super::*;
use layrs_core::scm::*;
use layrs_store::scm::{CanonicalObject, ScmReader};
use layrs_store_local::scm_v1::checkout::{
    CheckoutContent, CheckoutEntry, CheckoutProjectionContent, CheckoutProjectionEntry,
};
use layrs_store_local::scm_v1::materialize::StageContent;
use std::collections::{BTreeMap, HashMap};

pub(super) fn snapshot(entries: &[CheckoutProjectionEntry]) -> Result<PreparedSnapshot> {
    let mut builder = SnapshotBuilder::new(SnapshotLimits::streaming());
    for entry in entries {
        let path = RepoPath::parse(&entry.path)?;
        match &entry.content {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => builder.add_file_reference(path, file_id.clone(), *byte_length, *executable)?,
            CheckoutProjectionContent::Symlink { target } => builder.add_symlink(path, target)?,
        }
    }
    builder.finish()
}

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

pub(super) fn captured(snapshot: &PreparedSnapshot) -> Result<Vec<CheckoutProjectionEntry>> {
    let objects: BTreeMap<_, _> = snapshot
        .objects()
        .iter()
        .map(|object| (object.object_id(), object))
        .collect();
    let files: BTreeMap<_, _> = snapshot
        .objects()
        .iter()
        .filter_map(|object| match object {
            CanonicalObject::FileManifest(manifest) => {
                Some((manifest.file_id(), manifest.byte_length()))
            }
            _ => None,
        })
        .collect();
    let mut pending = vec![(String::new(), snapshot.root_tree_id().clone(), 0usize)];
    let mut entries = Vec::new();
    while let Some((prefix, id, depth)) = pending.pop() {
        if depth > 128 || entries.len() + pending.len() >= layrs_core::scm::MAX_CHECKOUT_ENTRIES {
            return Err(NativeClientError::InvalidState(
                "snapshot projection exceeds limits",
            ));
        }
        let Some(CanonicalObject::Tree(tree)) =
            objects.get(&layrs_store::scm::StoreObjectId::Tree(id))
        else {
            return Err(NativeClientError::Missing("snapshot Tree"));
        };
        for entry in tree.entries() {
            let path = if prefix.is_empty() {
                entry.name().as_str().to_owned()
            } else {
                format!("{prefix}/{}", entry.name().as_str())
            };
            let content = match entry.target() {
                TreeEntryTarget::Tree { tree_id } => {
                    pending.push((path, tree_id.clone(), depth + 1));
                    continue;
                }
                TreeEntryTarget::File { file_id } => CheckoutProjectionContent::File {
                    file_id: file_id.clone(),
                    byte_length: *files
                        .get(file_id)
                        .ok_or(NativeClientError::Missing("snapshot FileManifest"))?,
                    executable: entry.executable(),
                },
                TreeEntryTarget::Symlink { symlink_id } => {
                    let Some(CanonicalObject::Symlink(link)) = objects.get(
                        &layrs_store::scm::StoreObjectId::Symlink(symlink_id.clone()),
                    ) else {
                        return Err(NativeClientError::Missing("snapshot Symlink"));
                    };
                    CheckoutProjectionContent::Symlink {
                        target: link.target().to_owned(),
                    }
                }
                _ => {
                    return Err(NativeClientError::InvalidState(
                        "captured snapshot contains nonphysical target",
                    ))
                }
            };
            entries.push(CheckoutProjectionEntry { path, content });
        }
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    if layrs_store_local::scm_v1::checkout::projection_tree_id(&entries)?
        != *snapshot.root_tree_id()
    {
        return Err(NativeClientError::InvalidState(
            "snapshot projection identity mismatch",
        ));
    }
    Ok(entries)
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

/// Stages every entry of `entries` (files), from `overlay` and `spool` (a
/// batch's own new objects) or the Store.
pub(super) fn write_files(
    reader: &layrs_store_local::scm_v1::NativeScmReader,
    overlay: &[CanonicalObject],
    spool: Option<&super::snapshot::SnapshotChunkSpool>,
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
        // A capture spools only chunks the Store does not already admit; every
        // other chunk of an overlaid manifest comes from the Store. Either
        // source is proven by `manifest.verifier()` below.
        let spool = spool.filter(|_| overlaid.is_some());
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
                let spooled = spool.filter(|spool| spool.contains(part.chunk_id()));
                let chunk = match (overlaid, spooled) {
                    (Some(chunk), _) => chunk,
                    (None, Some(spool)) => {
                        let bytes = spool.read(part.chunk_id()).map_err(error)?;
                        manifest.chunk(part, bytes).map_err(error)?
                    }
                    (None, None) => {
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

pub(super) fn preview_changes(
    workspace: &NativeWorkspace,
    snapshot: &PreparedSnapshot,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> Result<Vec<NativeFileChange>> {
    let (before, after) = &diff::differing(before, after);
    if !diff::text_is_shown(before, after) {
        return Ok(diff::diff_projection_entries(before, after));
    }
    let store = workspace.open_store()?;
    let reader = layrs_store_local::scm_v1::NativeScmReader::new(&store)?;
    let entries = |projection: &[CheckoutProjectionEntry]| -> Result<Vec<CheckoutEntry>> {
        let is_file = |entry: &&CheckoutProjectionEntry| {
            matches!(entry.content, CheckoutProjectionContent::File { .. })
        };
        let files: Vec<_> = projection.iter().filter(is_file).collect();
        let mut contents = vec![Vec::new(); files.len()];
        write_files(
            &reader,
            snapshot.objects(),
            snapshot.chunks.as_deref(),
            &files,
            &mut |position, content| content(&mut contents[position]),
        )?;
        let mut contents = contents.into_iter();
        let entries = projection.iter().map(|entry| CheckoutEntry {
            path: entry.path.clone(),
            content: match &entry.content {
                CheckoutProjectionContent::File { executable, .. } => CheckoutContent::File {
                    bytes: contents.next().expect("the content of each file"),
                    executable: *executable,
                },
                CheckoutProjectionContent::Symlink { target } => CheckoutContent::Symlink {
                    target: target.clone(),
                },
            },
        });
        Ok(entries.collect())
    };
    Ok(diff::diff_entries(&entries(before)?, &entries(after)?))
}
