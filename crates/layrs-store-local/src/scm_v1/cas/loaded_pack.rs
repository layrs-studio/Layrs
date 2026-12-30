//! A registered pack as this process reads it: its validated metadata, from its
//! file or its inline image, cached by Store and name.
use super::pack::{self, PackIndex, PackSource, tree_delta};
use super::*;
use layrs_core::scm::FileId;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};

/// One pack loaded by this process: its validated metadata. A published pack
/// is immutable; the cache is keyed by Store root identity and pack name, and
/// every catalog compares the loaded digest with the one SQLite registered. No
/// handle stays open between reads: a block read opens the pack through the
/// pinned CAS directories, as a loose read does, so a Store directory is never
/// held by a process that merely read from it. The one exception is a bulk read
/// that holds its catalog's pack files (`RegisteredCatalog::hold_pack_files`)
/// until it ends.
pub(crate) struct LoadedPack {
    pub(super) name: OsString,
    pub(super) path: PathBuf,
    pub(super) index: PackIndex,
    /// The whole pack when it is registered inline in SQLite; `None` for a pack
    /// file.
    pub(super) image: Option<Arc<[u8]>>,
    /// Raw id of each file record's recipe manifest, computed on first use
    /// from the record's metadata (never from its bytes).
    manifest_digests: OnceLock<Box<[OnceLock<[u8; 32]>]>>,
    /// A pack file's length and date when its index was read: the process
    /// cache serves it only while its file still has them.
    stamp: Option<FileStamp>,
}

/// A file's length and last write time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

/// The packs directory as one catalog load reads it: pinned once, and each
/// pack file's stamp listed once (`None` when it cannot be listed).
#[derive(Default)]
pub(super) struct PacksDirectory {
    pinned: std::cell::OnceCell<PinnedDirectory>,
    listing: std::cell::OnceCell<Option<HashMap<OsString, FileStamp>>>,
}

impl fmt::Debug for LoadedPack {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LoadedPack")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

type PackCache = Mutex<HashMap<(String, OsString), Arc<LoadedPack>>>;

pub(super) fn pack_cache() -> &'static PackCache {
    static CACHE: OnceLock<PackCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// One gate per pack this process is loading: a second reader of a pack being
/// loaded (a warm-up thread's, `scm_v1::warm_catalog`) waits for it instead
/// of decoding it again.
type PackLoadGates = Mutex<HashMap<(String, OsString), Arc<Mutex<()>>>>;

fn pack_load_gate(key: &(String, OsString)) -> Option<Arc<Mutex<()>>> {
    static GATES: OnceLock<PackLoadGates> = OnceLock::new();
    GATES
        .get_or_init(Default::default)
        .lock()
        .ok()
        .map(|mut gates| {
            // Those of finished loads, which nobody holds.
            gates.retain(|_, gate| Arc::strong_count(gate) > 1);
            Arc::clone(gates.entry(key.clone()).or_default())
        })
}

impl LoadedPack {
    /// The pack file, opened through `cas`'s pinned directories; it must
    /// still have the length its metadata was validated against (blocks are
    /// then checked against their hashes and records against their ids).
    pub(super) fn open(&self, cas: &NativeCas) -> CasResult<PinnedFile> {
        let directory = cas.objects_dir.join(PACKS_DIR);
        let packs = cas
            .pinned_objects_for_read()?
            .open_child(OsStr::new(PACKS_DIR))
            .map_err(|error| missing_or_io("pin CAS packs", &directory, error))?;
        // For reading only: no delete access, which an opener that does
        // not share deletion would otherwise conflict with.
        #[cfg(windows)]
        let file = packs.open_readonly_file(&self.name);
        #[cfg(not(windows))]
        let file = packs.open_file(&self.name);
        let file = file.map_err(|error| missing_or_io("open CAS pack", &self.path, error))?;
        let length = file
            .file()
            .metadata()
            .map_err(|error| io_error("stat CAS pack", &self.path, error))?
            .len();
        if length != self.index.file_len {
            return Err(pack::pack_corruption(
                &self.path,
                "pack length changed since its metadata was read",
            ));
        }
        Ok(file)
    }

    pub(super) fn read_block(&self, cas: &NativeCas, block: u32) -> CasResult<Vec<u8>> {
        let read = |source| pack::read_block(source, &self.path, &self.index, block);
        match &self.image {
            Some(image) => read(PackSource::Image(image)),
            None => read(PackSource::File(self.open(cas)?.file())),
        }
    }

