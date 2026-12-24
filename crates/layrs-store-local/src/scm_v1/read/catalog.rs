//! What the registered catalog answers: objects, content metadata (pack
//! indexes, FileId sections, file records, loose objects) and admissions
//! (per-Space bitmaps).
use super::*;
use crate::scm_v1::cas::{
    DurableHorizon, Placement, RegisteredCatalog, SpaceAdmissions, is_content,
};
use std::sync::Arc;

/// Most manifests of one File a read answers about.
const MAX_FILE_MANIFESTS: usize = DEFAULT_FILE_AVAILABILITY_MANIFESTS;
/// Packs a read of a recent object tries before the whole catalog.
const RECENT_PACKS: usize = 4;

/// Exact positions of file records in this reader's large packs, for the
/// projection cache to hold instead of 32-byte FileIds
/// (`projection_cache::FileRefs`). A snapshot of the catalog's metadata:
/// usable after the session ends, and never reads a pack.
pub struct FileRecordRefs(Arc<RegisteredCatalog>);

impl crate::scm_v1::projection_cache::FileRefs for FileRecordRefs {
    fn reference(&self, file_id: &FileId, length: u64) -> Option<([u8; 32], u32)> {
        let (pack, ordinal) = self.0.file_record_ref(file_id)?;
        // A record's length is its File's: an entry claiming another length
        // is not named by it.
        let (_, recorded) = self.0.resolve_file_record(&pack, ordinal)?;
        (recorded == length).then_some((pack, ordinal))
    }

    fn resolve(&self, pack: &[u8; 32], ordinal: u32) -> Option<(FileId, u64)> {
        self.0.resolve_file_record(pack, ordinal)
    }
}

