//! Writes a group of registered packs again as one: a batch's own under the
//! Store lock, maintenance's built outside it.
use super::pack::{self, FILE_KIND, FileIdentity, PackBuilder, Recipe};
use super::*;
use crate::scm_v1::forced::forced;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

/// Candidates of at most this many raw bytes are copied clustered
/// (`copy_clustered`, held in memory meanwhile).
const CLUSTER_MAX_RAW: u64 = 64 * 1024 * 1024;

/// Raw bytes a clustered pack's records share a block up to.
pub(super) const CLUSTER_BLOCK: usize = 256 * 1024;

/// Raw bytes Trees share a block up to in a clustered copy: the versions of a
/// folder compress against more of the ones before them.
pub(super) const TREE_CLUSTER_BLOCK: usize = 1024 * 1024;

/// Where a record goes in a clustered copy: its kind, then for a Tree its
/// first and last entry names (as stored), which the versions of one folder
/// mostly share.
type ClusterKey = (u8, Vec<u8>, Vec<u8>);

/// Whether a kind is written with its batch's other history records: a
/// clustered copy keeps each batch's Step, RepositoryView, Operation and
/// StepObservations together, in the order they were written, so the ids
/// they share compress against each other.
fn in_batch_group(code: u8) -> bool {
    code == pack::kind_code(StoreObjectKind::Step)
        || code == pack::kind_code(StoreObjectKind::RepositoryView)
        || pack::is_history_code(code)
}

/// Where a record sits in its block: copies keep the order records were
/// written in.
fn record_offset(index: &pack::PackIndex, record: pack::RecordRef) -> u32 {
    match record {
        pack::RecordRef::Explicit(ordinal) => index
            .explicit(ordinal)
            .map_or(0, |(_, _, location)| location.offset),
        pack::RecordRef::File(file) => index
            .files
            .get(file)
            .map_or(0, |record| record.location.offset),
    }
}

/// A record of a clustered copy: (lineage key, block read, offset in it,
/// candidate, record).
type ClusterRecord = (ClusterKey, usize, u32, usize, pack::RecordRef);

fn cluster_key(loaded: &LoadedPack, raw: &[u8], record: pack::RecordRef) -> ClusterKey {
    let pack::RecordRef::Explicit(ordinal) = record else {
        return (FILE_KIND, Vec::new(), Vec::new());
    };
    let Some((code, _, location)) = loaded.index.explicit(ordinal) else {
        return (0, Vec::new(), Vec::new());
    };
    if in_batch_group(code) {
        let step = pack::kind_code(StoreObjectKind::Step);
        return (step, Vec::new(), Vec::new());
    }
    if code != pack::kind_code(StoreObjectKind::Tree) {
        return (code, Vec::new(), Vec::new());
    }
    // A key only orders records: a malformed body gets an empty one (the
    // copy validates it).
    let (first, last) = pack::record_body(raw, location, code, &loaded.path)
        .ok()
        .and_then(tree_binary_bounds)
        .unwrap_or_default();
    (code, first, last)
}

/// A logical object's identity: kind code and raw id.
pub(crate) type Identity = (u8, [u8; 32]);

/// One logical object of a pack by its form and identity: what a
/// consolidated pack's ordinal is found by for every old ordinal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum LogicalKey {
    /// An explicit record: kind code and raw id.
    Explicit(u8, [u8; 32]),
    /// The chunk a file record (raw FileId) stands for.
    ChunkAlias([u8; 32]),
    /// The recipe manifest a file record (raw FileId) stands for.
    ManifestAlias([u8; 32]),
}

/// One registered pack written into a consolidated one.
#[derive(Debug)]
pub(crate) struct ConsolidatedPack {
    pub(crate) seq: i64,
    pub(crate) name: OsString,
    /// Whether it is registered inline (its image row goes with it).
    pub(crate) inline: bool,
    /// Its registered metadata digest.
    pub(crate) digest: [u8; 32],
    /// The new ordinal of each of its logical ordinals.
    pub(crate) ordinals: Vec<u64>,
    /// The identity of each of its logical ordinals, from its own index.
    pub(crate) identities: Vec<Identity>,
}

