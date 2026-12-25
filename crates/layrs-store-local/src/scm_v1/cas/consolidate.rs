//! Writes a group of registered packs again as one: a batch's own under the
//! Store lock, maintenance's built outside it.
use super::pack::{self, FILE_KIND, FileIdentity, PackBuilder, Recipe};
use super::*;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;

mod copy;

pub(super) use copy::{CLUSTER_BLOCK, TREE_CLUSTER_BLOCK};

/// Packs of at most this many raw bytes together are merged into large blocks
/// (`copy::CLUSTER_BLOCK`), and all into one by an explicit maintenance pass.
pub(super) const CLUSTER_MAX_RAW: u64 = 64 * 1024 * 1024;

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
    /// The new pack.
    pub(crate) pack: PackRegistration,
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
        let mut keys = Vec::with_capacity(usize::try_from(index.logical_count()).unwrap_or(0));
        for ordinal in 0..index.explicit.len() {
            let identity = self.identity(ordinal as u64)?;
            keys.push((LogicalKey::Explicit(identity.0, identity.1), identity));
        }
        for (file, record) in index.files.records.iter().enumerate() {
            keys.push((
                LogicalKey::ChunkAlias(record.file_id),
                self.identity(index.chunk_alias_ordinal(file))?,
            ));
            keys.push((
                LogicalKey::ManifestAlias(record.file_id),
                self.identity(index.manifest_alias_ordinal(file))?,
            ));
        }
        Ok(keys)
    }
}

impl NativeCas {
    /// Writes the registered packs at `candidates` (positions in `catalog`)
    /// into one new pack and publishes it durably (`copy_candidates`). The caller registers the new pack, remaps every admission bitmap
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
                    let explicit = || {
                        index
                            .explicit
                            .find(identity.0, &identity.1)
                            .map(|o| o as u64)
                    };
                    let ordinal = match key {
                        LogicalKey::Explicit(code, id) => {
                            index.explicit.find(code, &id).map(|ordinal| ordinal as u64)
                        }
                        LogicalKey::ChunkAlias(file_id) => index
                            .files
                            .find(&file_id)
                            .filter(|file| index.files.records[*file].chunk_id == identity.1)
                            .map(|file| index.chunk_alias_ordinal(file))
                            .or_else(explicit),
                        LogicalKey::ManifestAlias(file_id) => index
                            .files
                            .find(&file_id)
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
            let file = open.file().map_err(general)?.file();
            pack::verify_written(pack::PackSource::File(file), &open.path, &sealed)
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
            (pack::new_pack_name(), sealed.digest),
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
        let published = consolidation.identities.len() as u64;
        crate::perf::count("cas.maintenance_published", published);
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
                    let mut sink = PackSink::File(file);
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
}
