//! The manifests and lengths of Files.
use super::super::pack::{self, Recipe};
use super::*;
use layrs_core::scm::FileId;
use std::collections::BTreeMap;

/// A manifest of a File, as the catalog lists them.
#[derive(Clone, Debug)]
pub(crate) struct FileManifestEntry {
    pub(crate) id: FileManifestId,
    /// The manifest's file byte length (FileId section, file record or
    /// `loose_objects`), never read from the content.
    pub(crate) file_length: u64,
    pub(crate) placement: Placement,
}

impl RegisteredCatalog {
    /// The smallest length recorded for `file_id` among its manifests (what
    /// `file_manifests` lists), without building each manifest's id.
    /// `positive` as in `settle`.
    pub(crate) fn file_length_with(
        &self,
        file_id: &FileId,
        positive: bool,
    ) -> CasResult<Option<u64>> {
        let raw = file_id.digest_bytes();
        let mut length: Option<u64> = None;
        let mut keep = |value: u64| {
            length = Some(length.map_or(value, |current: u64| current.min(value)));
        };
        for registered in &self.packs {
            let loaded = &registered.pack;
            for entry in loaded.index.fileid_manifests(&raw) {
                // The FileId-section checks of `file_manifests`. A file
                // record's length is its record's: its alias manifest is not
                // rebuilt here (that is what this lookup saves), so a record
                // whose recipe is damaged answers a length, and its manifest
                // lookup the corruption.
                let ordinal = loaded
                    .index
                    .manifest_ordinal(entry.manifest)
                    .ok_or_else(|| {
                        pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                })?;
                keep(entry.byte_length);
            }
            if let Some(file) = loaded.index.find_file(&raw) {
                keep(u64::from(loaded.index.files[file].location.length));
            }
        }
        for (_, file_length) in self.loose_by_file.get(&raw).into_iter().flatten() {
            keep(*file_length);
        }
        // A File's length is set by its id: one a readable pack records is the
        // answer whatever an unreadable one holds.
        if length.is_some() {
            return Ok(length);
        }
        self.settle(positive, || Ok(file_keys(file_id)), length)
    }

    /// Every registered manifest of `file_id`, sorted by id, with its file
    /// length: FileId sections, file records and loose manifests. Index
    /// answers only; no content is read.
    pub(crate) fn file_manifests(&self, file_id: &FileId) -> CasResult<Vec<FileManifestEntry>> {
        self.file_manifests_with(file_id, false)
    }

    /// `file_manifests`, `positive` as in `settle`: the readable packs'.
    pub(crate) fn file_manifests_with(
        &self,
        file_id: &FileId,
        positive: bool,
    ) -> CasResult<Vec<FileManifestEntry>> {
        let raw = file_id.digest_bytes();
        let mut found: BTreeMap<FileManifestId, FileManifestEntry> = BTreeMap::new();
        let parse = |path: &Path, digest: &[u8; 32]| {
            FileManifestId::parse(pack::digest_text(digest))
                .map_err(|error| pack::pack_corruption(path, error.to_string()))
        };
        for (pack, registered) in self.packs.iter().enumerate() {
            let loaded = &registered.pack;
            for entry in loaded.index.fileid_manifests(&raw) {
                let ordinal = loaded
                    .index
                    .manifest_ordinal(entry.manifest)
                    .ok_or_else(|| {
                        pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                let (_, digest, _) = loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                })?;
                let id = parse(&loaded.path, digest)?;
                found.entry(id.clone()).or_insert(FileManifestEntry {
                    id,
                    file_length: entry.byte_length,
                    placement: Placement::Record { pack, ordinal },
                });
            }
            if let Some(file) = loaded.index.find_file(&raw) {
                let id = parse(&loaded.path, &loaded.alias_manifest_digest(file)?)?;
                found.entry(id.clone()).or_insert(FileManifestEntry {
                    id,
                    file_length: u64::from(loaded.index.files[file].location.length),
                    placement: Placement::Manifest { pack, file },
                });
            }
        }
        for (digest, file_length) in self.loose_by_file.get(&raw).into_iter().flatten() {
            let id = parse(&self_path(), digest)?;
            found.entry(id.clone()).or_insert(FileManifestEntry {
                id,
                file_length: *file_length,
                placement: Placement::Loose,
            });
        }
        self.settle(
            positive,
            || Ok(file_keys(file_id)),
            found.into_values().collect(),
        )
    }

    /// Whether a registered whole file record is named `chunk_id` (its
    /// chunk is then in the file domain).
    pub(crate) fn whole_record(&self, chunk_id: &ChunkId) -> bool {
        let raw = chunk_id.digest_bytes();
        self.packs.iter().any(|registered| {
            registered
                .pack
                .index
                .find_file(&raw)
                .is_some_and(|file| registered.pack.index.files[file].recipe == Recipe::Whole)
        })
    }

    /// The chunk the file record `file` of the registered pack at `pack`
    /// stands for.
    pub(crate) fn alias_chunk(&self, pack: usize, file: usize) -> CasResult<ChunkId> {
        let registered = self
            .packs
            .get(pack)
            .ok_or_else(|| pack::pack_corruption(&self_path(), "file record of an unknown pack"))?;
        if file >= registered.pack.index.files.len() {
            return Err(pack::pack_corruption(
                &registered.pack.path,
                "unknown file record",
            ));
        }
        registered.pack.alias_ids(file).map(|(_, chunk)| chunk)
    }

    /// An exact position naming `file_id`'s file record, for derived data
    /// (the projection cache) to hold instead of its 32-byte id: the digest
    /// of a large registered pack and the record's ordinal in it. Only packs
    /// of at least `REFERENCED_PACK_RECORDS` records are named, which
    /// consolidation rarely replaces; `None` otherwise.
    pub(crate) fn file_record_ref(&self, file_id: &FileId) -> Option<([u8; 32], u32)> {
        let raw = file_id.digest_bytes();
        self.packs
            .iter()
            .filter(|registered| registered.pack.index.files.len() >= REFERENCED_PACK_RECORDS)
            .find_map(|registered| {
                let file = registered.pack.index.find_file(&raw)?;
                Some((registered.pack.index.digest, u32::try_from(file).ok()?))
            })
    }

    /// The FileId and length `file_record_ref` named, while that pack is
    /// registered; `None` once it is not (or for a position it never had).
    pub(crate) fn resolve_file_record(
        &self,
        pack: &[u8; 32],
        ordinal: u32,
    ) -> Option<(FileId, u64)> {
        let registered = self
            .packs
            .iter()
            .find(|registered| &registered.pack.index.digest == pack)?;
        let record = registered
            .pack
            .index
            .files
            .get(usize::try_from(ordinal).ok()?)?;
        Some((
            FileId::from_digest_bytes(&record.file_id),
            u64::from(record.location.length),
        ))
    }
}
