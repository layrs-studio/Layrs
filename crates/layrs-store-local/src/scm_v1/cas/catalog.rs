//! The registered catalog: content in packs registered in SQLite
//! (`cas_packs`), records too large for a pack as loose files registered in
//! `loose_objects`, single-chunk Files as file records with ChunkId and
//! manifest aliases.
//!
//! Committed installation is SQLite's word. A reader only ever looks into
//! the packs and loose objects of its `RegisteredCatalog`, loaded from one
//! SQLite snapshot: the Store's immutable read connection, or the batch
//! transaction. A pack file without a `cas_packs` row is never present; a
//! registered pack whose metadata digest differs from the registered one is
//! corruption, never absence: a lookup that does not find an object while a
//! registered pack is unreadable fails instead of answering "absent".
use super::pack::{self, FILE_KIND, Location, Recipe};
use super::*;
use layrs_core::scm::FileId;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::sync::Mutex;

mod admissions;
mod blocks;
mod files;
mod history;
mod load;

pub(crate) use admissions::*;
#[cfg(any(test, feature = "test-support"))]
pub use blocks::blocks_read_on_this_thread;
pub(super) use blocks::*;
pub(crate) use history::*;
pub(super) use load::*;

/// Packs whose file records derived data may name by position
/// (`file_record_ref`): large ones, which consolidation rarely replaces.
const REFERENCED_PACK_RECORDS: usize = 4096;

/// What a batch registered before its validation. Its validating reader reads
/// records that are not content only from earlier registrations: without
/// `objects` rows, the batch's own Steps and Views would otherwise look
/// durable.
#[derive(Debug, Default, Clone)]
pub(crate) struct DurableHorizon {
    /// The batch's pack: its records, and those of any later pack, are not
    /// durable.
    pub(crate) pack_seq: Option<i64>,
    /// The loose objects the batch registered.
    pub(crate) loose: HashSet<StoreObjectId>,
}

/// One copy of an object in a registered catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placement {
    /// Explicit record `ordinal` of registered pack `pack`.
    Record { pack: usize, ordinal: usize },
    /// The chunk a file record stands for.
    Chunk { pack: usize, file: usize },
    /// The recipe manifest a file record stands for.
    Manifest { pack: usize, file: usize },
    /// A loose file registered in `loose_objects`.
    Loose,
}

#[derive(Debug)]
pub(crate) struct RegisteredPack {
    pub(crate) seq: i64,
    pub(crate) entries: u64,
    pub(super) pack: Arc<LoadedPack>,
}

impl RegisteredPack {
    /// Its registered metadata digest.
    pub(crate) fn digest(&self) -> [u8; 32] {
        self.pack.index.digest
    }