    /// The body of explicit record `ordinal`, unverified, from its decompressed
    /// `block`. A Tree stored as a delta is rebuilt from its base, whose block
    /// `read` gives when it is another one.
    pub(super) fn explicit_body<'a>(
        &self,
        block: &'a [u8],
        ordinal: usize,
        read: impl FnOnce(u32) -> CasResult<Arc<Vec<u8>>>,
    ) -> CasResult<Cow<'a, [u8]>> {
        let (_, _, location) = self.explicit(ordinal)?;
        let Some(base) = self.index.delta_base(ordinal) else {
            return pack::record_body(block, location, &self.path).map(Cow::Borrowed);
        };
        let delta = pack::record_body(block, location, &self.path)?;
        let (_, _, base) = self.explicit(base)?;
        let other;
        let base_block = if base.block == location.block {
            block
        } else {
            other = read(base.block)?;
            other.as_slice()
        };
        let base = pack::record_body(base_block, base, &self.path)?;
        tree_delta::apply(base, delta)
            .map(Cow::Owned)
            .ok_or_else(|| pack::pack_corruption(&self.path, "a Tree delta does not fit its base"))
    }

    /// Kind, id and location of explicit record `ordinal`, which the caller
    /// found in the index.
    pub(super) fn explicit(&self, ordinal: usize) -> CasResult<(u8, &[u8; 32], pack::Location)> {
        self.index
            .explicit
            .get(ordinal)
            .ok_or_else(|| pack::pack_corruption(&self.path, "pack record vanished"))
    }

    /// What the logical ordinal `ordinal` stands for: an explicit record, or
    /// the chunk or manifest of a file record.
    pub(super) fn identity(&self, ordinal: u64) -> CasResult<Identity> {
        let explicit = self.index.explicit.len() as u64;
        let Some(alias) = ordinal.checked_sub(explicit) else {
            return self
                .explicit(ordinal as usize)
                .map(|(code, id, _)| (code, *id));
        };
        let file = (alias / 2) as usize;
        let record = self.index.files.records.get(file).ok_or_else(|| {
            pack::pack_corruption(&self.path, "an ordinal is past the pack's entries")
        })?;
        Ok(if alias % 2 == 0 {
            (pack::kind_code(StoreObjectKind::ChunkRaw), record.chunk_id)
        } else {
            (
                pack::kind_code(StoreObjectKind::FileManifest),
                self.alias_manifest_digest(file)?,
            )
        })
    }

    /// Whether this pack is registered inline (it has no file).
    pub(crate) fn is_inline(&self) -> bool {
        self.image.is_some()
    }

    pub(super) fn alias_ids(&self, file: usize) -> CasResult<(FileId, ChunkId)> {
        let record = &self.index.files.records[file];
        let file_id = FileId::parse(pack::digest_text(&record.file_id))
            .map_err(|error| alias_corruption(&self.path, error))?;
        let chunk_id = ChunkId::parse(pack::digest_text(&record.chunk_id))
            .map_err(|error| alias_corruption(&self.path, error))?;
        Ok((file_id, chunk_id))
    }

    /// The canonical one-chunk manifest file record `file` stands for.
    pub(super) fn alias_manifest(&self, file: usize) -> CasResult<FileManifest> {
        let record = &self.index.files.records[file];
        let (file_id, chunk_id) = self.alias_ids(file)?;
        pack::synthesize_manifest(
            &file_id,
            &chunk_id,
            u64::from(record.location.length),
            record.recipe,
        )
        .map_err(|error| alias_corruption(&self.path, error))
    }

    pub(super) fn alias_manifest_digest(&self, file: usize) -> CasResult<[u8; 32]> {
        let known = &self.manifest_digests.get_or_init(|| {
            self.index
                .files
                .records
                .iter()
                .map(|_| OnceLock::new())
                .collect()
        })[file];
        if let Some(digest) = known.get() {
            return Ok(*digest);
        }
        let manifest = self.alias_manifest(file)?;
        let digest = pack::raw_digest(&StoreObjectId::FileManifest(manifest.id().clone()))?;
        if digest[..4] != self.index.files.records[file].manifest_prefix {
            return Err(pack::pack_corruption(
                &self.path,
                "file record manifest prefix differs from its rebuilt manifest",
            ));
        }
        let _ = known.set(digest);
        Ok(digest)
    }
}

impl NativeCas {
    pub(super) fn cache_key(&self) -> String {
        format!("{}|{}", self.root_identity, self.root.display())
    }