/// Registered packs written into one new pack, published durably but not
/// registered yet.
#[derive(Debug)]
pub(crate) struct Consolidation {
    /// The new pack: name, metadata digest, logical entries.
    pub(crate) pack: (OsString, [u8; 32], u64),
    /// Its keys row.
    pub(crate) keys: super::keys::PackKeys,
    /// Its image when it is registered inline.
    pub(crate) inline: Option<Vec<u8>>,
    pub(crate) packs: Vec<ConsolidatedPack>,
    /// The identity of each logical ordinal of the new pack, from its own
    /// index (independent of the remap).
    pub(crate) identities: Vec<Identity>,
}

/// A consolidation candidate: its registration (sequence, name, metadata
/// digest) and whether it is an inline image.
pub(crate) type CandidatePack = (i64, OsString, [u8; 32], bool);

/// Name prefix of a maintenance pack being built (`.maint-…tmp`).
const MAINTENANCE_PREFIX: &str = "maint-";

/// `MAINTENANCE_PREFIX` as a directory entry starts.
const MAINTENANCE_TEMPORARY: &str = ".maint-";

/// Whether `name` is a maintenance pack being built (or left by a crash).
pub(super) fn maintenance_temporary(name: &OsStr) -> bool {
    name.as_encoded_bytes()
        .starts_with(MAINTENANCE_TEMPORARY.as_bytes())
}

/// A maintenance consolidation built outside the exclusive Store lock
/// (`NativeCas::build_maintenance`), not yet published, with its remap.
pub(crate) struct BuiltPack {
    open: OpenPack,
    consolidation: Consolidation,
}

/// Each candidate's logical keys with their identities, for the remap.
type CandidateKeys = Vec<Vec<(LogicalKey, Identity)>>;

/// Which side of a record copy failed: reading or verifying the candidate's
/// record (the candidate is at fault), or writing the new pack (it is not).
enum CopyFailure {
    Source(CasError),
    Target(CasError),
}

impl From<CasError> for CopyFailure {
    fn from(error: CasError) -> Self {
        Self::Source(error)
    }
}

/// Why a consolidation stopped: the candidate (position in the catalog)
/// whose record could not be copied, when one did.
#[derive(Debug)]
pub(crate) struct ConsolidationFailure {
    pub(crate) pack: Option<usize>,
    pub(crate) error: CasError,
}

/// A consolidation's output stays inline up to this size only: a larger merged
/// pack becomes a file, so merged history does not accumulate in the database.
const MERGED_INLINE_MAX: usize = 64 * 1024;

impl LoadedPack {
    /// The identity and form of each logical ordinal of this pack.
    fn logical_keys(&self) -> CasResult<Vec<(LogicalKey, Identity)>> {
        let index = &self.index;
        let chunk = pack::kind_code(StoreObjectKind::ChunkRaw);
        let manifest = pack::kind_code(StoreObjectKind::FileManifest);
        let mut keys = Vec::with_capacity(usize::try_from(index.logical_count()).unwrap_or(0));
        for ordinal in 0..index.explicit_count() {
            let (code, id, _) = index
                .explicit(ordinal)
                .ok_or_else(|| pack::pack_corruption(&self.path, "pack record vanished"))?;
            keys.push((LogicalKey::Explicit(code, *id), (code, *id)));
        }
        for file in 0..index.files.len() {
            let record = index.files[file];
            keys.push((
                LogicalKey::ChunkAlias(record.file_id),
                (chunk, record.chunk_id),
            ));
            keys.push((
                LogicalKey::ManifestAlias(record.file_id),
                (manifest, self.alias_manifest_digest(file)?),
            ));
        }
        Ok(keys)
    }
}

impl NativeCas {
    /// Writes the registered packs at `candidates` (positions in `catalog`)
    /// into one new pack and publishes it durably. Each block of each candidate
    /// is read once (its checksum checked), and every record copied is first
    /// verified against its id; a record held by several candidates is written
    /// once. The caller registers the new pack, remaps every admission bitmap
    /// and unregisters the old packs in one transaction. A failure names the
    /// candidate it came from, when one did, so it can be left out.
    pub(crate) fn consolidate_packs(
        &self,
        catalog: &RegisteredCatalog,
        candidates: &[usize],
    ) -> Result<Consolidation, ConsolidationFailure> {
        let _span = crate::perf::span("cas.consolidate");
        let general = |error| ConsolidationFailure { pack: None, error };
        let mut open = self
            .open_new_pack(self.inline_pack_limit().min(MERGED_INLINE_MAX))
            .map_err(general)?;
        let (packs, keys_of) = self.copy_candidates(catalog, candidates, &mut open)?;
        let (pack, inline, _, pack_keys) = self.publish_pack(open).map_err(general)?;
        self.finish_consolidation(pack, inline, pack_keys, packs, keys_of)
    }