    /// Its file name in the packs directory.
    pub(crate) fn name(&self) -> &OsStr {
        &self.pack.name
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LooseEntry {
    pub(super) kind: u8,
    pub(super) byte_length: u64,
}

/// The registered packs and loose objects of one SQLite snapshot, and the
/// content admissions of the Spaces read from it.
#[derive(Debug)]
pub(crate) struct RegisteredCatalog {
    pub(super) packs: Vec<RegisteredPack>,
    /// Registered packs that cannot be read: (pack_seq, error).
    pub(super) damaged: Vec<(i64, CasError)>,
    /// The key filters of the unreadable packs whose keys row is sound.
    pub(super) damaged_filters: HashMap<i64, super::keys::KeyFilter>,
    /// Every `cas_packs` row of the snapshot, sound or damaged.
    pub(super) rows: Vec<RegisteredRow>,
    /// Whether every pack was loaded from the metadata on disk now (an
    /// audit catalog) rather than from the process cache.
    pub(super) fresh: bool,
    pub(super) loose: BTreeMap<[u8; 32], LooseEntry>,
    /// FileId -> loose manifests (manifests over 1 MiB): raw manifest id and
    /// file length.
    loose_by_file: BTreeMap<[u8; 32], Vec<([u8; 32], u64)>>,
    admissions: Mutex<HashMap<String, Arc<SpaceAdmissions>>>,
    /// Last decompressed blocks, at most `RECENT_BLOCKS` and
    /// `RECENT_BYTES`.
    recent: Mutex<RecentBlocks>,
    /// Pack files kept open while a bulk read holds this catalog
    /// (`hold_pack_files`), by pack position, at most `HELD_PACKS_MAX`; closed
    /// when the last hold ends. Opened for reading only, with every sharing
    /// mode, so a pack retired meanwhile can still be deleted; its bytes do not
    /// change (each block is checked against its checksum, each record against
    /// its id).
    open_packs: Mutex<HashMap<usize, Arc<PinnedFile>>>,
    /// Bulk reads holding this catalog's pack files.
    holds: std::sync::atomic::AtomicUsize,
}

impl RegisteredCatalog {
    fn body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let block = self.block(cas, pack, location.block)?;
        let loaded = &self.packs[pack].pack;
        Ok(pack::record_body(&block, location, kind, &loaded.path)?.to_vec())
    }

    pub(crate) fn packs(&self) -> &[RegisteredPack] {
        &self.packs
    }

    /// Whether this catalog was read from the database now (an audit).
    pub(crate) fn is_fresh(&self) -> bool {
        self.fresh
    }

    /// An explicit record `id` from one of the `limit` most recently
    /// registered packs, without loading the others: its stored length and
    /// the object, verified against `id`. `None` whenever this cannot
    /// answer (not in those packs, one of them unreadable, any SQLite
    /// error): the caller then reads through the whole catalog, which keeps
    /// every rule of a complete answer. A positive answer needs no other
    /// pack: the copy is registered and verified against its content address.
    /// Most reads of a command are of its newest objects (a View, a Step),
    /// so the large old packs are not even loaded for them.
    pub(crate) fn read_recent(
        connection: &Connection,
        cas: &NativeCas,
        id: &StoreObjectId,
        limit: usize,
    ) -> Option<CanonicalObject> {
        let _span = crate::perf::span("cas.read_recent");
        let raw = pack::raw_digest(id).ok()?;
        let code = pack::kind_code(id.kind());
        let mut rows = connection
            .prepare_cached(
                "SELECT pack_seq, name, index_digest, entries, stored_inline FROM cas_packs \
                 ORDER BY pack_seq DESC LIMIT ?1",
            )
            .ok()?;
        let rows: Vec<(i64, String, Vec<u8>, i64, i64)> = rows
            .query_map([i64::try_from(limit).ok()?], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .ok()?
            .collect::<rusqlite::Result<_>>()
            .ok()?;
        let packs = PacksDirectory::default();
        for (seq, name, digest, entries, form) in rows {
            let image = if form == 1 {
                let image: Vec<u8> = connection
                    .query_row(
                        "SELECT image FROM cas_pack_inline WHERE pack_seq=?1",
                        [seq],
                        |row| row.get(0),
                    )
                    .ok()?;
                ImageRow::Present(Arc::from(image))
            } else {
                ImageRow::Absent
            };
            let row = RegisteredRow {
                seq,
                name: OsString::from(name),
                digest,
                entries,
                form,
                image,
            };
            let loaded = row.load(cas, &packs, false).ok()?;
            check_registration(&loaded, &row.name, &row.digest, row.entries).ok()?;
            let Some(ordinal) = loaded.index.find(code, &raw) else {
                continue;
            };
            let (kind, _, location) = loaded.index.explicit(ordinal)?;
            let block = loaded.read_block(cas, location.block).ok()?;
            let body = pack::record_body(&block, location, kind, &loaded.path).ok()?;
            let object = validate_pack_record(id, body).ok()?;
            crate::perf::count("cas.read_recent_hit", 1);
            return Some(object);
        }
        None
    }

    /// The first unreadable registered pack, if any.
    pub(crate) fn damage(&self) -> Option<&CasError> {
        self.damaged.first().map(|(_, error)| error)
    }

    /// `Ok(value)` when the catalog answers exactly about `keys` (the keys the
    /// question asks): every unreadable registered pack's keys row excludes
    /// them all. Otherwise a negative or complete answer is refused with that
    /// pack's error: never absent, never present.
    fn complete<T>(
        &self,
        keys: impl FnOnce() -> CasResult<Vec<super::keys::Key>>,
        value: T,
    ) -> CasResult<T> {
        match self.unknown_to(keys)? {
            Some(error) => Err(error.clone()),
            None => Ok(value),
        }
    }

    /// The error of the first unreadable pack that may hold one of `keys`
    /// (built only when a pack is unreadable).
    pub(crate) fn unknown_to(
        &self,
        keys: impl FnOnce() -> CasResult<Vec<super::keys::Key>>,
    ) -> CasResult<Option<&CasError>> {
        if self.damaged.is_empty() {
            return Ok(None);
        }
        let keys = keys()?;
        Ok(self
            .damaged
            .iter()
            .find(|(seq, _)| {
                self.damaged_filters
                    .get(seq)
                    .is_none_or(|filter| keys.iter().any(|key| filter.may_contain(key)))
            })
            .map(|(_, error)| error))
    }

    /// `complete`, or for a `positive` question the answer of the readable
    /// packs alone: what they prove, where "not found" means "not proven",
    /// never "absent". A writer then keeps or writes its own copy, and a
    /// closure only they could prove fails.
    fn settle<T>(
        &self,
        positive: bool,
        keys: impl FnOnce() -> CasResult<Vec<super::keys::Key>>,
        value: T,
    ) -> CasResult<T> {
        if positive {
            Ok(value)
        } else {
            self.complete(keys, value)
        }
    }

    /// Every copy of `id` in this catalog, packs in registration order then
    /// a loose file.
    pub(crate) fn placements(&self, id: &StoreObjectId) -> CasResult<Vec<Placement>> {
        let digest = pack::raw_digest(id)?;
        let code = pack::kind_code(id.kind());
        let mut found = Vec::new();
        for (pack, registered) in self.packs.iter().enumerate() {
            let loaded = &registered.pack;
            if let Some(ordinal) = loaded.index.find(code, &digest) {
                found.push(Placement::Record { pack, ordinal });
            }
            match id.kind() {
                StoreObjectKind::ChunkRaw => {
                    if let Some(file) = loaded.index.find_chunk_alias(&digest) {
                        found.push(Placement::Chunk { pack, file });
                    }
                }
                StoreObjectKind::FileManifest => {
                    for file in loaded.index.manifest_alias_candidates(&digest) {
                        if loaded.alias_manifest_digest(file)? == digest {
                            found.push(Placement::Manifest { pack, file });
                        }
                    }
                }
                _ => {}
            }
        }
        if self
            .loose
            .get(&digest)
            .is_some_and(|entry| entry.kind == code)
        {
            found.push(Placement::Loose);
        }
        Ok(found)
    }

    /// Whether some copy of `id` is registered (never content proof).
    pub(crate) fn contains(&self, id: &StoreObjectId) -> CasResult<bool> {
        self.contains_with(id, false)
    }

    /// `placements`, but the copies `horizon` excludes.
    fn durable_placements(
        &self,
        id: &StoreObjectId,
        horizon: &DurableHorizon,
    ) -> CasResult<Vec<Placement>> {
        let mut placements = self.placements(id)?;
        placements.retain(|placement| match placement {
            Placement::Record { pack, .. }
            | Placement::Chunk { pack, .. }
            | Placement::Manifest { pack, .. } => horizon
                .pack_seq
                .is_none_or(|seq| self.packs[*pack].seq < seq),
            Placement::Loose => !horizon.loose.contains(id),
        });
        Ok(placements)
    }

    /// `contains_with`, from the registrations before `horizon`.
    pub(crate) fn contains_before(
        &self,
        id: &StoreObjectId,
        positive: bool,
        horizon: &DurableHorizon,
    ) -> CasResult<bool> {
        if self.durable_placements(id, horizon)?.is_empty() {
            return self.settle(positive, || object_keys(id), false);
        }
        Ok(true)
    }

    /// `read_with`, from the registrations before `horizon`.
    pub(crate) fn read_before(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
        positive: bool,
        horizon: &DurableHorizon,
    ) -> CasResult<Option<CanonicalObject>> {
        let placements = self.durable_placements(id, horizon)?;
        self.read_placements(cas, id, positive, placements)
    }

    /// `contains`, `positive` as in `settle`.
    pub(crate) fn contains_with(&self, id: &StoreObjectId, positive: bool) -> CasResult<bool> {
        if self.placements(id)?.is_empty() {
            return self.settle(positive, || object_keys(id), false);
        }
        Ok(true)
    }

    /// Stored byte length of `id`'s first copy, from metadata only: the
    /// canonical length, except a binary body (a Tree, Step or View), which
    /// expands when decoded (`expanded_length`).
    pub(crate) fn stored_length(&self, id: &StoreObjectId) -> CasResult<Option<u64>> {
        let Some(placement) = self.placements(id)?.into_iter().next() else {
            return self.complete(|| object_keys(id), None);
        };
        self.placement_length(id, placement).map(Some)
    }

    /// What reading `id` may cost: the sum, over the copies that can be sized,
    /// of each one's decoded size (a binary record's exact expansion, else its
    /// stored length). A read decodes copies in order until one is `id`, so a
    /// copy that decodes as another Tree is paid for as well as the sound one
    /// after it. An error only when no copy can be sized.
    pub(crate) fn expanded_length(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
    ) -> CasResult<Option<u64>> {
        let placements = self.placements(id)?;
        if placements.is_empty() {
            return self.complete(|| object_keys(id), None);
        }
        let mut total: Option<u64> = None;
        let mut first_error = None;
        for placement in placements {
            let sized = match placement {
                Placement::Record { pack, ordinal } => {
                    let loaded = &self.packs[pack].pack;
                    let (code, _, location) = loaded
                        .index
                        .explicit(ordinal)
                        .ok_or_else(|| corruption(id, "pack record vanished"))?;
                    if pack::record_codec(code) == pack::CODEC_BINARY {
                        let own = id.to_string();
                        self.body(cas, pack, code, location).and_then(|body| {
                            binary_expanded_len(code, Some(&own), &body)
                                .ok_or_else(|| corruption(id, "binary record: malformed"))
                        })
                    } else {
                        self.placement_length(id, placement)
                    }
                }
                placement => self.placement_length(id, placement),
            };
            match sized {
                Ok(length) => total = Some(total.unwrap_or(0).saturating_add(length)),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match total {
            Some(total) => Ok(Some(total)),
            None => Err(first_error.unwrap_or_else(|| corruption(id, "no copy could be sized"))),
        }
    }

    fn placement_length(&self, id: &StoreObjectId, placement: Placement) -> CasResult<u64> {
        Ok(match placement {
            Placement::Record { pack, ordinal } => {
                let (_, _, location) = self.packs[pack]
                    .pack
                    .index
                    .explicit(ordinal)
                    .ok_or_else(|| corruption(id, "pack record vanished"))?;
                u64::from(location.length)
            }
            Placement::Chunk { pack, file } => {
                u64::from(self.packs[pack].pack.index.files[file].location.length)
            }
            Placement::Manifest { pack, file } => encode_object(&CanonicalObject::FileManifest(
                self.packs[pack].pack.alias_manifest(file)?,
            ))?
            .len() as u64,
            Placement::Loose => self
                .loose
                .get(&pack::raw_digest(id)?)
                .map(|entry| entry.byte_length)
                .ok_or_else(|| corruption(id, "loose object vanished"))?,
        })
    }

    /// The stored bytes of a pack placement (an explicit record or the chunk
    /// a file record stands for), unverified; `None` for other placements.
    pub(super) fn stored_bytes(
        &self,
        cas: &NativeCas,
        placement: Placement,
    ) -> CasResult<Option<Vec<u8>>> {
        match placement {
            Placement::Record { pack, ordinal } => {
                let Some((kind, _, location)) = self.packs[pack].pack.index.explicit(ordinal)
                else {
                    return Ok(None);
                };
                self.body(cas, pack, kind, location).map(Some)
            }
            Placement::Chunk { pack, file } => {
                let location = self.packs[pack].pack.index.files[file].location;
                self.body(cas, pack, FILE_KIND, location).map(Some)
            }
            Placement::Manifest { .. } | Placement::Loose => Ok(None),
        }
    }

    pub(super) fn read_placement(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
        placement: Placement,
    ) -> CasResult<CanonicalObject> {
        match placement {
            Placement::Record { pack, ordinal } => {
                let loaded = &self.packs[pack].pack;
                let (kind, _, location) = loaded
                    .index
                    .explicit(ordinal)
                    .ok_or_else(|| corruption(id, "pack record vanished"))?;
                validate_pack_record(id, &self.body(cas, pack, kind, location)?)
            }
            Placement::Chunk { pack, file } => {
                let loaded = &self.packs[pack].pack;
                let record = loaded.index.files[file];
                let (_, chunk_id) = loaded.alias_ids(file)?;
                let object = validate_file_record_chunk(
                    chunk_id,
                    &self.body(cas, pack, FILE_KIND, record.location)?,
                    record.recipe,
                )?;
                if &object.object_id() != id {
                    return Err(CasError::IdMismatch {
                        expected: id.clone(),
                        actual: object.object_id().to_string(),
                    });
                }
                Ok(object)
            }
            Placement::Manifest { pack, file } => {
                let manifest = self.packs[pack].pack.alias_manifest(file)?;
                let actual = StoreObjectId::FileManifest(manifest.id().clone());
                if &actual != id {
                    return Err(CasError::IdMismatch {
                        expected: id.clone(),
                        actual: actual.to_string(),
                    });
                }
                Ok(CanonicalObject::FileManifest(manifest))
            }
            Placement::Loose => {
                let entry = self
                    .loose
                    .get(&pack::raw_digest(id)?)
                    .copied()
                    .ok_or_else(|| corruption(id, "loose object vanished"))?;
                let object = cas.read_loose(id).map_err(|error| match error {
                    CasError::NotFound { .. } => {
                        corruption(id, "registered loose object is missing")
                    }
                    other => other,
                })?;
                if encode_object(&object)?.len() as u64 != entry.byte_length {
                    return Err(corruption(id, "loose object length differs from its row"));
                }
                Ok(object)
            }
        }
    }

    /// The first copy of `id` that verifies against `id`. `Ok(None)` when no
    /// copy is registered (and the catalog is complete); when every copy
    /// fails, the first error.
    pub(crate) fn read(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
    ) -> CasResult<Option<CanonicalObject>> {
        self.read_with(cas, id, false)
    }

    /// `read`, `positive` as in `settle`.
    pub(crate) fn read_with(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
        positive: bool,
    ) -> CasResult<Option<CanonicalObject>> {
        let placements = self.placements(id)?;
        self.read_placements(cas, id, positive, placements)
    }

    fn read_placements(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
        positive: bool,
        placements: Vec<Placement>,
    ) -> CasResult<Option<CanonicalObject>> {
        if placements.is_empty() {
            return self.settle(positive, || object_keys(id), None);
        }
        let mut first_error = None;
        for placement in placements {
            match self.read_placement(cas, id, placement) {
                Ok(object) => return Ok(Some(object)),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| corruption(id, "no readable copy")))
    }

    /// Streams a verified chunk: a pack copy is verified before `consume`
    /// sees it; a loose file is streamed and verified as it is read.
    pub(crate) fn stream_chunk(
        &self,
        cas: &NativeCas,
        chunk_id: &ChunkId,
        consume: &mut impl FnMut(&[u8]),
    ) -> CasResult<u64> {
        let id = StoreObjectId::ChunkRaw(chunk_id.clone());
        let placements = self.placements(&id)?;
        if placements.is_empty() {
            self.complete(|| object_keys(&id), ())?;
            return Err(CasError::NotFound {
                kind: StoreObjectKind::ChunkRaw,
                id: chunk_id.to_string(),
            });
        }
        let mut first_error = None;
        for placement in placements {
            if placement == Placement::Loose {
                return cas.stream_loose_chunk(&id, consume);
            }
            match self.read_placement(cas, &id, placement) {
                Ok(CanonicalObject::ChunkRaw(chunk)) => {
                    consume(chunk.bytes());
                    return Ok(chunk.byte_length());
                }
                Ok(_) => {
                    first_error.get_or_insert(corruption(&id, "pack copy is not a chunk"));
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| corruption(&id, "no readable copy")))
    }

    /// Every registered content object: explicit content records, the chunk
    /// and the manifest each file record stands for, and loose objects of
    /// every kind. Records whose identity cannot be rebuilt are
    /// returned as errors.
    pub(crate) fn content_objects(&self) -> (Vec<StoreObjectId>, Vec<CasError>) {
        let mut ids = Vec::new();
        let mut errors = Vec::new();
        for registered in &self.packs {
            let loaded = &registered.pack;
            for kind in [StoreObjectKind::ChunkRaw, StoreObjectKind::FileManifest] {
                for ordinal in loaded.index.kind_range(pack::kind_code(kind)) {
                    if let Some((_, digest, _)) = loaded.index.explicit(ordinal) {
                        match pack::object_id_of(kind, digest) {
                            Ok(id) => ids.push(id),
                            Err(error) => errors.push(error),
                        }
                    }
                }
            }
            for file in 0..loaded.index.files.len() {
                match loaded.alias_ids(file) {
                    Ok((_, chunk)) => ids.push(StoreObjectId::ChunkRaw(chunk)),
                    Err(error) => errors.push(error),
                }
                match loaded
                    .alias_manifest_digest(file)
                    .and_then(|digest| pack::object_id_of(StoreObjectKind::FileManifest, &digest))
                {
                    Ok(id) => ids.push(id),
                    Err(error) => errors.push(error),
                }
            }
        }
        for (digest, entry) in &self.loose {
            match pack::kind_of_code(entry.kind)
                .ok_or_else(|| pack::pack_corruption(&self_path(), "loose object kind"))
                .and_then(|kind| pack::object_id_of(kind, digest))
            {
                Ok(id) => ids.push(id),
                Err(error) => errors.push(error),
            }
        }
        (ids, errors)
    }

    /// Where `id`'s first copy is (`CasLocation`), from metadata.
    pub(crate) fn locate(
        &self,
        cas: &NativeCas,
        id: &StoreObjectId,
    ) -> CasResult<Option<CasLocation>> {
        let Some(placement) = self.placements(id)?.into_iter().next() else {
            return self.complete(|| object_keys(id), None);
        };
        let length = self.placement_length(id, placement)?;
        let packed = |pack: usize, location: Location| {
            let registered = &self.packs[pack];
            let loaded = &registered.pack;
            // A pack v2 record has no bytes of its own on disk: its location
            // is the stored (compressed) bytes of the block that holds it.
            let offset = loaded
                .index
                .blocks
                .get(location.block as usize)
                .map_or(0, |block| block.offset + 5);
            if loaded.is_inline() {
                return CasLocation::Inline {
                    pack: loaded.path.clone(),
                    database: cas
                        .root
                        .join(crate::scm_v1::layout::METADATA_DIR_NAME)
                        .join(crate::scm_v1::layout::SQLITE_FILE_NAME),
                    pack_seq: registered.seq,
                    offset,
                    length,
                };
            }
            CasLocation::Packed {
                pack: loaded.path.clone(),
                offset,
                length,
            }
        };
        Ok(Some(match placement {
            Placement::Record { pack, ordinal } => {
                let (_, _, location) = self.packs[pack]
                    .pack
                    .index
                    .explicit(ordinal)
                    .ok_or_else(|| corruption(id, "pack record vanished"))?;
                packed(pack, location)
            }
            Placement::Chunk { pack, file } | Placement::Manifest { pack, file } => {
                packed(pack, self.packs[pack].pack.index.files[file].location)
            }
            Placement::Loose => CasLocation::Loose {
                path: cas.object_path(id)?,
                length,
            },
        }))
    }
}

/// The keys a question about object `id` asks of a pack's keys row: its
/// explicit record, and for a chunk or a manifest the file record aliases
/// that may stand for it (a whole chunk is named by its FileId).
pub(super) fn object_keys(id: &StoreObjectId) -> CasResult<Vec<super::keys::Key>> {
    use super::keys::{self, key};
    let raw = pack::raw_digest(id)?;
    let mut asked = vec![keys::explicit_key(pack::kind_code(id.kind()), &raw)];
    match id.kind() {
        StoreObjectKind::ChunkRaw => {
            asked.push(key(keys::CHUNK_ALIAS_TAG, &raw));
            asked.push(key(keys::FILE_RECORD_TAG, &raw));
        }
        StoreObjectKind::FileManifest => asked.push(key(keys::MANIFEST_ALIAS_TAG, &raw)),
        _ => {}
    }
    Ok(asked)
}

/// The keys a question about File `file_id` (its manifests, its length)
/// asks: the FileId section and the file records.
pub(super) fn file_keys(file_id: &FileId) -> Vec<super::keys::Key> {
    use super::keys::{self, key};
    let raw = file_id.digest_bytes();
    vec![
        key(keys::FILEID_SECTION_TAG, &raw),
        key(keys::FILE_RECORD_TAG, &raw),
    ]
}

/// A file record's body as its chunk: named in the file domain for a `whole`
/// record, else as any raw chunk.
pub(super) fn validate_file_record_chunk(
    chunk_id: ChunkId,
    body: &[u8],
    recipe: Recipe,
) -> CasResult<CanonicalObject> {
    let id = StoreObjectId::ChunkRaw(chunk_id);
    if recipe != Recipe::Whole {
        return validate_stored_bytes(&id, body);
    }
    match Chunk::whole(body.to_vec()) {
        Ok(chunk) if StoreObjectId::ChunkRaw(chunk.id().clone()) == id => {
            Ok(CanonicalObject::ChunkRaw(chunk))
        }
        Ok(chunk) => Err(CasError::IdMismatch {
            expected: id,
            actual: chunk.id().to_string(),
        }),
        Err(error) => Err(CasError::Corruption {
            kind: StoreObjectKind::ChunkRaw,
            id: id.to_string(),
            reason: format!("invalid whole file chunk: {error}"),
        }),
    }
}

// A whole file is one record of its pack: its largest size is a record's.
const _: () = assert!(layrs_core::scm::WHOLE_MAX_BYTES as usize <= pack::MAX_RECORD_BYTES);