    /// Where an inline pack's bytes are, for messages: the database row.
    pub(super) fn inline_label(&self, name: &OsStr) -> PathBuf {
        self.root
            .join(crate::scm_v1::layout::METADATA_DIR_NAME)
            .join(format!(
                "{}#{}",
                crate::scm_v1::layout::SQLITE_FILE_NAME,
                name.to_string_lossy()
            ))
    }

    /// A pack registered inline, from the process cache or validated now
    /// from its image (as a pack file's metadata is). `fresh` as for
    /// `loaded_pack`.
    pub(super) fn inline_pack(
        &self,
        name: &OsStr,
        image: Arc<[u8]>,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let key = (self.cache_key(), name.to_os_string());
        if !fresh {
            if let Some(pack) = pack_cache()
                .lock()
                .ok()
                .and_then(|cache| cache.get(&key).cloned())
                .filter(|pack| pack.image.as_deref() == Some(&*image))
            {
                return Ok(pack);
            }
        }
        let path = self.inline_label(name);
        let index = pack::load(PackSource::Image(&image), &path)?;
        let pack = Arc::new(LoadedPack {
            name: name.to_os_string(),
            path,
            index,
            image: Some(image),
            manifest_digests: OnceLock::new(),
            stamp: None,
        });
        if fresh {
            return Ok(pack);
        }
        if let Ok(mut cache) = pack_cache().lock() {
            cache.insert(key, Arc::clone(&pack));
        }
        Ok(pack)
    }

    /// A registered pack file, from the process cache or loaded and
    /// validated now, opening the packs directory at most once for all the
    /// packs of one catalog (`packs`). Load failures are not cached. With
    /// `fresh` (audits), the metadata on disk now is loaded and checked, and
    /// the cache is neither read nor filled: damage done since the cache was
    /// filled is seen.
    pub(super) fn loaded_pack_in(
        &self,
        packs: &PacksDirectory,
        name: &OsStr,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let key = (self.cache_key(), name.to_os_string());
        if fresh {
            return self.load_pack_from_disk(packs, name).map(Arc::new);
        }
        // A cached pack whose file has changed or gone since its index was read
        // is read again from disk: a missing or damaged one then fails to load,
        // so the catalog counts it damaged and no positive answer comes from
        // it, as in a fresh process. The directory is listed once per catalog
        // load.
        let listing = || {
            packs.listing.get_or_init(|| {
                let directory = self.objects_dir.join(PACKS_DIR);
                fs::read_dir(&directory).ok().map(|entries| {
                    entries
                        .filter_map(|entry| {
                            let entry = entry.ok()?;
                            let metadata = entry.metadata().ok()?;
                            Some((entry.file_name(), FileStamp::of(&metadata)))
                        })
                        .collect()
                })
            })
        };
        let unchanged = |pack: &LoadedPack| {
            pack.stamp.is_some_and(|stamp| {
                listing()
                    .as_ref()
                    .is_some_and(|listing| listing.get(name) == Some(&stamp))
            })
        };
        // Only a cached pack file: a pack is served only in the form its
        // registration declares (an inline pack is never its file).
        let cached = || {
            let mut cache = pack_cache().lock().ok()?;
            let pack = cache
                .get(&key)
                .cloned()
                .filter(|pack| pack.image.is_none())?;
            if unchanged(&pack) {
                return Some(pack);
            }
            crate::perf::count("cas.pack_cache_stale", 1);
            cache.remove(&key);
            None
        };
        if let Some(pack) = cached() {
            return Ok(pack);
        }
        // Loaded once: a reader arriving while another loads it waits, then
        // finds it cached (a failed load is not cached: it loads it itself).
        let gate = pack_load_gate(&key);
        let _loading = gate.as_ref().and_then(|gate| gate.lock().ok());
        if let Some(pack) = cached() {
            return Ok(pack);
        }
        let pack = Arc::new(self.load_pack_from_disk(packs, name)?);
        if let Ok(mut cache) = pack_cache().lock() {
            cache.insert(key, Arc::clone(&pack));
        }
        Ok(pack)
    }