    /// Copies every record of the `candidates` (positions in `catalog`)
    /// into `open`, each block read once and each record verified against
    /// its id; a record held by several candidates is written once. Returns
    /// each candidate's registration and logical keys, for the remap.
    fn copy_candidates(
        &self,
        catalog: &RegisteredCatalog,
        candidates: &[usize],
        open: &mut OpenPack,
    ) -> Result<(Vec<CandidatePack>, CandidateKeys), ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let mut explicit_written: HashSet<(u8, [u8; 32])> = HashSet::new();
        let mut files_written: HashMap<[u8; 32], FileIdentity> = HashMap::new();
        // A File kept whole in one candidate and as a v1 file record in another
        // (received): the whole record keeps the file record, the v1 chunk and
        // manifest are copied as explicit records. Both identities stay.
        let whole_files: HashSet<[u8; 32]> = candidates
            .iter()
            .filter_map(|position| catalog.packs.get(*position))
            .flat_map(|registered| registered.pack.index.files.iter())
            .filter(|record| record.recipe == Recipe::Whole)
            .map(|record| record.file_id)
            .collect();
        let mut packs = Vec::with_capacity(candidates.len());
        let mut keys_of = Vec::with_capacity(candidates.len());
        // Candidates that fit in memory are copied clustered: every record read
        // first, then written grouped by kind and, for Trees, by folder
        // lineage, in larger blocks.
        let raw_total: u64 = candidates
            .iter()
            .filter_map(|position| catalog.packs.get(*position))
            .flat_map(|registered| registered.pack.index.blocks.iter())
            .map(|block| u64::from(block.raw_len))
            .sum();
        if raw_total <= self.cluster_max_raw() {
            return self.copy_clustered(catalog, candidates, open, &whole_files);
        }
        // Past the clustering bound, each block's records keep the order
        // they were written in. Blocks keep the default target: this copy
        // mixes kinds, and a cold read of one file would decompress a whole
        // shared block.
        for &position in candidates {
            // Only what the candidate's own bytes prove (corruption, a wrong
            // id, a registered file missing) names it; a plain I/O failure (a
            // scanner holding the file, a flaky volume) is general and retried
            // later.
            let failed = |error: CasError| match error {
                error @ CasError::Io { .. } => ConsolidationFailure { pack: None, error },
                error => ConsolidationFailure {
                    pack: Some(position),
                    error,
                },
            };
            let registered = catalog.packs.get(position).ok_or_else(|| {
                failed(io_error(
                    "consolidate CAS packs",
                    &self.objects_dir,
                    io::Error::other("candidate pack is not registered"),
                ))
            })?;
            let loaded = &registered.pack;
            let index = &loaded.index;
            let keys = loaded.logical_keys().map_err(failed)?;
            for (block, mut records) in index.records_by_block().into_iter().enumerate() {
                if records.is_empty() {
                    continue;
                }
                records.sort_by_key(|record| record_offset(index, *record));
                let raw = catalog
                    .checked_block(self, position, block as u32)
                    .map_err(failed)?;
                for record in records {
                    self.copy_record(
                        open,
                        loaded,
                        &raw,
                        record,
                        &whole_files,
                        &mut explicit_written,
                        &mut files_written,
                    )
                    .map_err(|failure| match failure {
                        CopyFailure::Source(error) => failed(error),
                        // A write error (disk full) blames no candidate.
                        CopyFailure::Target(error) => general(error),
                    })?;
                    self.spill_if_over(open).map_err(general)?;
                }
            }
            keys_of.push(keys);
            packs.push((
                registered.seq,
                loaded.name.clone(),
                index.digest,
                loaded.is_inline(),
            ));
        }
        Ok((packs, keys_of))
    }

    /// `copy_candidates`, clustered: every record of every candidate is read
    /// (each block once, kept in memory), then written in lineage order (by
    /// kind; Trees by their first and last entry names, the versions of one
    /// folder) into larger blocks. The same records, checks and remap as the
    /// plain copy; only their places differ.
    ///
    /// Within a group records keep their places in the candidates
    /// (candidate, block, offset), so the versions of a folder stay in the
    /// order they were written, and each batch's Step, RepositoryView,
    /// Operations and StepObservations stay together. Candidates come in
    /// registration order: the order their batches were written, until a
    /// consolidation of packs that were not adjacent registers older records
    /// after newer ones (a locality heuristic, not a chronology).
    fn copy_clustered(
        &self,
        catalog: &RegisteredCatalog,
        candidates: &[usize],
        open: &mut OpenPack,
        whole_files: &HashSet<[u8; 32]>,
    ) -> Result<(Vec<CandidatePack>, CandidateKeys), ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let failed = |position: usize, error: CasError| match error {
            error @ CasError::Io { .. } => ConsolidationFailure { pack: None, error },
            error => ConsolidationFailure {
                pack: Some(position),
                error,
            },
        };
        let mut packs = Vec::with_capacity(candidates.len());
        let mut keys_of = Vec::with_capacity(candidates.len());
        let mut loaded_of: Vec<&LoadedPack> = Vec::with_capacity(candidates.len());
        let mut raws: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut records: Vec<ClusterRecord> = Vec::new();
        let read_span = crate::perf::span("cas.cluster_read");
        for (candidate, &position) in candidates.iter().enumerate() {
            let registered = catalog.packs.get(position).ok_or_else(|| {
                failed(
                    position,
                    io_error(
                        "consolidate CAS packs",
                        &self.objects_dir,
                        io::Error::other("candidate pack is not registered"),
                    ),
                )
            })?;
            let loaded = &registered.pack;
            let index = &loaded.index;
            keys_of.push(loaded.logical_keys().map_err(|e| failed(position, e))?);
            for (block, block_records) in index.records_by_block().into_iter().enumerate() {
                if block_records.is_empty() {
                    continue;
                }
                let raw = catalog
                    .checked_block(self, position, block as u32)
                    .map_err(|e| failed(position, e))?;
                for record in block_records {
                    let key = cluster_key(loaded, &raw, record);
                    let offset = record_offset(index, record);
                    records.push((key, raws.len(), offset, candidate, record));
                }
                raws.push(raw);
            }
            loaded_of.push(loaded);
            packs.push((
                registered.seq,
                loaded.name.clone(),
                index.digest,
                loaded.is_inline(),
            ));
        }
        drop(read_span);
        {
            let _span = crate::perf::span("cas.cluster_sort");
            records.sort_by(|left, right| {
                (&left.0, left.1, left.2).cmp(&(&right.0, right.1, right.2))
            });
        }
        let _write_span = crate::perf::span("cas.cluster_write");
        let mut explicit_written: HashSet<(u8, [u8; 32])> = HashSet::new();
        let mut files_written: HashMap<[u8; 32], FileIdentity> = HashMap::new();
        let tree = pack::kind_code(StoreObjectKind::Tree);
        let mut group = None;
        for ((code, _, _), at, _, candidate, record) in records {
            // Each group starts a block.
            if group != Some(code) {
                if group.is_some() {
                    let path = open.path.clone();
                    open.builder
                        .cut_block(&mut open.sink)
                        .map_err(|error| general(io_error("write CAS pack", &path, error)))?;
                }
                open.builder.set_block_target(if code == tree {
                    TREE_CLUSTER_BLOCK
                } else {
                    CLUSTER_BLOCK
                });
                group = Some(code);
            }
            let position = candidates[candidate];
            self.copy_record(
                open,
                loaded_of[candidate],
                &raws[at],
                record,
                whole_files,
                &mut explicit_written,
                &mut files_written,
            )
            .map_err(|failure| match failure {
                CopyFailure::Source(error) => failed(position, error),
                CopyFailure::Target(error) => general(error),
            })?;
            self.spill_if_over(open).map_err(general)?;
        }
        crate::perf::count("cas.consolidate_clustered", 1);
        Ok((packs, keys_of))
    }

    /// The consolidation of the published `pack` (with its `inline` image
    /// and keys row): each candidate's admitted ordinals remapped by
    /// identity into the new pack, for `consolidation::register`.
    fn finish_consolidation(
        &self,
        pack: PackRegistration,
        inline: Option<Vec<u8>>,
        pack_keys: super::keys::PackKeys,
        packs: Vec<CandidatePack>,
        keys_of: CandidateKeys,
    ) -> Result<Consolidation, ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let new = match &inline {
            Some(image) => self
                .inline_pack(&pack.0, Arc::from(image.as_slice()), true)
                .map_err(general)?,
            None => Arc::new(
                self.load_pack_from_disk(&PacksDirectory::default(), &pack.0)
                    .map_err(general)?,
            ),
        };
        Self::remap_consolidation(&new, pack, inline, pack_keys, packs, keys_of)
    }

    /// The consolidation registered for `pack`, whose index `new` is: each
    /// candidate's logical keys mapped by identity to an ordinal of `new`.
    /// Depends on no admission bitmap (`consolidation::register` reads the
    /// current ones).
    fn remap_consolidation(
        new: &LoadedPack,
        pack: PackRegistration,
        inline: Option<Vec<u8>>,
        pack_keys: super::keys::PackKeys,
        packs: Vec<CandidatePack>,
        keys_of: CandidateKeys,
    ) -> Result<Consolidation, ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let index = &new.index;
        let missing = || {
            general(pack::pack_corruption(
                &new.path,
                "consolidated pack lacks a record",
            ))
        };
        let identities = new
            .logical_keys()
            .map_err(general)?
            .into_iter()
            .map(|(_, identity)| identity)
            .collect();
        let packs = packs
            .into_iter()
            .zip(keys_of)
            .map(|((seq, name, digest, inline), keys)| {
                let mut ordinals = Vec::with_capacity(keys.len());
                let mut old_identities = Vec::with_capacity(keys.len());
                for (key, identity) in keys {
                    // By identity: an alias only when the new file record
                    // stands for exactly this object, else the explicit record
                    // it was copied as.
                    let explicit = || index.find(identity.0, &identity.1).map(|o| o as u64);
                    let ordinal = match key {
                        LogicalKey::Explicit(code, id) => {
                            index.find(code, &id).map(|ordinal| ordinal as u64)
                        }
                        LogicalKey::ChunkAlias(file_id) => index
                            .find_file(&file_id)
                            .filter(|file| index.files[*file].chunk_id == identity.1)
                            .map(|file| index.chunk_alias_ordinal(file))
                            .or_else(explicit),
                        LogicalKey::ManifestAlias(file_id) => index
                            .find_file(&file_id)
                            .filter(|file| {
                                new.alias_manifest_digest(*file)
                                    .is_ok_and(|digest| digest == identity.1)
                            })
                            .map(|file| index.manifest_alias_ordinal(file))
                            .or_else(explicit),
                    }
                    .ok_or_else(missing)?;
                    ordinals.push(ordinal);
                    old_identities.push(identity);
                }
                Ok(ConsolidatedPack {
                    seq,
                    name,
                    inline,
                    digest,
                    ordinals,
                    identities: old_identities,
                })
            })
            .collect::<Result<Vec<_>, ConsolidationFailure>>()?;
        Ok(Consolidation {
            keys: pack_keys,
            pack,
            inline,
            packs,
            identities,
        })
    }

    /// Builds, outside the exclusive Store lock, the consolidation of
    /// `candidates`: a sealed, synced and verified pack file under a temporary
    /// name in the packs directory, which orphan collection ignores (not a pack
    /// name) and which is unlinked if it is dropped unpublished.
    /// `publish_maintenance` publishes it under the exclusive lock.
    pub(crate) fn build_maintenance(
        &self,
        catalog: &Arc<RegisteredCatalog>,
        candidates: &[usize],
    ) -> Result<BuiltPack, ConsolidationFailure> {
        let _span = crate::perf::span("cas.maintenance_build");
        let general = |error| ConsolidationFailure { pack: None, error };
        let mut open = self.open_maintenance_pack().map_err(general)?;
        // A hold keeps the candidates' files open while they are copied, up
        // to `HELD_PACKS_MAX` of them (no group budget bounds a maintenance
        // pass); the others are opened for each block, as without a hold.
        let hold = catalog.hold_pack_files();
        let (packs, keys_of) = self.copy_candidates(catalog, candidates, &mut open)?;
        drop(hold);
        let builder = std::mem::replace(&mut open.builder, empty_builder());
        let sealed = {
            let _span = crate::perf::span("cas.maintenance_seal");
            builder
                .finish(&mut open.sink)
                .map_err(|error| general(io_error("write CAS pack index", &open.path, error)))?
        };
        {
            let _span = crate::perf::span("cas.maintenance_sync");
            open.file()
                .map_err(general)?
                .file()
                .sync_all()
                .map_err(|error| general(io_error("sync CAS pack", &open.path, error)))?;
        }
        {
            let _span = crate::perf::span("cas.maintenance_verify");
            pack::verify_written(open.file().map_err(general)?.file(), &open.path, &sealed)
                .map_err(general)?;
        }
        // The remap too, from the verified file under its temporary name and
        // for the name it is published under: the exclusive session only
        // publishes it and registers it against the current bitmaps.
        let temporary = open
            .path
            .file_name()
            .map(OsStr::to_os_string)
            .ok_or_else(|| general(pack::pack_corruption(&open.path, "no file name")))?;
        let new = self
            .load_pack_from_disk(&PacksDirectory::default(), &temporary)
            .map_err(general)?;
        // The file read back is the one written and verified: its index digest
        // is the sealed one.
        if new.index.digest != sealed.digest {
            return Err(general(pack::pack_corruption(
                &open.path,
                "maintenance pack changed after it was verified",
            )));
        }
        let _span = crate::perf::span("cas.maintenance_remap");
        let consolidation = Self::remap_consolidation(
            &new,
            (pack::new_pack_name(), sealed.digest, sealed.logical),
            None,
            sealed.keys,
            packs,
            keys_of,
        )?;
        Ok(BuiltPack {
            open,
            consolidation,
        })
    }

    /// Under the exclusive Store lock: publishes `built` under a pack name
    /// (no clobber) and returns what `consolidation::register` registers.
    /// The caller checked first that every candidate is still registered as
    /// it was when the pack was built.
    pub(crate) fn publish_maintenance(
        &self,
        built: BuiltPack,
    ) -> Result<Consolidation, ConsolidationFailure> {
        let general = |error| ConsolidationFailure { pack: None, error };
        let BuiltPack {
            mut open,
            consolidation,
        } = built;
        let path = open.path.clone();
        let objects = self.pinned_objects().map_err(general)?;
        let packs_path = self.objects_dir.join(PACKS_DIR);
        let packs_dir = objects
            .ensure_child_unsynced(OsStr::new(PACKS_DIR))
            .map_err(|error| general(io_error("open CAS packs directory", &packs_path, error)))?;
        let name = consolidation.pack.0.clone();
        let target = packs_path.join(&name);
        if publish_no_clobber(open.file().map_err(general)?, &packs_dir, &name).map_err(general)? {
            return Err(general(io_error(
                "publish CAS pack",
                &target,
                io::Error::new(io::ErrorKind::AlreadyExists, "pack name collision"),
            )));
        }
        // From here the file is the published pack: never unlink it.
        open.published = true;
        let installed = packs_dir
            .open_file(&name)
            .map_err(|error| general(io_error("reread published CAS pack", &target, error)))?;
        if !open.file().map_err(general)?.same_file(&installed) {
            return Err(general(pack::pack_corruption(
                &target,
                "published pack is not the file written",
            )));
        }
        // As an ordinary publication: `packs` may have just been created (the
        // first on-disk pack of a Store), so its entry in `objects` must be
        // durable before the catalog drops the sources.
        for (directory, directory_path) in
            [(&packs_dir, &packs_path), (&objects, &self.objects_dir)]
        {
            sync_directory_compatible(directory.sync()).map_err(|error| {
                general(io_error("sync CAS packs directory", directory_path, error))
            })?;
        }
        self.cleanup_published_staging(open.file().map_err(general)?, &path, false)
            .map_err(general)?;
        crate::perf::count("cas.maintenance_published", consolidation.pack.2);
        Ok(consolidation)
    }

    /// A new pack file for maintenance, in the packs directory under a
    /// temporary name (`.maint-<id>.tmp`), with no staging lease: it is
    /// never staging, and orphan collection keeps only pack names.
    fn open_maintenance_pack(&self) -> CasResult<OpenPack> {
        let objects = self.pinned_objects()?;
        let packs_path = self.objects_dir.join(PACKS_DIR);
        let packs = objects
            .ensure_child_unsynced(OsStr::new(PACKS_DIR))
            .map_err(|error| io_error("open CAS packs directory", &packs_path, error))?;
        let mut last_error = None;
        for _ in 0..64 {
            let name = format!(".{MAINTENANCE_PREFIX}{}.tmp", staging_name());
            match packs.create_file(OsStr::new(&name)) {
                Ok(file) => {
                    let path = packs_path.join(&name);
                    let mut sink = PackSink::File { file, _lease: None };
                    let builder = PackBuilder::start(&mut sink)
                        .map_err(|error| io_error("write CAS pack", &path, error))?;
                    return Ok(OpenPack {
                        sink,
                        path,
                        builder,
                        published: false,
                        inline_limit: 0,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => return Err(io_error("create CAS pack", &packs_path, error)),
            }
        }
        Err(io_error(
            "allocate CAS pack",
            &packs_path,
            last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "collision")),
        ))
    }

    /// Removes the temporary maintenance packs a crashed pass left behind,
    /// through the pinned packs directory (never through a link). Only
    /// under the maintenance lock: no pass is building one.
    pub(crate) fn remove_stale_maintenance_packs(&self) -> CasResult<usize> {
        let packs_path = self.objects_dir.join(PACKS_DIR);
        let packs = match self.pinned_objects()?.open_child(OsStr::new(PACKS_DIR)) {
            Ok(packs) => packs,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(io_error("pin CAS packs", &packs_path, error)),
        };
        let names: Vec<OsString> = std::fs::read_dir(&packs_path)
            .map_err(|error| io_error("list CAS packs directory", &packs_path, error))?
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .filter(|name| maintenance_temporary(name))
            .collect();
        let mut removed = 0;
        for name in names {
            if packs
                .open_file(&name)
                .and_then(|file| file.unlink())
                .is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// Copies one record of `loaded` from its decompressed block `raw` into
    /// `open`, verified against its id, unless an equal one was copied.
    #[allow(clippy::too_many_arguments)]
    fn copy_record(
        &self,
        open: &mut OpenPack,
        loaded: &LoadedPack,
        raw: &[u8],
        record: pack::RecordRef,
        whole_files: &HashSet<[u8; 32]>,
        explicit_written: &mut HashSet<(u8, [u8; 32])>,
        files_written: &mut HashMap<[u8; 32], FileIdentity>,
    ) -> Result<(), CopyFailure> {
        let index = &loaded.index;
        let path = open.path.clone();
        let write = |error| CopyFailure::Target(io_error("write CAS pack", &path, error));
        let sink = &mut open.sink;
        match record {
            pack::RecordRef::Explicit(ordinal) => {
                let (code, id, location) = index
                    .explicit(ordinal)
                    .ok_or_else(|| pack::pack_corruption(&loaded.path, "pack record vanished"))?;
                let id = *id;
                // A history record keeps its sequence and Space; a duplicate
                // must be equal, bytes and sequence.
                if pack::is_history_code(code) {
                    let entry = index.history_entry(ordinal).ok_or_else(|| {
                        pack::pack_corruption(&loaded.path, "history record has no entry")
                    })?;
                    // Its block was checked against its registered hash
                    // (`checked_block`).
                    let stored = pack::record_body(raw, location, code, &loaded.path)?;
                    let body = history_canonical(stored, &loaded.path)?;
                    // Consolidation retires the sources: a copied history
                    // record must decode to the id its key names, in
                    // canonical bytes, in the Space its entry names.
                    decode_history_record(code, &id, &body, index.space_of(entry))
                        .map_err(|reason| pack::pack_corruption(&loaded.path, reason))?;
                    open.builder
                        .add_history_record(
                            sink,
                            code,
                            id,
                            &body,
                            entry.sequence,
                            index.space_of(entry).map(str::to_owned),
                        )
                        .map_err(|error| {
                            if error.kind() == io::ErrorKind::InvalidData {
                                CopyFailure::Source(pack::pack_corruption(
                                    &loaded.path,
                                    error.to_string(),
                                ))
                            } else {
                                write(error)
                            }
                        })?;
                    explicit_written.insert((code, id));
                    return Ok(());
                }
                if explicit_written.contains(&(code, id)) {
                    return Ok(());
                }
                let kind = pack::kind_of_code(code)
                    .ok_or_else(|| pack::pack_corruption(&loaded.path, "unknown record kind"))?;
                let object_id = pack::object_id_of(kind, &id)?;
                let body = pack::record_body(raw, location, code, &loaded.path)?;
                let object = validate_pack_record(&object_id, body)?;
                open.builder
                    .add_record(sink, kind, id, body, None)
                    .map_err(write)?;
                if let CanonicalObject::FileManifest(manifest) = &object {
                    let file_raw = pack::hex_digest(
                        manifest
                            .file_id()
                            .as_str()
                            .strip_prefix("blake3:")
                            .unwrap_or_default(),
                    )
                    .ok_or_else(|| corruption(&object_id, "invalid FileId"))?;
                    open.builder
                        .add_manifest_file(file_raw, id, manifest.byte_length());
                }
                explicit_written.insert((code, id));
            }
            pack::RecordRef::File(file) => {
                let record = index.files[file];
                let identity = FileIdentity {
                    file_id: record.file_id,
                    chunk_id: record.chunk_id,
                    recipe: record.recipe,
                    manifest_id: loaded.alias_manifest_digest(file)?,
                };
                // A v1 record of a File also kept whole is copied as explicit
                // records whichever comes first: only the whole record is a
                // file record.
                let explicit =
                    record.recipe != Recipe::Whole && whole_files.contains(&record.file_id);
                if !explicit {
                    match files_written.get(&record.file_id) {
                        Some(written) if *written == identity => return Ok(()),
                        Some(_) => {
                            return Err(CopyFailure::Source(pack::pack_corruption(
                                &loaded.path,
                                "one FileId has two different file records",
                            )));
                        }
                        None => {}
                    }
                }
                let (_, chunk_id) = loaded.alias_ids(file)?;
                let body = pack::record_body(raw, record.location, FILE_KIND, &loaded.path)?;
                validate_file_record_chunk(chunk_id, body, record.recipe)?;
                if explicit {
                    // Its File is kept whole too: this v1 chunk and manifest
                    // become explicit records.
                    let chunk_code = pack::kind_code(StoreObjectKind::ChunkRaw);
                    if explicit_written.insert((chunk_code, record.chunk_id)) {
                        open.builder
                            .add_record(
                                sink,
                                StoreObjectKind::ChunkRaw,
                                record.chunk_id,
                                body,
                                None,
                            )
                            .map_err(write)?;
                    }
                    let manifest_code = pack::kind_code(StoreObjectKind::FileManifest);
                    if explicit_written.insert((manifest_code, identity.manifest_id)) {
                        let manifest = loaded.alias_manifest(file)?;
                        let encoded = encode_object(&CanonicalObject::FileManifest(manifest))?;
                        open.builder
                            .add_record(
                                sink,
                                StoreObjectKind::FileManifest,
                                identity.manifest_id,
                                &encoded,
                                None,
                            )
                            .map_err(write)?;
                        open.builder.add_manifest_file(
                            record.file_id,
                            identity.manifest_id,
                            u64::from(record.location.length),
                        );
                    }
                    return Ok(());
                }
                open.builder
                    .add_file(sink, identity, body, None)
                    .map_err(write)?;
                files_written.insert(record.file_id, identity);
            }
        }
        Ok(())
    }

    /// The packs of `catalog` an explicit maintenance pass consolidates
    /// into one (`RegisteredCatalog::whole_candidates`, within the
    /// clustering bound).
    pub(crate) fn whole_maintenance_candidates(
        &self,
        catalog: &RegisteredCatalog,
        excluded: &[usize],
    ) -> Vec<usize> {
        catalog.whole_candidates(excluded, self.cluster_max_raw())
    }

    fn cluster_max_raw(&self) -> u64 {
        forced(&self.root)
            .cluster_max_raw
            .unwrap_or(CLUSTER_MAX_RAW)
    }
}