impl NativeScmReader<'_> {
    /// Whether a registered pack of this reader's catalog cannot be read.
    pub fn catalog_damaged(&self) -> Result<bool> {
        // A cached pack whose file has changed or gone since this process
        // read its index is read again when the catalog loads, and counts
        // as damaged if it no longer loads.
        Ok(self.catalog()?.damage().is_some())
    }

    /// Whether a readable registered pack or a loose object holds `id`.
    pub fn stored_copy_proven(&self, id: &StoreObjectId) -> Result<bool> {
        self.catalog()?
            .contains_with(id, true)
            .map_err(cas_read_error)
    }

    /// The file record positions of this reader's catalog.
    pub fn file_record_refs(&self) -> Result<FileRecordRefs> {
        Ok(FileRecordRefs(self.catalog()?))
    }

    /// The registered catalog of this reader's snapshot: its CAS view's, or
    /// for a transactional reader the transaction's, loaded on first use
    /// (after the batch registered its pack).
    pub(super) fn catalog(&self) -> Result<Arc<RegisteredCatalog>> {
        match self.source {
            SqlReadSource::Ready(store) => {
                // The session's identity guard runs before any cached answer.
                drop(self.connection()?);
                self.cas.store_catalog(store).map_err(cas_read_error)
            }
            SqlReadSource::Transaction(_) => {
                if let Some(catalog) = self.transaction_catalog.get() {
                    // Still refuse reads after the transaction ended.
                    drop(self.connection()?);
                    return Ok(Arc::clone(catalog));
                }
                let connection = self.connection()?;
                let loaded = Arc::new(
                    RegisteredCatalog::load(&connection, &self.cas).map_err(cas_read_error)?,
                );
                drop(connection);
                Ok(Arc::clone(self.transaction_catalog.get_or_init(|| loaded)))
            }
        }
    }

    fn admissions(
        &self,
        catalog: &RegisteredCatalog,
        space: &SpaceId,
    ) -> Result<Arc<SpaceAdmissions>> {
        let connection = self.connection()?;
        catalog
            .space_admissions(&connection, space.as_str())
            .map_err(cas_read_error)
    }

    /// What bounds the reads of `id`: a batch's own content is read back
    /// (streamed chunks are rehashed), its other records are not.
    fn horizon_of(&self, id: &StoreObjectId) -> Option<&DurableHorizon> {
        self.horizon.as_ref().filter(|_| !is_content(id.kind()))
    }

    pub(super) fn read_object(&self, id: &StoreObjectId) -> Result<Option<CanonicalObject>> {
        if let Some(object) = self.read_recent(id)? {
            return Ok(Some(object));
        }
        let catalog = self.catalog()?;
        match self.horizon_of(id) {
            Some(horizon) => catalog.read_before(&self.cas, id, self.positive, horizon),
            None => catalog.read_with(&self.cas, id, self.positive),
        }
        .map_err(cas_read_error)
    }

    /// An object that is not content read from the most recent packs while
    /// no catalog is loaded (`RegisteredCatalog::read_recent`); `None` lets
    /// the whole catalog answer.
    fn read_recent(&self, id: &StoreObjectId) -> Result<Option<CanonicalObject>> {
        let SqlReadSource::Ready(store) = self.source else {
            return Ok(None);
        };
        if is_content(id.kind()) || store.registered_catalog().get().is_some() {
            return Ok(None);
        }
        let connection = self.connection()?;
        Ok(RegisteredCatalog::read_recent(
            &connection,
            &self.cas,
            id,
            RECENT_PACKS,
        ))
    }

    /// Whether a copy of `id` is registered: its bytes were verified before
    /// their registration, and every read verifies them again.
    pub(super) fn object_present(&self, id: &StoreObjectId) -> Result<bool> {
        let catalog = self.catalog()?;
        match self.horizon_of(id) {
            Some(horizon) => catalog.contains_before(id, self.positive, horizon),
            None => catalog.contains_with(id, self.positive),
        }
        .map_err(cas_read_error)
    }

    /// Reads only the metadata needed to account for a Chunk before its
    /// payload can be opened or allocated.
    pub(super) fn preflight_chunk_bytes(&self, id: &ChunkId) -> Result<usize> {
        let object_id = StoreObjectId::ChunkRaw(id.clone());
        let length = self
            .catalog()?
            .stored_length(&object_id)
            .map_err(cas_read_error)?
            .ok_or_else(|| {
                corruption(format!(
                    "FileManifest references Chunk {id} without a registered copy"
                ))
            })?;
        positive_usize(i64::try_from(length).unwrap_or(-1), "Chunk", id)
    }

    /// Whether a registered copy of `object_id` has its bit (or loose
    /// admission row) in `space`.
    pub(super) fn object_admitted(
        &self,
        object_id: &StoreObjectId,
        space: &SpaceId,
    ) -> Result<bool> {
        let catalog = self.catalog()?;
        let admissions = self.admissions(&catalog, space)?;
        catalog
            .admitted_with(&admissions, object_id, self.positive)
            .map_err(cas_read_error)
    }

    /// Byte length of a present File, from its validated FileManifest only.
    /// Chunk bytes are NOT read or re-hashed: callers that later consume
    /// content verify it at use (e.g. `VerifiedWriter` during
    /// materialization). Use for checkout projections and diffs, never as
    /// proof that content is intact. `None` when the File is not present.
    pub fn file_length_metadata(&self, id: &FileId) -> Result<Option<u64>> {
        let _span = crate::perf::span("read.file_length_metadata");
        // Every manifest of a File records the same validated length (its
        // id sets it): one a readable pack holds answers, as for many Files.
        self.catalog()?
            .file_length_with(id, self.positive)
            .map_err(cas_read_error)
    }

    /// `file_length_metadata` of many Files; absent ones are missing from
    /// the map.
    pub fn file_lengths_metadata<'f>(
        &self,
        files: impl IntoIterator<Item = &'f FileId>,
    ) -> Result<BTreeMap<FileId, u64>> {
        let _span = crate::perf::span("read.file_lengths_metadata");
        let catalog = self.catalog()?;
        let files: Vec<&FileId> = files
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // In-memory index lookups, in parallel for a large batch (a capture
        // rewriting folders of thousands of Files).
        let found = crate::in_parallel(&files, FILES_PER_THREAD, |&file| {
            catalog
                .file_length_with(file, self.positive)
                .map_err(cas_read_error)
                .map(|length| length.map(|length| (file.clone(), length)))
        })?;
        Ok(found.into_iter().flatten().collect())
    }

    /// Manifest ids of a present File, from metadata only (no manifest read,
    /// no chunk re-hash). Empty when not present.
    pub fn file_manifest_ids_metadata(&self, id: &FileId) -> Result<Vec<FileManifestId>> {
        let entries = self
            .catalog()?
            .file_manifests_with(id, self.positive)
            .map_err(cas_read_error)?;
        if entries.len() > MAX_FILE_MANIFESTS {
            return Err(corruption(format!(
                "present file {id} exceeds the 1024 verified manifest bound"
            )));
        }
        Ok(entries.into_iter().map(|entry| entry.id).collect())
    }

    /// The manifest a File is read through: its first, by id.
    pub fn first_file_manifest(&self, id: &FileId) -> Result<Option<FileManifest>> {
        match self.file_manifest_ids_metadata(id)?.first() {
            Some(manifest) => self.get_file_manifest(manifest),
            None => Ok(None),
        }
    }

    /// Batched `ScmReader::admitted_manifests_metadata`: a File with more
    /// manifests than the bound is left out, for the per-File path to
    /// report.
    pub fn admitted_manifests_metadata<'f>(
        &self,
        files: impl IntoIterator<Item = &'f FileId>,
        space: &SpaceId,
    ) -> Result<BTreeMap<FileId, FileManifestId>> {
        let _span = crate::perf::span("read.admitted_manifests_metadata");
        let catalog = self.catalog()?;
        let admissions = self.admissions(&catalog, space)?;
        let mut admitted = BTreeMap::new();
        for file in files.into_iter().collect::<BTreeSet<_>>() {
            let entries = catalog
                .file_manifests_with(file, self.positive)
                .map_err(cas_read_error)?;
            if entries.is_empty() || entries.len() > MAX_FILE_MANIFESTS {
                continue;
            }
            // Sorted by id: the first admitted one is the smallest.
            for entry in entries {
                let object = StoreObjectId::FileManifest(entry.id.clone());
                if catalog
                    .admitted_with(&admissions, &object, self.positive)
                    .map_err(cas_read_error)?
                {
                    admitted.insert(file.clone(), entry.id);
                    break;
                }
            }
        }
        Ok(admitted)
    }

    /// The Files of `files` closed in `space` by a durably admitted
    /// manifest, without naming it: the admission closure of a Tree needs
    /// that one exists, never which. Positive answers only; a File left out
    /// takes the exact path (`admitted_manifests_metadata`).
    pub fn files_durably_closed_metadata<'f>(
        &self,
        files: impl IntoIterator<Item = &'f FileId>,
        space: &SpaceId,
    ) -> Result<BTreeSet<FileId>> {
        let _span = crate::perf::span("read.files_durably_closed");
        let catalog = self.catalog()?;
        // A File an unreadable pack may hold a manifest of is not proven
        // here (`file_manifest_admitted`): the exact path reports it.
        let admissions = self.admissions(&catalog, space)?;
        let files: Vec<&FileId> = files
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let found = crate::in_parallel(&files, FILES_PER_THREAD, |&file| {
            catalog
                .file_manifest_admitted(&admissions, file, MAX_FILE_MANIFESTS)
                .map_err(cas_read_error)
                .map(|closed| closed.then(|| file.clone()))
        })?;
        Ok(found.into_iter().flatten().collect())
    }

    /// ChunkRaw ids of `files` (normally the capture base) already admitted
    /// to `space`, or `None` above `limit`. Lets a capture spool and carry only
    /// chunks this Space lacks; admitted chunks are durable, verified on
    /// installation and closed. Memory scales with the base checkout, never
    /// with the Space history.
    pub fn admitted_chunk_ids_of_files<'f>(
        &self,
        space: &SpaceId,
        files: impl IntoIterator<Item = &'f FileId>,
        limit: usize,
    ) -> Result<Option<BTreeSet<ChunkId>>> {
        let _span = crate::perf::span("read.admitted_chunk_ids_of_files");
        let catalog = self.catalog()?;
        let admissions = self.admissions(&catalog, space)?;
        let mut ids = BTreeSet::new();
        for file in files.into_iter().collect::<BTreeSet<_>>() {
            for entry in catalog
                .file_manifests_with(file, self.positive)
                .map_err(cas_read_error)?
            {
                // A file record's chunk is in its index entry; an explicit
                // manifest is decoded.
                let chunks: Vec<ChunkId> = match entry.placement {
                    // That record's own chunk: a File may have a whole and a
                    // chunked record in different packs.
                    Placement::Manifest { pack, file: record } => {
                        vec![catalog.alias_chunk(pack, record).map_err(cas_read_error)?]
                    }
                    // A manifest the catalog lists must read: absence here
                    // is corruption, never an empty chunk list.
                    _ => self
                        .get_file_manifest(&entry.id)?
                        .ok_or_else(|| {
                            corruption(format!(
                                "file {file} lists manifest {} that cannot be read",
                                entry.id
                            ))
                        })?
                        .chunks()
                        .iter()
                        .map(|chunk| chunk.chunk_id().clone())
                        .collect(),
                };
                for chunk in chunks {
                    if ids.contains(&chunk) {
                        continue;
                    }
                    let object = StoreObjectId::ChunkRaw(chunk.clone());
                    if catalog
                        .admitted_with(&admissions, &object, self.positive)
                        .map_err(cas_read_error)?
                    {
                        ids.insert(chunk);
                        if ids.len() > limit {
                            return Ok(None);
                        }
                    }
                }
            }
        }
        Ok(Some(ids))
    }

    /// The manifest rows `file_availability_with_budget` charges and then
    /// reads, from the index: `None` when the File is absent.
    pub(super) fn file_availability_rows(
        &self,
        id: &FileId,
        limits: FileAvailabilityLimits,
        consumed: &mut FileAvailabilityConsumption,
    ) -> Result<Option<Vec<FileManifestId>>> {
        let catalog = self.catalog()?;
        let entries = catalog
            .file_manifests_with(id, self.positive)
            .map_err(cas_read_error)?;
        if entries.is_empty() {
            return Ok(None);
        }
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            consumed.charge_rows(1, limits.rows)?;
            consumed.charge_manifests(1, limits.manifests)?;
            let object = StoreObjectId::FileManifest(entry.id.clone());
            let stored = catalog
                .stored_length(&object)
                .map_err(cas_read_error)?
                .ok_or_else(|| {
                    corruption(format!(
                        "file {id} references manifest {} without a registered copy",
                        entry.id
                    ))
                })?;
            consumed.charge_bytes(
                positive_usize(i64::try_from(stored).unwrap_or(-1), "manifest", &entry.id)?,
                limits.bytes,
            )?;
            rows.push(entry.id);
        }
        Ok(Some(rows))
    }
}

/// Files that one thread looks up: each answer is an in-memory lookup.
const FILES_PER_THREAD: usize = 2_048;