    pub(super) fn load_pack_from_disk(
        &self,
        packs: &PacksDirectory,
        name: &OsStr,
    ) -> CasResult<LoadedPack> {
        let _span = crate::perf::span("cas.pack_load");
        let directory = self.objects_dir.join(PACKS_DIR);
        let path = directory.join(name);
        let packs = match packs.pinned.get() {
            Some(packs) => packs,
            None => {
                let opened = self
                    .pinned_objects_for_read()?
                    .open_child(OsStr::new(PACKS_DIR))
                    .map_err(|error| missing_or_io("pin CAS packs", &directory, error))?;
                packs.pinned.get_or_init(|| opened)
            }
        };
        let file = packs
            .open_file(name)
            .map_err(|error| missing_or_io("open CAS pack", &path, error))?;
        // Taken before the index is read: a write meanwhile changes it.
        let stamp = file.file().metadata().ok().map(|m| FileStamp::of(&m));
        let parse = crate::perf::span("cas.pack_index");
        let index = pack::load(PackSource::File(file.file()), &path)?;
        drop(parse);
        drop(file);
        Ok(LoadedPack {
            name: name.to_os_string(),
            path,
            index,
            image: None,
            manifest_digests: OnceLock::new(),
            stamp,
        })
    }

    /// Under the exclusive Store lock: removes every pack file
    /// SQLite does not register. A pack is only registered by the exclusive
    /// session that published it, so one unregistered when a session starts
    /// (a batch that failed after publication) can never become registered.
    /// Best effort: garbage that cannot be removed now is removed later.
    pub(super) fn collect_orphan_packs(&self, catalog: &RegisteredCatalog) -> usize {
        let directory = self.objects_dir.join(PACKS_DIR);
        let Ok(entries) = fs::read_dir(&directory) else {
            return 0;
        };
        // Every registered name is kept, whatever form its row declares: a
        // damaged form (a file pack read as inline) must never cost the file.
        // Reads alone refuse a file for an inline pack.
        let registered: HashSet<&OsStr> = catalog
            .rows
            .iter()
            .map(|row| row.name.as_os_str())
            .collect();
        let names: Vec<OsString> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .collect();
        // A crashed maintenance pass's temporary pack, when no pass runs:
        // automatic maintenance may never run again.
        if names.iter().any(|name| maintenance_temporary(name)) {
            if let Some(_idle) = super::super::consolidation::idle_maintenance_lock(&self.root) {
                // Held (or absent) until the stale packs are removed.
                let _ = self.remove_stale_maintenance_packs();
            }
        }
        let orphans: Vec<OsString> = names
            .into_iter()
            .filter(|name| pack::valid_pack_name(name) && !registered.contains(name.as_os_str()))
            .collect();
        if orphans.is_empty() {
            return 0;
        }
        let Ok(packs) = self.pinned_objects().and_then(|objects| {
            objects
                .open_child(OsStr::new(PACKS_DIR))
                .map_err(|error| io_error("pin CAS packs", &directory, error))
        }) else {
            return 0;
        };
        let mut removed = 0;
        for name in orphans {
            if packs
                .open_file(&name)
                .and_then(|file| file.unlink())
                .is_ok()
            {
                removed += 1;
            }
        }
        crate::perf::count("cas.orphan_packs_removed", removed as u64);
        removed
    }

    /// Keeps, of this Store, only its registered packs in the process cache: one
    /// a consolidation retired (here or in another process) is forgotten.
    pub(super) fn keep_cached_packs(&self, registered: &[RegisteredRow]) {
        let store = self.cache_key();
        let names: HashSet<&OsStr> = registered.iter().map(|row| row.name.as_os_str()).collect();
        if let Ok(mut cache) = pack_cache().lock() {
            cache.retain(|(key, name), _| key != &store || names.contains(name.as_os_str()));
        }
    }

    /// Forgets the process cache of packs that are no longer registered.
    pub(crate) fn forget_packs(&self, names: &[OsString]) {
        if let Ok(mut cache) = pack_cache().lock() {
            for name in names {
                cache.remove(&(self.cache_key(), name.clone()));
            }
        }
    }
}

/// Test support: forgets every pack this process loaded, as a new process
/// would start (a pack file removed meanwhile is then found unreadable).
#[cfg(any(test, feature = "test-support"))]
pub fn forget_loaded_packs() {
    if let Ok(mut cache) = pack_cache().lock() {
        cache.clear();
    }
}

fn alias_corruption(path: &Path, error: impl fmt::Display) -> CasError {
    pack::pack_corruption(
        path,
        format!("file record does not rebuild its manifest: {error}"),
    )
}

/// A registered pack missing on disk is corruption; other I/O stays I/O.
fn missing_or_io(operation: &'static str, path: &Path, error: io::Error) -> CasError {
    if error.kind() == io::ErrorKind::NotFound {
        pack::pack_corruption(path, "registered pack is missing")
    } else {
        io_error(operation, path, error)
    }
}
