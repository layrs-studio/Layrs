//! Store format 6 CAS (ADR 0028, `docs/plans/store-format-6.md`): content
//! in packs v2 registered in SQLite (`cas_packs`), records over 1 MiB as
//! loose files registered in `loose_objects`, single-chunk Files as file
//! records with ChunkId and manifest aliases.
//!
//! Committed installation is SQLite's word. A reader only ever looks into
//! the packs and loose objects of its `RegisteredCatalog`, loaded from one
//! SQLite snapshot: the Store's immutable read connection, or the batch
//! transaction. A pack file without a `cas_packs` row is never present; a
//! registered pack whose metadata digest differs from the registered one is
//! corruption, never absence: a lookup that does not find an object while a
//! registered pack is unreadable fails instead of answering "absent".
use super::pack2::{self, FILE_KIND, FileIdentity, Location, Pack2Builder, Pack2Index, Recipe};
use super::*;
use layrs_core::scm::FileId;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::sync::{Mutex, OnceLock};

/// Decompressed blocks a catalog keeps for its next reads (a checkout reads
/// many small records of the same block in a row). Every record is still
/// verified against its id at each read, and the cache lives only as long
/// as the catalog (one SQLite snapshot): a later operation rereads the disk,
/// as format 5 rereads every object, and sees any damage done since. The
/// count bound matters for small blocks: a batch pack's 16 KiB blocks read
/// in random order (a whole checkout of an unconsolidated pack) need many
/// more than 64 entries within the byte bound (council s34).
const RECENT_BLOCKS: usize = 1024;
/// Raw bytes the recent blocks of a catalog may hold together (council s30:
/// consolidated blocks are up to 256 KiB, larger than the former per-block
/// bound, so every read decompressed them again).
const RECENT_BYTES: usize = 16 * 1024 * 1024;
/// Packs whose file records derived data may name by position
/// (`file_record_ref`): large ones, which consolidation rarely replaces.
const REFERENCED_PACK_RECORDS: usize = 4096;
/// A larger block is kept only when it is a block of Trees of packs v4
/// (`kept_in_recent`): a shared block is at most `CLUSTER_BLOCK` raw bytes
/// (the margin is slack); a larger one holds a single large record, rarely
/// read again.
const RECENT_BLOCK_MAX: usize = CLUSTER_BLOCK + 64;
/// A block of Trees of packs v4 is at most `TREE_CLUSTER_BLOCK` raw bytes
/// (phase 3d).
const RECENT_TREE_BLOCK_MAX: usize = TREE_CLUSTER_BLOCK + 64;

/// Whether a decompressed block of a pack of `version` joins the recent
/// blocks: any block up to `RECENT_BLOCK_MAX`, and in packs v4 a block of
/// Trees up to `RECENT_TREE_BLOCK_MAX` (its first record header starts
/// with the Tree kind; a group starts a block, so a Tree block holds Trees
/// only). Packs v1 to v3 keep the bound they had (council s34).
fn kept_in_recent(version: u32, raw: &[u8]) -> bool {
    raw.len() <= RECENT_BLOCK_MAX
        || (version >= pack2::PACK2_VERSION_HISTORY
            && raw.len() <= RECENT_TREE_BLOCK_MAX
            && raw.first() == Some(&pack2::kind_code(StoreObjectKind::Tree)))
}
/// Most pack files a held catalog keeps open (`hold_pack_files`): two
/// descriptors each (the file and its pinned directory).
const HELD_PACKS_MAX: usize = 16;
/// Most pack files every held catalog of this process keeps open together
/// (council s9 r3): concurrent staging sessions share it. Past it, a read
/// opens its pack for that read only.
const HELD_PACKS_PROCESS_MAX: usize = 32;

/// Pack files kept open by the held catalogs of this process.
fn held_packs() -> &'static std::sync::atomic::AtomicUsize {
    static HELD: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    &HELD
}

/// One pack v2 loaded by this process: its validated metadata. A published
/// pack is immutable; the cache is keyed by
/// Store root identity and pack name, and every catalog compares the loaded
/// digest with the one SQLite registered. No handle stays open between
/// reads (ADR 0026): a block read opens the pack through the pinned CAS
/// directories, as a loose read does, so a Store directory is never held
/// by a process that merely read from it. The one exception is a bulk read
/// that holds its catalog's pack files (`RegisteredCatalog::hold_pack_files`)
/// until it ends.
pub(crate) struct LoadedPack {
    name: OsString,
    path: PathBuf,
    index: Pack2Index,
    /// The whole pack when it is registered inline in SQLite (council s7
    /// Q1); `None` for a pack file.
    image: Option<Arc<[u8]>>,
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

fn pack_cache() -> &'static PackCache {
    static CACHE: OnceLock<PackCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// One gate per pack this process loads: a second reader of a pack being
/// loaded (a warm-up thread's, `scm_v1::warm_catalog`) waits for it instead
/// of decoding it again.
type PackLoadGates = Mutex<HashMap<(String, OsString), Arc<Mutex<()>>>>;

fn pack_load_gate(key: &(String, OsString)) -> Option<Arc<Mutex<()>>> {
    static GATES: OnceLock<PackLoadGates> = OnceLock::new();
    GATES
        .get_or_init(Default::default)
        .lock()
        .ok()
        .map(|mut gates| Arc::clone(gates.entry(key.clone()).or_default()))
}

/// Candidates of at most this many raw bytes are copied clustered
/// (`copy_clustered`, held in memory meanwhile).
const CLUSTER_MAX_RAW: u64 = 64 * 1024 * 1024;
/// The most records a batch's own consolidation, or an explicit
/// maintenance pass's group of every pack, rewrites (council s36). A
/// rewrite costs about 17 µs per record here (each is read, checked and
/// remapped: 1.6 s for a pack of 99,000 files, inside a `step`), where git
/// commits without repacking and `git gc` reuses its packed objects (0.6 s
/// there): a larger group waits for maintenance's geometric groups, run
/// detached after a batch, as git leaves a pack past `gc.bigPackThreshold`.
const QUICK_REWRITE_RECORDS: u64 = 16 * 1024;
/// Raw bytes a clustered pack's records share a block up to (council s24
/// phase 0: 256 KiB brings 1,000 versions of a 100-entry folder from 4.7 to
/// 0.6 KiB per version).
const CLUSTER_BLOCK: usize = 256 * 1024;
/// Raw bytes Trees share a block up to in a clustered copy into packs v4
/// (phase 3d, council s30 item 2): the versions of a folder compress
/// against more of the ones before them.
const TREE_CLUSTER_BLOCK: usize = 1024 * 1024;

/// Where a record goes in a clustered copy: its kind, then for a Tree its
/// first and last entry names (as stored), which the versions of one folder
/// mostly share.
type ClusterKey = (u8, Vec<u8>, Vec<u8>);

/// Whether a kind is written with its batch's other history records: a
/// clustered copy into packs v4 keeps each batch's Step, RepositoryView,
/// Operation and StepObservations together, in the order they were written,
/// so the ids they share compress against each other (phase 3d).
fn in_batch_group(code: u8) -> bool {
    code == pack2::kind_code(StoreObjectKind::Step)
        || code == pack2::kind_code(StoreObjectKind::RepositoryView)
        || pack2::is_history_code(code)
}

/// Where a record sits in its block: copies into packs v4 keep the order
/// records were written in (phase 3d).
fn record_offset(index: &pack2::Pack2Index, record: pack2::RecordRef) -> u32 {
    match record {
        pack2::RecordRef::Explicit(ordinal) => index
            .explicit(ordinal)
            .map_or(0, |(_, _, location)| location.offset),
        pack2::RecordRef::File(file) => index
            .files
            .get(file)
            .map_or(0, |record| record.location.offset),
    }
}

/// A record of a clustered copy: (lineage key, place, candidate, raw
/// block, record). The place is the order read, or into packs v4 (block
/// read, offset in it).
type ClusterRecord = (ClusterKey, (usize, u32), usize, usize, pack2::RecordRef);

fn cluster_key(
    loaded: &LoadedPack,
    raw: &[u8],
    record: pack2::RecordRef,
    batch_groups: bool,
) -> ClusterKey {
    let pack2::RecordRef::Explicit(ordinal) = record else {
        return (FILE_KIND, Vec::new(), Vec::new());
    };
    let Some((code, _, location)) = loaded.index.explicit(ordinal) else {
        return (0, Vec::new(), Vec::new());
    };
    if batch_groups && in_batch_group(code) {
        return (
            pack2::kind_code(StoreObjectKind::Step),
            Vec::new(),
            Vec::new(),
        );
    }
    if code != pack2::kind_code(StoreObjectKind::Tree) {
        return (code, Vec::new(), Vec::new());
    }
    let Ok(body) = pack2::record_body(raw, location, code, loaded.index.version, &loaded.path)
    else {
        return (code, Vec::new(), Vec::new());
    };
    if pack2::binary_trees(loaded.index.version) {
        let (first, last) = tree_binary_bounds(body).unwrap_or_default();
        return (code, first, last);
    }
    // A key only orders records: a malformed body gets an empty one (the
    // copy validates it).
    const NAME: &[u8] = b"\"name\":\"";
    let name_at = |start: usize| -> Vec<u8> {
        let rest = &body[start + NAME.len()..];
        let mut end = 0;
        while end < rest.len() && !(rest[end] == b'"' && (end == 0 || rest[end - 1] != b'\\')) {
            end += 1;
        }
        rest[..end].to_vec()
    };
    let first = body
        .windows(NAME.len())
        .position(|window| window == NAME)
        .map(name_at)
        .unwrap_or_default();
    let last = body
        .windows(NAME.len())
        .rposition(|window| window == NAME)
        .map(name_at)
        .unwrap_or_default();
    (code, first, last)
}

fn alias_corruption(path: &Path, error: impl fmt::Display) -> CasError {
    pack2::pack2_corruption(
        path,
        format!("file record does not rebuild its manifest: {error}"),
    )
}

impl LoadedPack {
    /// The pack file, opened through `cas`'s pinned directories; it must
    /// still have the length its metadata was validated against (blocks are
    /// then checked against their checksums and records against their ids).
    fn open(&self, cas: &NativeCas) -> CasResult<PinnedFile> {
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
            return Err(pack2::pack2_corruption(
                &self.path,
                "pack length changed since its metadata was read",
            ));
        }
        Ok(file)
    }

    fn read_block(&self, cas: &NativeCas, block: u32) -> CasResult<Vec<u8>> {
        if let Some(image) = &self.image {
            return pack2::read_block_from(
                pack2::PackSource::Image(image),
                &self.path,
                &self.index,
                block,
            );
        }
        let file = self.open(cas)?;
        pack2::read_block(file.file(), &self.path, &self.index, block)
    }

    /// Whether this pack is registered inline (it has no file).
    pub(crate) fn is_inline(&self) -> bool {
        self.image.is_some()
    }

    fn alias_ids(&self, file: usize) -> CasResult<(FileId, ChunkId)> {
        let record = &self.index.files[file];
        let file_id = FileId::parse(pack2::digest_text(&record.file_id))
            .map_err(|error| alias_corruption(&self.path, error))?;
        let chunk_id = ChunkId::parse(pack2::digest_text(&record.chunk_id))
            .map_err(|error| alias_corruption(&self.path, error))?;
        Ok((file_id, chunk_id))
    }

    /// The canonical one-chunk manifest file record `file` stands for.
    fn alias_manifest(&self, file: usize) -> CasResult<FileManifest> {
        let record = &self.index.files[file];
        let (file_id, chunk_id) = self.alias_ids(file)?;
        pack2::synthesize_manifest(
            &file_id,
            &chunk_id,
            u64::from(record.location.length),
            record.recipe,
        )
        .map_err(|error| alias_corruption(&self.path, error))
    }

    fn alias_manifest_digest(&self, file: usize) -> CasResult<[u8; 32]> {
        let known = &self
            .manifest_digests
            .get_or_init(|| self.index.files.iter().map(|_| OnceLock::new()).collect())[file];
        if let Some(digest) = known.get() {
            return Ok(*digest);
        }
        let manifest = self.alias_manifest(file)?;
        let digest = pack2::raw_digest(&StoreObjectId::FileManifest(manifest.id().clone()))?;
        if digest[..4] != self.index.files[file].manifest_prefix {
            return Err(pack2::pack2_corruption(
                &self.path,
                "file record manifest prefix differs from its rebuilt manifest",
            ));
        }
        let _ = known.set(digest);
        Ok(digest)
    }
}

impl NativeCas {
    /// A pack of version 2 (`whole` records) belongs only in a Store of
    /// format 7: never read as anything else (council s13 Q5).
    fn check_pack_version(&self, index: &Pack2Index, path: &Path) -> CasResult<()> {
        if index.version != 1 && !self.whole_files {
            return Err(pack2::pack2_corruption(
                path,
                "a pack of Store format 7 in an older Store",
            ));
        }
        // Packs v4 if and only if format 8 (council s27).
        if (index.version == pack2::PACK2_VERSION_HISTORY) != self.bitmap_admissions {
            return Err(pack2::pack2_corruption(
                path,
                "a pack of another Store format than this Store's",
            ));
        }
        Ok(())
    }

    fn compact_key(&self) -> String {
        format!("{}|{}", self.root_identity, self.root.display())
    }

    /// Where an inline pack's bytes are, for messages: the database row.
    fn inline_label(&self, name: &OsStr) -> PathBuf {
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
    fn inline_pack(
        &self,
        name: &OsStr,
        image: Arc<[u8]>,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let key = (self.compact_key(), name.to_os_string());
        if !fresh {
            if let Some(pack) = pack_cache()
                .lock()
                .ok()
                .and_then(|cache| cache.get(&key).cloned())
                .filter(|pack| pack.image.as_deref() == Some(&*image))
            {
                self.check_pack_version(&pack.index, &pack.path)?;
                return Ok(pack);
            }
        }
        let path = self.inline_label(name);
        let index = pack2::load_from(pack2::PackSource::Image(&image), &path)?;
        self.check_pack_version(&index, &path)?;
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
    fn loaded_pack_in(
        &self,
        packs: &PacksDirectory,
        name: &OsStr,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let key = (self.compact_key(), name.to_os_string());
        if fresh {
            return self.load_pack_from_disk(packs, name).map(Arc::new);
        }
        // A cached pack whose file has changed or gone since its index was
        // read (council s23 review r3) is read again from disk: a missing or
        // damaged one then fails to load, so the catalog counts it damaged
        // and no positive answer comes from it, as in a fresh process. The
        // directory is listed once per catalog load.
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
            self.check_pack_version(&pack.index, &pack.path)?;
            return Ok(pack);
        }
        // Loaded once: a reader arriving while another loads it waits, then
        // finds it cached (a failed load is not cached: it loads it itself).
        let gate = pack_load_gate(&key);
        let _loading = gate.as_ref().and_then(|gate| gate.lock().ok());
        if let Some(pack) = cached() {
            self.check_pack_version(&pack.index, &pack.path)?;
            return Ok(pack);
        }
        let pack = Arc::new(self.load_pack_from_disk(packs, name)?);
        if let Ok(mut cache) = pack_cache().lock() {
            cache.insert(key, Arc::clone(&pack));
        }
        Ok(pack)
    }

    fn load_pack_from_disk(&self, packs: &PacksDirectory, name: &OsStr) -> CasResult<LoadedPack> {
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
        let index = pack2::load(file.file(), &path)?;
        drop(parse);
        self.check_pack_version(&index, &path)?;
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

    /// Format 6, under the exclusive Store lock: removes every pack file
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
        // damaged form (a file pack read as inline) must never cost the
        // file (council s8 r3). Reads alone refuse a file for an inline pack.
        let registered: HashSet<&OsStr> = catalog
            .rows
            .iter()
            .map(|row| row.name.as_os_str())
            .collect();
        let names: Vec<OsString> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .collect();
        // A crashed maintenance pass's temporary pack, when no pass runs
        // (council s19 r1): automatic maintenance may never run again.
        if names.iter().any(|name| maintenance_temporary(name)) {
            if let Some(_idle) = super::super::consolidation::idle_maintenance_lock(&self.root) {
                // Held (or absent) until the stale packs are removed.
                let _ = self.remove_stale_maintenance_packs();
            }
        }
        let orphans: Vec<OsString> = names
            .into_iter()
            .filter(|name| pack2::valid_pack2_name(name) && !registered.contains(name.as_os_str()))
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
/// registered yet (ADR 0028, section 6).
#[derive(Debug)]
pub(crate) struct Consolidation {
    /// The new pack: name, metadata digest, logical entries.
    pub(crate) pack: (OsString, [u8; 32], u64),
    /// Its keys row (council s17, B1b).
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
fn maintenance_temporary(name: &OsStr) -> bool {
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

/// Registered packs that trigger a consolidation (ADR 0028, section 6):
/// above this count, every lookup and every catalog load pays for each.
const CONSOLIDATE_AT_PACKS: usize = 6;
/// Inline packs that are merged together (council s8 r1).
const CONSOLIDATE_INLINE_AT: usize = 8;
/// Bytes of inline packs that are merged together, whatever their count
/// (council s13 Q1): a batch keeps up to 256 KiB inline, so fewer, larger
/// inline packs are merged before the database holds much of them.
const CONSOLIDATE_INLINE_BYTES: u64 = 1024 * 1024;
/// A consolidation's output stays inline up to this size only (council s13
/// Q1): a larger merged pack becomes a file, so merged history does not
/// accumulate in the database.
const MERGED_INLINE_MAX: usize = 64 * 1024;
/// The most bytes of packs one consolidation rewrites inline, under the
/// exclusive lock of the write that triggered it (council s6 r2): readers
/// and writers wait seconds at most. Larger tiers are left as they are (an
/// explicit maintenance pass is future work); git's automatic gc runs
/// detached for the same reason.
const INLINE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
/// The most decompressed bytes one inline consolidation reads, verifies and
/// recompresses (council s6 r3): compressible content is bounded by the work
/// it costs, not by its size on disk.
const INLINE_RAW_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

/// What one consolidation may write: its new pack's size on disk, its
/// decompressed bytes and its records (half the reader's limits always
/// apply too).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Budget {
    bytes: u64,
    raw: u64,
    records: u64,
}

impl Budget {
    /// Inside a batch's exclusive session (council s6), and at most
    /// `QUICK_REWRITE_RECORDS` records (council s36): a larger group waits
    /// for maintenance, started detached, as `git gc --auto` is.
    pub(crate) const IN_BATCH: Self = Self {
        bytes: INLINE_BUDGET_BYTES,
        raw: INLINE_RAW_BUDGET_BYTES,
        records: QUICK_REWRITE_RECORDS,
    };
    /// A maintenance pass, built outside the lock (council s17, B2b): only
    /// the reader's limits.
    pub(crate) const MAINTENANCE: Self = Self {
        bytes: u64::MAX,
        raw: u64::MAX,
        records: u64::MAX,
    };
}

impl RegisteredCatalog {
    /// Whether a consolidation would find a group once `added` (a pack the
    /// batch registered: inline or not, and its sizes) joins this catalog,
    /// decided without reopening anything. Inline packs do not count toward
    /// the file trigger: they are merged among themselves at
    /// `CONSOLIDATE_INLINE_AT` packs (council s8 r1), so small batches do not
    /// consolidate every few, or at `CONSOLIDATE_INLINE_BYTES` (council s13
    /// Q1). At `CONSOLIDATE_AT_PACKS` pack files, only when a group fits the
    /// budgets: larger tiers wait for maintenance, and a batch no longer
    /// reopens the CAS to find nothing (council s17, B2a).
    pub(crate) fn consolidation_due(
        &self,
        added: Option<(bool, PackStats)>,
        budget: Budget,
    ) -> bool {
        // Counts and inline sizes first (no block is walked): the common
        // batch decides here (council s18 r1).
        let (mut inline_count, mut inline_bytes, mut file_count) = (0_usize, 0_u64, 0_usize);
        for pack in &self.packs {
            if pack.pack.is_inline() {
                inline_count += 1;
                inline_bytes = inline_bytes.saturating_add(pack.pack.index.file_len);
            } else {
                file_count += 1;
            }
        }
        match added {
            Some((true, (size, ..))) => {
                inline_count += 1;
                inline_bytes = inline_bytes.saturating_add(size);
            }
            Some((false, _)) => file_count += 1,
            None => {}
        }
        if inline_count < CONSOLIDATE_INLINE_AT
            && inline_bytes < CONSOLIDATE_INLINE_BYTES
            && file_count < CONSOLIDATE_AT_PACKS
        {
            return false;
        }
        let mut inline = self.by_size(&[], true);
        let mut files = self.by_size(&[], false);
        if let Some((is_inline, (size, records, blocks, raw))) = added {
            let list = if is_inline { &mut inline } else { &mut files };
            list.push((size, records, blocks, raw, usize::MAX));
            list.sort_unstable();
        }
        let file_count = files.len();
        candidates_among_within(&inline, &files, file_count, budget).len() >= 2
    }

    /// The packs to consolidate now, positions in increasing order, leaving
    /// out `excluded`; empty when none is due. At `CONSOLIDATE_INLINE_AT`
    /// inline packs, as many of them as fit the budgets, smallest first
    /// (council s8 r2, r3). Else, at `CONSOLIDATE_AT_PACKS` pack files, a
    /// geometric group of files, as git's: the smallest while each next one
    /// is at most twice their total, so a large pack is rewritten only once
    /// the small ones have grown to its size. Only sound packs: a damaged one
    /// keeps its row and bitmaps as they are, and does not stop the others
    /// (council s6 r1).
    pub(crate) fn consolidation_candidates(
        &self,
        excluded: &[usize],
        budget: Budget,
    ) -> Vec<usize> {
        let files = self.packs.len()
            - self
                .packs
                .iter()
                .filter(|pack| pack.pack.is_inline())
                .count();
        candidates_among_within(
            &self.by_size(excluded, true),
            &self.by_size(excluded, false),
            files,
            budget,
        )
    }

    /// Whether there are at least `CONSOLIDATE_AT_PACKS` pack files (a
    /// count, no block walked).
    pub(crate) fn many_pack_files(&self, added: Option<(bool, PackStats)>) -> bool {
        let added = usize::from(matches!(added, Some((false, _))));
        self.packs
            .iter()
            .filter(|pack| !pack.pack.is_inline())
            .count()
            + added
            >= CONSOLIDATE_AT_PACKS
    }

    /// Whether, leaving out `excluded` and with the pack a batch just
    /// `added` (not in this catalog yet), at least `CONSOLIDATE_AT_PACKS`
    /// pack files remain among which a maintenance group exists (council
    /// s17, B2c): what a batch's own consolidation could not write.
    pub(crate) fn maintenance_due(
        &self,
        excluded: &[usize],
        added: Option<(bool, PackStats)>,
    ) -> bool {
        let mut files = self.by_size(excluded, false);
        if let Some((false, (size, records, blocks, raw))) = added {
            files.push((size, records, blocks, raw, usize::MAX));
            files.sort_unstable();
        }
        files.len() >= CONSOLIDATE_AT_PACKS
            && consolidation_group_within(&files, Budget::MAINTENANCE).len() >= 2
    }

    /// The pack files a maintenance pass consolidates (council s17, B2b):
    /// a geometric group of at least two, within half the reader's limits
    /// only, leaving out `excluded`; empty when none.
    pub(crate) fn maintenance_candidates(&self, excluded: &[usize]) -> Vec<usize> {
        consolidation_group_within(&self.by_size(excluded, false), Budget::MAINTENANCE)
    }

    /// The packs an explicit `layrs maintenance` consolidates into one in
    /// format 8 (council s36, D), as `git gc` repacks all into one: every
    /// pack, inline or not, leaving out `excluded`, smallest first while
    /// they hold at most `QUICK_REWRITE_RECORDS` records and their decompressed
    /// total stays within `raw` (the clustering bound, so the new pack is
    /// written clustered) and half the reader's limits; a pack past them is
    /// left as it is, to the geometric groups. Positions in increasing
    /// order; empty when fewer than two.
    pub(crate) fn whole_candidates(&self, excluded: &[usize], raw: u64) -> Vec<usize> {
        let mut all = self.by_size(excluded, false);
        all.extend(self.by_size(excluded, true));
        all.sort_unstable();
        let group = bounded_group_within(
            &all,
            false,
            Budget {
                bytes: u64::MAX,
                raw,
                records: QUICK_REWRITE_RECORDS,
            },
        );
        if group.len() >= 2 { group } else { Vec::new() }
    }

    /// (size, records, blocks, decompressed bytes, position) of the inline
    /// packs, or of the pack files, leaving out `excluded`; smallest first.
    fn by_size(&self, excluded: &[usize], inline: bool) -> Vec<(u64, u64, u64, u64, usize)> {
        let mut by_size: Vec<(u64, u64, u64, u64, usize)> = self
            .packs
            .iter()
            .enumerate()
            .filter(|(position, pack)| {
                pack.pack.is_inline() == inline && !excluded.contains(position)
            })
            .map(|(position, registered)| {
                let (size, records, blocks, raw) = pack_stats(&registered.pack.index);
                (size, records, blocks, raw, position)
            })
            .collect();
        by_size.sort_unstable();
        by_size
    }
}

/// The keys a question about object `id` asks of a pack's keys row: its
/// explicit record, and for a chunk or a manifest the file record aliases
/// that may stand for it (a whole chunk is named by its FileId).
fn object_keys(id: &StoreObjectId) -> CasResult<Vec<super::keys::Key>> {
    use super::keys::{self, key};
    let raw = pack2::raw_digest(id)?;
    let mut asked = vec![keys::explicit_key(pack2::kind_code(id.kind()), &raw)];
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
fn file_keys(file_id: &FileId) -> Vec<super::keys::Key> {
    use super::keys::{self, key};
    let raw = file_id.digest_bytes();
    vec![
        key(keys::FILEID_SECTION_TAG, &raw),
        key(keys::FILE_RECORD_TAG, &raw),
    ]
}

/// The key filters of the `damaged` packs whose keys row is sound and bound
/// to their registration (`rows`); read only when a pack is unreadable.
fn damaged_filters(
    connection: &Connection,
    damaged: &[(i64, CasError)],
    rows: &[RegisteredRow],
) -> HashMap<i64, super::keys::KeyFilter> {
    let mut filters = HashMap::new();
    if damaged.is_empty() {
        return filters;
    }
    let Ok(mut statement) = connection.prepare(
        "SELECT layout_digest,keys_digest,key_count,rice_bits,group_digests,filter,checksum          FROM cas_pack_keys WHERE pack_seq=?1",
    ) else {
        return filters;
    };
    for (seq, _) in damaged {
        let Some(row) = rows.iter().find(|row| row.seq == *seq) else {
            continue;
        };
        let stored = statement.query_row([seq], |stored| {
            Ok((
                stored.get::<_, Vec<u8>>(0)?,
                stored.get::<_, Vec<u8>>(1)?,
                stored.get::<_, i64>(2)?,
                stored.get::<_, i64>(3)?,
                stored.get::<_, Vec<u8>>(4)?,
                stored.get::<_, Vec<u8>>(5)?,
                stored.get::<_, Vec<u8>>(6)?,
            ))
        });
        let Ok((layout, keys_digest, count, bits, groups, filter, checksum)) = stored else {
            continue;
        };
        if let Some(filter) = super::keys::PackKeys::filter_of_row(
            &row.digest,
            &layout,
            &keys_digest,
            count,
            bits,
            groups,
            filter,
            &checksum,
        ) {
            filters.insert(*seq, filter);
        }
    }
    filters
}

/// A pack's size on disk, records, blocks and decompressed bytes: what the
/// consolidation budgets count.
pub(crate) type PackStats = (u64, u64, u64, u64);

pub(super) fn pack_stats(index: &pack2::Pack2Index) -> PackStats {
    (
        index.file_len,
        (index.explicit_count() + index.files.len()) as u64,
        index.blocks.len() as u64,
        index
            .blocks
            .iter()
            .map(|block| u64::from(block.raw_len))
            .sum(),
    )
}

/// The packs to consolidate among the inline packs and the pack files (each
/// smallest first, as `by_size` lists them; `file_count` pack files are
/// registered): at `CONSOLIDATE_INLINE_AT` inline packs or
/// `CONSOLIDATE_INLINE_BYTES`, as many of them as fit the budgets (council
/// s8 r2, r3); else, at `CONSOLIDATE_AT_PACKS` pack files, a geometric group
/// of files. Inline packs never join pack files (they wait for their own
/// merge). Empty when none is due.
#[cfg(test)]
fn candidates_among(
    inline: &[(u64, u64, u64, u64, usize)],
    files: &[(u64, u64, u64, u64, usize)],
    file_count: usize,
) -> Vec<usize> {
    candidates_among_within(inline, files, file_count, Budget::IN_BATCH)
}

/// `budget` without its record bound once `file_count` pack files are
/// registered, twice the trigger (council s37): when no maintenance runs
/// (disabled, or a library applying batches without the CLI), a batch
/// still keeps the pack count bounded, as before s36.
fn lifted_past_many(budget: Budget, file_count: usize) -> Budget {
    if file_count >= 2 * CONSOLIDATE_AT_PACKS {
        Budget {
            records: u64::MAX,
            ..budget
        }
    } else {
        budget
    }
}

/// `candidates_among` within `budget`.
fn candidates_among_within(
    inline: &[(u64, u64, u64, u64, usize)],
    files: &[(u64, u64, u64, u64, usize)],
    file_count: usize,
    budget: Budget,
) -> Vec<usize> {
    // Only the pack files a group may take count (skipped ones do not).
    let budget = lifted_past_many(budget, files.len());
    let inline_bytes = inline
        .iter()
        .fold(0_u64, |total, pack| total.saturating_add(pack.0));
    if inline.len() >= CONSOLIDATE_INLINE_AT || inline_bytes >= CONSOLIDATE_INLINE_BYTES {
        // Inline packs are bounded by the inline limit, and only a batch
        // merges them: no record bound, or packs of many small records
        // would never merge (council s37).
        let budget = Budget {
            records: u64::MAX,
            ..budget
        };
        let group = bounded_group_within(inline, false, budget);
        if group.len() >= 2 {
            return group;
        }
    }
    if file_count < CONSOLIDATE_AT_PACKS {
        return Vec::new();
    }
    consolidation_group_within(files, budget)
}

/// The packs to consolidate among `by_size` (size, records, blocks,
/// decompressed bytes, position; smallest first): from each size tier in
/// turn (a lone small pack must not block the tiers above it, council s6
/// r1), the first group of at least two, each next pack at most twice the
/// group's total, within half the reader's limits for one pack and the
/// inline budgets (on disk and decompressed). Positions in increasing order.
#[cfg(test)]
fn consolidation_group(by_size: &[(u64, u64, u64, u64, usize)]) -> Vec<usize> {
    consolidation_group_within(by_size, Budget::IN_BATCH)
}

/// `consolidation_group` within `budget`.
fn consolidation_group_within(
    by_size: &[(u64, u64, u64, u64, usize)],
    budget: Budget,
) -> Vec<usize> {
    for start in 0..by_size.len() {
        let chosen = bounded_group_within(&by_size[start..], true, budget);
        if chosen.len() >= 2 {
            return chosen;
        }
    }
    Vec::new()
}

/// The packs taken from `by_size` (smallest first) while the group stays
/// within the inline budgets (on disk and decompressed) and half the
/// reader's limits for one pack, and, `geometric`, while each next pack is
/// at most twice the group's total and no pack past `QUICK_REWRITE_RECORDS`
/// holds more than twice the records of the others. Without the geometric rule a pack that
/// does not fit is skipped, so one oversized pack never blocks the others
/// (council s8 r3). Positions in increasing order.
#[cfg(test)]
fn bounded_group(by_size: &[(u64, u64, u64, u64, usize)], geometric: bool) -> Vec<usize> {
    bounded_group_within(by_size, geometric, Budget::IN_BATCH)
}

/// `bounded_group` within `budget`.
fn bounded_group_within(
    by_size: &[(u64, u64, u64, u64, usize)],
    geometric: bool,
    budget: Budget,
) -> Vec<usize> {
    let mut chosen = Vec::new();
    let (mut total, mut records, mut blocks, mut raw) = (0_u64, 0_u64, 0_u64, 0_u64);
    let mut heaviest = 0_u64;
    for &(size, pack_records, pack_blocks, pack_raw, position) in by_size {
        if geometric && !chosen.is_empty() && size > total.saturating_mul(2) {
            break;
        }
        if geometric && !chosen.is_empty() {
            // Balanced in records too (council s36): a rewrite costs per
            // record, so a pack past `QUICK_REWRITE_RECORDS` (a large
            // import's file records) is rewritten only once the others
            // hold half as many records, not only half its size (a few
            // wide Trees make small packs large on disk). A pack that would
            // unbalance the group is skipped, not the end of it: packs of
            // alternating densities still group (council s37).
            let heaviest = heaviest.max(pack_records);
            let others = records + pack_records - heaviest;
            if heaviest > QUICK_REWRITE_RECORDS && heaviest > others.saturating_mul(2) {
                continue;
            }
        }
        // Within the inline budgets, and half the reader's limits for one
        // pack so the new pack always loads.
        let fits = total.saturating_add(size) <= budget.bytes
            && raw.saturating_add(pack_raw) <= budget.raw
            && records + pack_records <= (pack2::MAX_PACK_ENTRIES / 2).min(budget.records)
            && blocks + pack_blocks <= pack2::MAX_PACK_BLOCKS / 2;
        if !fits {
            if geometric {
                break;
            }
            continue;
        }
        total = total.saturating_add(size);
        raw = raw.saturating_add(pack_raw);
        records += pack_records;
        heaviest = heaviest.max(pack_records);
        blocks += pack_blocks;
        chosen.push(position);
    }
    chosen.sort_unstable();
    chosen
}

impl LoadedPack {
    /// The keys row this pack's index gives: what its builder wrote when it
    /// sealed it (`Pack2Builder::keys`), rebuilt from the index (each file
    /// record's alias manifest rebuilt and hashed) and, for history records
    /// (packs v4), from their bodies, read from blocks checked against their
    /// registered hashes (council s30: the logical digests are not in the
    /// index).
    fn rebuild_keys(
        &self,
        cas: &NativeCas,
        rice_bits: u8,
        authorize: &mut dyn FnMut(u64) -> bool,
    ) -> CasResult<RebuiltKeys> {
        use super::keys::{self, Ordinal, SectionEntry};
        let index = &self.index;
        let vanished = || pack2::pack2_corruption(&self.path, "pack record vanished");
        let explicit: Vec<(u8, [u8; 32])> = (0..index.explicit_count())
            .map(|ordinal| {
                index
                    .explicit(ordinal)
                    .map(|(code, id, _)| (code, *id))
                    .ok_or_else(vanished)
            })
            .collect::<CasResult<_>>()?;
        let manifests: Vec<[u8; 32]> = (0..index.files.len())
            .map(|file| self.alias_manifest_digest(file))
            .collect::<CasResult<_>>()?;
        let mut ordinals = Vec::with_capacity(explicit.len() + 2 * index.files.len());
        let mut tagged = Vec::with_capacity(explicit.len() + 3 * index.files.len());
        let history: std::collections::HashMap<u32, &pack2::HistoryEntry> = index
            .history
            .iter()
            .map(|entry| (entry.ordinal, entry))
            .collect();
        // The history records' logical digests, from their bodies: block by
        // block (one held at a time), each block authorized for the bytes
        // of its history records only (a block may hold content too, which
        // the audit charges elsewhere; council s31 r2) and checked against
        // its registered hash.
        let mut by_block: Vec<(u32, u32, u8, pack2::Location)> = index
            .history
            .iter()
            .map(|entry| {
                let (code, _, location) = index
                    .explicit(entry.ordinal as usize)
                    .ok_or_else(vanished)?;
                Ok((location.block, entry.ordinal, code, location))
            })
            .collect::<CasResult<_>>()?;
        by_block.sort_unstable_by_key(|(block, ordinal, _, _)| (*block, *ordinal));
        let file = if self.image.is_none() && !by_block.is_empty() {
            match self.open(cas) {
                Ok(file) => Some(file),
                Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
            }
        } else {
            None
        };
        let mut digests: HashMap<u32, [u8; 32]> = HashMap::with_capacity(history.len());
        for group in by_block.chunk_by(|left, right| left.0 == right.0) {
            let block = group[0].0;
            let bytes: u64 = group
                .iter()
                .map(|(_, _, _, location)| u64::from(location.length))
                .sum();
            if !authorize(bytes) {
                return Ok(RebuiltKeys::Incomplete);
            }
            let read = match (&self.image, &file) {
                (Some(image), _) => pack2::read_block_from(
                    pack2::PackSource::Image(image),
                    &self.path,
                    index,
                    block,
                ),
                (None, Some(file)) => pack2::read_block(file.file(), &self.path, index, block),
                (None, None) => Err(vanished()),
            }
            .and_then(|raw| pack2::check_block_hash(index, block, &raw, &self.path).map(|()| raw));
            #[cfg(any(test, feature = "test-support"))]
            BLOCKS_READ.with(|count| count.set(count.get() + 1));
            let raw = match read {
                Ok(raw) => raw,
                Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
            };
            // The canonical forms are larger than binary bodies (phase 3c):
            // their growth is authorized before they are built.
            let mut bodies = Vec::with_capacity(group.len());
            let mut extra = 0_u64;
            for (_, ordinal, code, location) in group {
                // A sound block whose record disagrees with its index is
                // damage, not a keys row problem (council s33 r2).
                let body =
                    match pack2::record_body(&raw, *location, *code, index.version, &self.path) {
                        Ok(body) => body,
                        Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
                    };
                if pack2::record_codec(index.version, *code) == pack2::CODEC_BINARY {
                    let Some(expanded) = binary_expanded_len(*code, None, body) else {
                        return Ok(RebuiltKeys::HistoryUnreadable(pack2::pack2_corruption(
                            &self.path,
                            "binary history record does not walk",
                        )));
                    };
                    extra = extra.saturating_add(expanded.saturating_sub(body.len() as u64));
                }
                bodies.push((*ordinal, *code, body));
            }
            if extra > 0 && !authorize(extra) {
                return Ok(RebuiltKeys::Incomplete);
            }
            for (ordinal, code, body) in bodies {
                let canonical = match history_canonical(index.version, code, body, &self.path) {
                    Ok(canonical) => canonical,
                    Err(error) => return Ok(RebuiltKeys::HistoryUnreadable(error)),
                };
                digests.insert(ordinal, pack2::history_digest(&canonical));
            }
        }
        for (ordinal, (code, id)) in explicit.iter().enumerate() {
            match history.get(&(ordinal as u32)) {
                Some(entry) => ordinals.push(Ordinal::History {
                    kind_code: *code,
                    id,
                    sequence: entry.sequence,
                    space: index.space_of(entry),
                    digest: digests.get(&(ordinal as u32)).ok_or_else(vanished)?,
                }),
                None => ordinals.push(Ordinal::Explicit {
                    kind_code: *code,
                    id,
                }),
            }
            tagged.push(keys::explicit_key(*code, id));
        }
        for space in &index.spaces {
            tagged.push(keys::space_history_key(space));
        }
        for (record, manifest_id) in index.files.iter().zip(&manifests) {
            ordinals.push(Ordinal::ChunkAlias {
                file_id: &record.file_id,
                chunk_id: &record.chunk_id,
                recipe: record.recipe.code(),
                length: u64::from(record.location.length),
            });
            ordinals.push(Ordinal::ManifestAlias {
                file_id: &record.file_id,
                manifest_id,
            });
            tagged.push(keys::key(keys::FILE_RECORD_TAG, &record.file_id));
            if record.recipe != pack2::Recipe::Whole {
                tagged.push(keys::key(keys::CHUNK_ALIAS_TAG, &record.chunk_id));
            }
            tagged.push(keys::key(keys::MANIFEST_ALIAS_TAG, manifest_id));
        }
        let section: Vec<SectionEntry<'_>> = index
            .fileid_section
            .iter()
            .map(|entry| SectionEntry {
                file_id: &entry.file_id,
                manifest_position: entry.manifest,
                length: entry.byte_length,
            })
            .collect();
        for entry in &index.fileid_section {
            tagged.push(keys::key(keys::FILEID_SECTION_TAG, &entry.file_id));
        }
        keys::PackKeys::build(&ordinals, &section, tagged, rice_bits)
            .map(RebuiltKeys::Keys)
            .map_err(|error| pack2::pack2_corruption(&self.path, error.to_string()))
    }

    /// The identity and form of each logical ordinal of this pack.
    fn logical_keys(&self) -> CasResult<Vec<(LogicalKey, Identity)>> {
        let index = &self.index;
        let chunk = pack2::kind_code(StoreObjectKind::ChunkRaw);
        let manifest = pack2::kind_code(StoreObjectKind::FileManifest);
        let mut keys = Vec::with_capacity(usize::try_from(index.logical_count()).unwrap_or(0));
        for ordinal in 0..index.explicit_count() {
            let (code, id, _) = index
                .explicit(ordinal)
                .ok_or_else(|| pack2::pack2_corruption(&self.path, "pack record vanished"))?;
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
    /// Format 6, under the exclusive Store lock: writes the registered packs
    /// at `candidates` (positions in `catalog`) into one new pack and
    /// publishes it durably. Each block of each candidate is read once (its
    /// checksum checked), and every record copied is first verified against
    /// its id; a record held by several candidates is written once. The
    /// caller registers the new pack, remaps every admission bitmap and
    /// unregisters the old packs in one transaction. A failure names the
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
        let (pack, inline, _, pack_keys) = self.publish_pack2(open).map_err(general)?;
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
        // A File kept whole in one candidate and as a v1 file record in
        // another (received, or captured before format 7): the whole record
        // keeps the file record, the v1 chunk and manifest are copied as
        // explicit records (council s16 r1). Both identities stay.
        let whole_files: HashSet<[u8; 32]> = candidates
            .iter()
            .filter_map(|position| catalog.packs.get(*position))
            .flat_map(|registered| registered.pack.index.files.iter())
            .filter(|record| record.recipe == Recipe::Whole)
            .map(|record| record.file_id)
            .collect();
        let mut packs = Vec::with_capacity(candidates.len());
        let mut keys_of = Vec::with_capacity(candidates.len());
        // Candidates that fit in memory are copied clustered (council s24,
        // phase 1): every record read first, then written grouped by kind
        // and, for Trees, by folder lineage, in larger blocks.
        let raw_total: u64 = candidates
            .iter()
            .filter_map(|position| catalog.packs.get(*position))
            .flat_map(|registered| registered.pack.index.blocks.iter())
            .map(|block| u64::from(block.raw_len))
            .sum();
        if raw_total <= self.cluster_max_raw() {
            return self.copy_clustered(catalog, candidates, open, &whole_files);
        }
        // Past the clustering bound, into packs v4: each block's records
        // keep the order they were written in (phase 3d). Blocks keep the
        // default target: this copy mixes kinds, and a cold read of one
        // file would decompress a whole shared block (council s34).
        let written_order = open.builder.version() >= pack2::PACK2_VERSION_HISTORY;
        for &position in candidates {
            // Only what the candidate's own bytes prove (corruption, a wrong
            // id, a registered file missing) names it; a plain I/O failure
            // (a scanner holding the file, a flaky volume) is general and
            // retried later (council s6 r3).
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
                if written_order {
                    records.sort_by_key(|record| record_offset(index, *record));
                }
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
    /// folder; each group in the candidates' order) into blocks of
    /// `CLUSTER_BLOCK` raw bytes. The same records, checks and remap as the
    /// plain copy; only their places differ.
    ///
    /// Into packs v4 (phase 3d), within a group records keep their places
    /// in the candidates (candidate, block, offset), not their ordinals'
    /// order (the ids'), so the versions of a folder stay in the order they
    /// were written, and each batch's Step, RepositoryView, Operations and
    /// StepObservations stay together. Candidates come in registration
    /// order: the order their batches were written, until a consolidation
    /// of packs that were not adjacent registers older records after newer
    /// ones (a locality heuristic, not a chronology; council s34). Each
    /// group starts a block, and Trees share blocks of up to
    /// `TREE_CLUSTER_BLOCK` raw bytes.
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
        let written_order = open.builder.version() >= pack2::PACK2_VERSION_HISTORY;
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
                raws.push(raw);
                let at = raws.len() - 1;
                for record in block_records {
                    let key = cluster_key(loaded, &raws[at], record, written_order);
                    // Into packs v4, by place in the block: the order written.
                    let order = if written_order {
                        (at, record_offset(index, record))
                    } else {
                        (records.len(), 0)
                    };
                    records.push((key, order, candidate, at, record));
                }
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
            records.sort_by(|left, right| (&left.0, left.1).cmp(&(&right.0, right.1)));
        }
        let _write_span = crate::perf::span("cas.cluster_write");
        open.builder.set_block_target(CLUSTER_BLOCK);
        let mut explicit_written: HashSet<(u8, [u8; 32])> = HashSet::new();
        let mut files_written: HashMap<[u8; 32], FileIdentity> = HashMap::new();
        let tree = pack2::kind_code(StoreObjectKind::Tree);
        let mut group = None;
        for ((code, _, _), _, candidate, at, record) in records {
            // Into packs v4, each group starts a block; Trees share blocks
            // of up to `TREE_CLUSTER_BLOCK` (phase 3d).
            if written_order && group != Some(code) {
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
            general(pack2::pack2_corruption(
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
                    // stands for exactly this object, else the explicit
                    // record it was copied as (council s16 r1).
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

    /// Builds, outside the exclusive Store lock (council s17, B2b), the
    /// consolidation of `candidates`: a sealed, synced and verified pack
    /// file under a temporary name in the packs directory, which orphan
    /// collection ignores (not a pack name) and which is unlinked if it is
    /// dropped unpublished. `publish_maintenance` publishes it under the
    /// exclusive lock.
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
            pack2::verify_written(open.file().map_err(general)?.file(), &open.path, &sealed)
                .map_err(general)?;
        }
        // The remap too, from the verified file under its temporary name and
        // for the name it is published under: the exclusive session only
        // publishes it and registers it against the current bitmaps.
        let temporary = open
            .path
            .file_name()
            .map(OsStr::to_os_string)
            .ok_or_else(|| general(pack2::pack2_corruption(&open.path, "no file name")))?;
        let new = self
            .load_pack_from_disk(&PacksDirectory::default(), &temporary)
            .map_err(general)?;
        // The file read back is the one written and verified (council s19
        // r2): its index digest is the sealed one.
        if new.index.digest != sealed.digest {
            return Err(general(pack2::pack2_corruption(
                &open.path,
                "maintenance pack changed after it was verified",
            )));
        }
        let _span = crate::perf::span("cas.maintenance_remap");
        let consolidation = Self::remap_consolidation(
            &new,
            (pack2::new_pack2_name(), sealed.digest, sealed.logical),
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
            return Err(general(pack2::pack2_corruption(
                &target,
                "published pack is not the file written",
            )));
        }
        // As an ordinary publication: `packs` may have just been created
        // (the first on-disk pack of a format 8 Store), so its entry in
        // `objects` must be durable before the catalog drops the sources.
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
                    let builder = Pack2Builder::start_for(
                        &mut sink,
                        self.whole_files,
                        self.bitmap_admissions,
                    )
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
        record: pack2::RecordRef,
        whole_files: &HashSet<[u8; 32]>,
        explicit_written: &mut HashSet<(u8, [u8; 32])>,
        files_written: &mut HashMap<[u8; 32], FileIdentity>,
    ) -> Result<(), CopyFailure> {
        let index = &loaded.index;
        let path = open.path.clone();
        let write = |error| CopyFailure::Target(io_error("write CAS pack", &path, error));
        let sink = &mut open.sink;
        match record {
            pack2::RecordRef::Explicit(ordinal) => {
                let (code, id, location) = index
                    .explicit(ordinal)
                    .ok_or_else(|| pack2::pack2_corruption(&loaded.path, "pack record vanished"))?;
                let id = *id;
                // A history record (packs v4) keeps its sequence and Space; a
                // duplicate must be equal, bytes and sequence (council s27).
                if pack2::is_history_code(code) {
                    let entry = index.history_entry(ordinal).ok_or_else(|| {
                        pack2::pack2_corruption(&loaded.path, "history record has no entry")
                    })?;
                    // Its block was checked against its registered hash
                    // (`checked_block`); the builder encodes its canonical
                    // bytes for the target pack's codec.
                    let stored =
                        pack2::record_body(raw, location, code, index.version, &loaded.path)?;
                    let body = &history_canonical(index.version, code, stored, &loaded.path)?[..];
                    // Consolidation retires the sources: a copied history
                    // record must decode to the id its key names, in
                    // canonical bytes, in the Space its entry names (council
                    // s28).
                    check_history_body(code, &id, body, index.space_of(entry))
                        .map_err(|reason| pack2::pack2_corruption(&loaded.path, reason))?;
                    open.builder
                        .add_history_record(
                            sink,
                            code,
                            id,
                            body,
                            entry.sequence,
                            index.space_of(entry).map(str::to_owned),
                        )
                        .map_err(|error| {
                            if error.kind() == io::ErrorKind::InvalidData {
                                CopyFailure::Source(pack2::pack2_corruption(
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
                let kind = pack2::kind_of_code(code)
                    .ok_or_else(|| pack2::pack2_corruption(&loaded.path, "unknown record kind"))?;
                let object_id = pack2::object_id_of(kind, &id)?;
                let body = pack2::record_body(raw, location, code, index.version, &loaded.path)?;
                let object =
                    validate_pack_record(index.version, &object_id, body, self.whole_files)?;
                let target = open.builder.version();
                let reencoded = if pack2::record_codec(index.version, code)
                    == pack2::record_codec(target, code)
                {
                    None
                } else {
                    Some(match &object {
                        CanonicalObject::Tree(tree) if pack2::binary_trees(target) => {
                            // Decoded back before it is written, as every
                            // fresh binary Tree (council s32 r2).
                            let binary = encode_tree_binary(tree);
                            decode_tree_binary(&object_id, &binary)?;
                            binary
                        }
                        other if pack2::record_codec(target, code) == pack2::CODEC_BINARY => {
                            let canonical = encode_object(other)?;
                            let own = object_id.to_string();
                            let binary = encode_value_binary(&canonical, Some(&own))
                                .ok_or_else(|| corruption(&object_id, "record is not JSON"))?;
                            validate_pack_record(target, &object_id, &binary, self.whole_files)?;
                            binary
                        }
                        other => encode_object(other)?,
                    })
                };
                open.builder
                    .add_record(sink, kind, id, reencoded.as_deref().unwrap_or(body), None)
                    .map_err(write)?;
                if let CanonicalObject::FileManifest(manifest) = &object {
                    let file_raw = pack2::hex_digest(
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
            pack2::RecordRef::File(file) => {
                let record = index.files[file];
                let identity = FileIdentity {
                    file_id: record.file_id,
                    chunk_id: record.chunk_id,
                    recipe: record.recipe,
                    manifest_id: loaded.alias_manifest_digest(file)?,
                };
                // A v1 record of a File also kept whole is copied as explicit
                // records whichever comes first (council s16 r2): only the
                // whole record is a file record.
                let explicit =
                    record.recipe != Recipe::Whole && whole_files.contains(&record.file_id);
                if !explicit {
                    match files_written.get(&record.file_id) {
                        Some(written) if *written == identity => return Ok(()),
                        Some(_) => {
                            return Err(CopyFailure::Source(pack2::pack2_corruption(
                                &loaded.path,
                                "one FileId has two different file records",
                            )));
                        }
                        None => {}
                    }
                }
                let (_, chunk_id) = loaded.alias_ids(file)?;
                let body = pack2::record_body(
                    raw,
                    record.location,
                    FILE_KIND,
                    index.version,
                    &loaded.path,
                )?;
                validate_file_record_chunk(chunk_id, body, record.recipe)?;
                if explicit {
                    // Its File is kept whole too: this v1 chunk and manifest
                    // become explicit records.
                    let chunk_code = pack2::kind_code(StoreObjectKind::ChunkRaw);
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
                    let manifest_code = pack2::kind_code(StoreObjectKind::FileManifest);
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

    /// Forgets the process cache of packs that are no longer registered.
    pub(crate) fn forget_packs(&self, names: &[OsString]) {
        if let Ok(mut cache) = pack_cache().lock() {
            for name in names {
                cache.remove(&(self.compact_key(), name.clone()));
            }
        }
    }
}

/// A registered pack missing on disk is corruption; other I/O stays I/O.
fn missing_or_io(operation: &'static str, path: &Path, error: io::Error) -> CasError {
    if error.kind() == io::ErrorKind::NotFound {
        pack2::pack2_corruption(path, "registered pack is missing")
    } else {
        io_error(operation, path, error)
    }
}

fn sql_error(error: rusqlite::Error) -> CasError {
    CasError::Io {
        operation: "read registered CAS catalog",
        path: PathBuf::from("metadata/layrs.sqlite3"),
        message: error.to_string(),
    }
}

/// What `keys_row_problems` found.
pub(crate) struct KeysRowCheck {
    /// Keys rows that differ from their pack.
    pub(crate) problems: Vec<(PathBuf, String)>,
    /// Packs whose history blocks or records could not be read, failed
    /// their hash, or do not decode (packs v4) to rebuild their row:
    /// corruption, not a row problem.
    pub(crate) corrupt: Vec<(PathBuf, CasError)>,
    /// Whether every row was checked within the budget.
    pub(crate) complete: bool,
}

/// What rebuilding a keys row gave.
pub(crate) enum RebuiltKeys {
    Keys(super::keys::PackKeys),
    /// The budget stopped it.
    Incomplete,
    /// A history block or record could not be read, failed its hash, or
    /// does not decode.
    HistoryUnreadable(CasError),
}

/// A kept block's raw bytes and its registered hash check.
type RecentBlock = (Arc<Vec<u8>>, Option<bool>);

/// The decompressed blocks a catalog keeps, by (pack, block): the raw
/// bytes and their registered hash check (not yet, passed, or failed); the
/// newest first in `order`, within `RECENT_BLOCKS` and `RECENT_BYTES`.
#[derive(Default)]
struct RecentBlocks {
    entries: HashMap<(usize, u32), RecentBlock>,
    order: VecDeque<(usize, u32)>,
    bytes: usize,
}

impl fmt::Debug for RecentBlocks {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecentBlocks")
            .field("blocks", &self.order.len())
            .field("bytes", &self.bytes)
            .finish()
    }
}

impl RecentBlocks {
    fn get(&self, key: (usize, u32)) -> Option<RecentBlock> {
        self.entries
            .get(&key)
            .map(|(raw, checked)| (Arc::clone(raw), *checked))
    }

    /// Keeps a block read cold, unless another reader kept it meanwhile
    /// (council s34: one copy per block), then drops the oldest past the
    /// bounds (the newest always stays).
    fn insert(&mut self, key: (usize, u32), raw: Arc<Vec<u8>>, checked: Option<bool>) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.bytes += raw.len();
        self.entries.insert(key, (raw, checked));
        self.order.push_front(key);
        while self.order.len() > 1
            && (self.order.len() > RECENT_BLOCKS || self.bytes > RECENT_BYTES)
        {
            if let Some(old) = self.order.pop_back() {
                if let Some((raw, _)) = self.entries.remove(&old) {
                    self.bytes -= raw.len();
                }
            }
        }
    }

    /// Records the hash check of `raw` on its entry, only if that entry
    /// still holds the very buffer that was hashed: meanwhile the block may
    /// have been evicted and read again, other bytes under the same key
    /// (council s31 r2).
    fn mark_checked(&mut self, key: (usize, u32), raw: &Arc<Vec<u8>>, passed: bool) {
        if let Some(entry) = self.entries.get_mut(&key) {
            if Arc::ptr_eq(&entry.0, raw) {
                entry.1 = Some(passed);
            }
        }
    }
}

/// What a format 8 batch registered before its validation. Its validating
/// reader reads records that are not content only from earlier
/// registrations: without `objects` rows, the batch's own Steps and Views
/// would otherwise look durable (council s25, the durable horizon).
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
    pack: Arc<LoadedPack>,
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

/// One `cas_packs` row, as registered (sound or not).
#[derive(Debug)]
struct RegisteredRow {
    seq: i64,
    name: OsString,
    digest: Vec<u8>,
    entries: i64,
    /// Its declared form (`stored_inline`: 1 inline, 0 file; anything else
    /// is an invalid row).
    form: i64,
    image: ImageRow,
}

/// Whether reading an inline image failed on what its stored bytes prove.
fn image_damage(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => matches!(
            failure.code,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
        ),
        rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::FromSqlConversionFailure(..) => {
            true
        }
        _ => false,
    }
}

/// What `cas_pack_inline` holds for a registered pack.
#[derive(Debug)]
enum ImageRow {
    Absent,
    /// The image of a pack declared inline.
    Present(Arc<[u8]>),
    /// An image row that could not be read: damage to that pack only
    /// (council s8 r2).
    Unreadable(String),
    /// An image row beside a pack not declared inline (not read).
    Stray,
}

impl RegisteredRow {
    fn inline(&self) -> bool {
        self.form == 1
    }

    /// Where the pack's bytes are, for findings: its database row or its
    /// file, as its registration declares.
    fn location(&self, cas: &NativeCas) -> PathBuf {
        if self.inline() {
            cas.inline_label(&self.name)
        } else {
            cas.objects_dir.join(PACKS_DIR).join(&self.name)
        }
    }

    /// The pack in its declared form: an inline pack is read from its
    /// image (missing is corruption, never a file), a file pack from disk
    /// (an image beside it is corruption); an invalid row is never loaded.
    fn load(
        &self,
        cas: &NativeCas,
        packs: &PacksDirectory,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let corrupt = |reason: &str| pack2::pack2_corruption(&self.location(cas), reason);
        if !pack2::valid_pack2_name(&self.name)
            || self.digest.len() != 32
            || self.entries < 0
            || !(0..=1).contains(&self.form)
        {
            return Err(corrupt("invalid cas_packs row"));
        }
        match (self.inline(), &self.image) {
            (true, ImageRow::Present(image)) => {
                cas.inline_pack(&self.name, Arc::clone(image), fresh)
            }
            (true, ImageRow::Unreadable(error)) => Err(corrupt(&format!(
                "inline pack image is unreadable: {error}"
            ))),
            (true, _) => Err(corrupt("inline pack image is missing")),
            (false, ImageRow::Absent) => cas.loaded_pack_in(packs, &self.name, fresh),
            (false, _) => Err(corrupt("pack file has an inline image")),
        }
    }
}

/// One physical copy an audit checked: a pack record or a loose object.
#[derive(Debug)]
pub(crate) struct AuditedCopy {
    pub(crate) path: PathBuf,
    /// The object id (for a file record: its chunk), or the pack itself.
    pub(crate) object: String,
    pub(crate) message_prefix: String,
    pub(crate) result: CasResult<()>,
    /// The whole registered pack is unreadable (its records unnamed).
    pub(crate) pack_level: bool,
    /// One block failed its registered hash (packs v4): reported for the
    /// block, not counted as a copy (council s31 r3).
    pub(crate) block_level: bool,
}

/// An audit's next step: the bytes it is about to read and decode (so the
/// auditor authorizes them first, against its budgets), or a copy checked.
#[derive(Debug)]
pub(crate) enum AuditEvent {
    /// One pack block: its records' canonical bytes split into envelope
    /// (decoded) and chunk (hashed) bytes, from the validated index.
    Block {
        envelope_bytes: u64,
        chunk_bytes: u64,
    },
    /// One registered loose object of `bytes` canonical bytes.
    Loose {
        envelope: bool,
        bytes: u64,
    },
    Copy(AuditedCopy),
}

#[derive(Clone, Copy, Debug)]
struct LooseEntry {
    kind: u8,
    byte_length: u64,
}

/// Content admissions of one Space in one SQLite snapshot.
#[derive(Debug, Default)]
pub(crate) struct SpaceAdmissions {
    bitmaps: HashMap<i64, Vec<u8>>,
    loose: HashSet<[u8; 32]>,
}

/// A manifest of a File, as the catalog lists them.
#[derive(Clone, Debug)]
pub(crate) struct FileManifestEntry {
    pub(crate) id: FileManifestId,
    /// The manifest's file byte length (FileId section, file record or
    /// `loose_objects`), never read from the content.
    pub(crate) file_length: u64,
    pub(crate) placement: Placement,
}

/// The registered packs and loose objects of one SQLite snapshot, and the
/// content admissions of the Spaces read from it.
#[derive(Debug)]
pub(crate) struct RegisteredCatalog {
    packs: Vec<RegisteredPack>,
    /// Registered packs that cannot be read: (pack_seq, error).
    damaged: Vec<(i64, CasError)>,
    /// The key filters of the unreadable packs whose keys row is sound
    /// (council s17, B1b).
    damaged_filters: HashMap<i64, super::keys::KeyFilter>,
    /// Every `cas_packs` row of the snapshot, sound or damaged.
    rows: Vec<RegisteredRow>,
    /// Whether every pack was loaded from the metadata on disk now (an
    /// audit catalog) rather than from the process cache.
    fresh: bool,
    loose: BTreeMap<[u8; 32], LooseEntry>,
    /// FileId -> loose manifests (manifests over 1 MiB): raw manifest id and
    /// file length.
    loose_by_file: BTreeMap<[u8; 32], Vec<([u8; 32], u64)>>,
    admissions: Mutex<HashMap<String, Arc<SpaceAdmissions>>>,
    /// Last decompressed blocks, at most `RECENT_BLOCKS` and
    /// `RECENT_BYTES`.
    recent: Mutex<RecentBlocks>,
    /// Pack files kept open while a bulk read holds this catalog
    /// (`hold_pack_files`), by pack position, at most `HELD_PACKS_MAX`;
    /// closed when the last hold ends (ADR 0026, council s9 r1). Opened for
    /// reading only, with every sharing mode, so a pack retired meanwhile can
    /// still be deleted; its bytes do not change (each block is checked
    /// against its checksum, each record against its id).
    open_packs: Mutex<HashMap<usize, Arc<PinnedFile>>>,
    /// Bulk reads holding this catalog's pack files.
    holds: std::sync::atomic::AtomicUsize,
}

/// A bulk read's hold on a catalog's pack files: while one is alive, the
/// catalog keeps the pack files it reads open instead of opening one per
/// block; they are closed when the last hold is dropped.
pub(crate) struct CatalogHold(Arc<RegisteredCatalog>);

impl CatalogHold {
    /// Whether this hold is on `catalog`.
    pub(crate) fn holds(&self, catalog: &Arc<RegisteredCatalog>) -> bool {
        Arc::ptr_eq(&self.0, catalog)
    }
}

impl Drop for CatalogHold {
    fn drop(&mut self) {
        let catalog = &self.0;
        // Under the lock a reader checks `holds` before keeping a file.
        let mut open = catalog
            .open_packs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if catalog
            .holds
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            held_packs().fetch_sub(open.len(), std::sync::atomic::Ordering::AcqRel);
            open.clear();
        }
    }
}

impl RegisteredCatalog {
    /// Block `block` of pack `pack`, decompressed. Content records are
    /// verified against their ids by their readers; its registered hash is
    /// not checked here (`checked_block` does).
    fn block(&self, cas: &NativeCas, pack: usize, block: u32) -> CasResult<Arc<Vec<u8>>> {
        self.cached_block(cas, pack, block, false)
    }

    /// `block`, checked against its registered hash (packs v4) before it is
    /// served: every history read and every consolidation copy reads
    /// through this (council s30).
    fn checked_block(&self, cas: &NativeCas, pack: usize, block: u32) -> CasResult<Arc<Vec<u8>>> {
        self.cached_block(cas, pack, block, true)
    }

    fn cached_block(
        &self,
        cas: &NativeCas,
        pack: usize,
        block: u32,
        check: bool,
    ) -> CasResult<Arc<Vec<u8>>> {
        let loaded = &self.packs[pack].pack;
        let failed = || {
            pack2::pack2_corruption(
                &loaded.path,
                format!("pack block {block} differs from its registered hash"),
            )
        };
        let cached = self
            .recent
            .lock()
            .ok()
            .and_then(|recent| recent.get((pack, block)));
        if let Some((raw, checked)) = cached {
            match (check, checked) {
                (false, _) | (true, Some(true)) => return Ok(raw),
                (true, Some(false)) => return Err(failed()),
                (true, None) => {
                    // Hashed outside the lock: other readers keep using it.
                    let passed =
                        pack2::check_block_hash(&loaded.index, block, &raw, &loaded.path).is_ok();
                    if let Ok(mut recent) = self.recent.lock() {
                        recent.mark_checked((pack, block), &raw, passed);
                    }
                    return if passed { Ok(raw) } else { Err(failed()) };
                }
            }
        }
        let raw = Arc::new(self.read_pack_block(cas, pack, block)?);
        crate::perf::count("cas.block_decompressed", 1);
        #[cfg(any(test, feature = "test-support"))]
        BLOCKS_READ.with(|count| count.set(count.get() + 1));
        // A failed check is kept too, so a damaged block is not decompressed
        // again for each of its records.
        let checked = check
            .then(|| pack2::check_block_hash(&loaded.index, block, &raw, &loaded.path).is_ok());
        if kept_in_recent(loaded.index.version, &raw) {
            if let Ok(mut recent) = self.recent.lock() {
                recent.insert((pack, block), Arc::clone(&raw), checked);
            }
        }
        if checked == Some(false) {
            return Err(failed());
        }
        Ok(raw)
    }

    /// Test support: how many pack files this catalog keeps open now.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn held_pack_count(&self) -> usize {
        self.open_packs.lock().map_or(0, |open| open.len())
    }

    /// A hold on this catalog's pack files for a bulk read (see
    /// `CatalogHold`).
    pub(crate) fn hold_pack_files(self: &Arc<Self>) -> CatalogHold {
        let _open = self
            .open_packs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.holds.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        CatalogHold(Arc::clone(self))
    }

    /// Block `block` of pack `pack`. Without a hold the pack file is opened
    /// for this read only (ADR 0026); while one is held, through the file
    /// kept open (opened on first use, at most `HELD_PACKS_MAX`).
    fn read_pack_block(&self, cas: &NativeCas, pack: usize, block: u32) -> CasResult<Vec<u8>> {
        let loaded = &self.packs[pack].pack;
        let held = || self.holds.load(std::sync::atomic::Ordering::Acquire) > 0;
        if loaded.is_inline() || !held() {
            return loaded.read_block(cas, block);
        }
        let kept = self
            .open_packs
            .lock()
            .ok()
            .and_then(|open| open.get(&pack).cloned());
        let file = match kept {
            Some(file) => file,
            None => {
                let _span = crate::perf::span("cas.pack_open");
                let file = Arc::new(loaded.open(cas)?);
                if let Ok(mut open) = self.open_packs.lock() {
                    let reserved = || {
                        held_packs()
                            .fetch_update(
                                std::sync::atomic::Ordering::AcqRel,
                                std::sync::atomic::Ordering::Acquire,
                                |kept| (kept < HELD_PACKS_PROCESS_MAX).then_some(kept + 1),
                            )
                            .is_ok()
                    };
                    if held()
                        && !open.contains_key(&pack)
                        && open.len() < HELD_PACKS_MAX
                        && reserved()
                    {
                        open.insert(pack, Arc::clone(&file));
                    }
                }
                file
            }
        };
        pack2::read_block(file.file(), &loaded.path, &loaded.index, block)
    }

    fn body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let block = self.block(cas, pack, location.block)?;
        let loaded = &self.packs[pack].pack;
        Ok(
            pack2::record_body(&block, location, kind, loaded.index.version, &loaded.path)?
                .to_vec(),
        )
    }

    /// A history record's body, from a block checked against its registered
    /// hash: a history id is not a content address (council s28 r2, s30).
    fn history_body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let raw = self.history_raw_body(cas, pack, kind, location)?;
        let loaded = &self.packs[pack].pack;
        history_canonical(loaded.index.version, kind, &raw, &loaded.path)
    }

    /// A history record's stored body (binary in packs v4), from a block
    /// checked against its registered hash.
    fn history_raw_body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let block = self.checked_block(cas, pack, location.block)?;
        let loaded = &self.packs[pack].pack;
        Ok(
            pack2::record_body(&block, location, kind, loaded.index.version, &loaded.path)?
                .to_vec(),
        )
    }

    /// Reads `cas_packs` and `loose_objects` from `connection` (one SQLite
    /// snapshot) and binds every registered pack to its validated index.
    pub(crate) fn load(connection: &Connection, cas: &NativeCas) -> CasResult<Self> {
        Self::load_with(connection, cas, false)
    }

    /// `load` from the metadata on disk now, never from the process cache:
    /// what audits (fsck) use.
    pub(crate) fn load_fresh(connection: &Connection, cas: &NativeCas) -> CasResult<Self> {
        Self::load_with(connection, cas, true)
    }

    fn load_with(connection: &Connection, cas: &NativeCas, fresh: bool) -> CasResult<Self> {
        let _span = crate::perf::span("cas.compact_catalog");
        let mut statement = connection
            .prepare(
                "SELECT pack_seq, name, index_digest, entries, stored_inline \
                 FROM cas_packs ORDER BY pack_seq",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(sql_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_error)?;
        // Which packs have an image row (their sequence numbers only); each
        // image is then read alone, in this same snapshot, so one unreadable
        // image damages its pack only (council s8 r2).
        // With their lengths, so an image past the limit is damage to its
        // pack without being read (council s8 r3).
        let with_image: HashMap<i64, i64> = connection
            .prepare("SELECT pack_seq, length(image) FROM cas_pack_inline")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()
            })
            .map_err(sql_error)?;
        let mut read_image = connection
            .prepare("SELECT image FROM cas_pack_inline WHERE pack_seq=?1")
            .map_err(sql_error)?;
        let mut packs = Vec::with_capacity(rows.len());
        let mut damaged = Vec::new();
        let mut registered_rows = Vec::with_capacity(rows.len());
        let packs_directory = PacksDirectory::default();
        // The process cache keeps only this Store's registered packs: one a
        // consolidation retired (here or in another process) is forgotten.
        if let Ok(mut cache) = pack_cache().lock() {
            let key = cas.compact_key();
            let registered: HashSet<&str> = rows.iter().map(|row| row.1.as_str()).collect();
            cache.retain(|(store, name), _| {
                store != &key || name.to_str().is_some_and(|name| registered.contains(name))
            });
        }
        for (seq, name, digest, entries, form) in rows {
            let image = match (with_image.get(&seq), form == 1) {
                (None, _) => ImageRow::Absent,
                (Some(_), false) => ImageRow::Stray,
                (Some(&length), true)
                    if usize::try_from(length)
                        .is_ok_and(|length| (1..=MAX_INLINE_IMAGE_BYTES).contains(&length)) =>
                {
                    match read_image.query_row([seq], |row| row.get::<_, Vec<u8>>(0)) {
                        Ok(image) => ImageRow::Present(Arc::from(image)),
                        // What the stored bytes prove (a damaged page, a
                        // value of another type) damages this pack only; any
                        // other error (I/O, busy, memory) fails the catalog,
                        // to be retried (council s8 r3).
                        Err(error) if image_damage(&error) => {
                            ImageRow::Unreadable(error.to_string())
                        }
                        Err(error) => return Err(sql_error(error)),
                    }
                }
                (Some(length), true) => {
                    ImageRow::Unreadable(format!("image of {length} bytes is out of bounds"))
                }
            };
            let row = RegisteredRow {
                seq,
                name: OsString::from(name),
                digest,
                entries,
                form,
                image,
            };
            let checked = row.load(cas, &packs_directory, fresh).and_then(|pack| {
                check_registration(&pack, &row.name, &row.digest, row.entries).map(|()| pack)
            });
            let entries = row.entries;
            registered_rows.push(row);
            match checked {
                Ok(pack) => packs.push(RegisteredPack {
                    seq,
                    entries: entries as u64,
                    pack,
                }),
                Err(error) => damaged.push((seq, error)),
            }
        }
        drop(read_image);
        drop(statement);
        let mut statement = connection
            .prepare(
                "SELECT object_id, object_kind, byte_length, file_id, file_byte_length \
                 FROM loose_objects",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            })
            .map_err(sql_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_error)?;
        let mut loose = BTreeMap::new();
        let mut loose_by_file: BTreeMap<[u8; 32], Vec<([u8; 32], u64)>> = BTreeMap::new();
        let invalid = || pack2::pack2_corruption(&cas.objects_dir, "invalid loose_objects row");
        for (id, kind, byte_length, file_id, file_length) in rows {
            let id: [u8; 32] = id.try_into().map_err(|_| invalid())?;
            let kind = u8::try_from(kind).map_err(|_| invalid())?;
            let byte_length = u64::try_from(byte_length).map_err(|_| invalid())?;
            match (kind, file_id, file_length) {
                (1, None, None) => {}
                // Format 8 registers loose objects of every kind.
                (3..=9, None, None) if cas.bitmap_admissions => {}
                (2, Some(file_id), Some(file_length)) => {
                    let file_id: [u8; 32] = file_id.try_into().map_err(|_| invalid())?;
                    let file_length = u64::try_from(file_length).map_err(|_| invalid())?;
                    loose_by_file
                        .entry(file_id)
                        .or_default()
                        .push((id, file_length));
                }
                _ => return Err(invalid()),
            }
            loose.insert(id, LooseEntry { kind, byte_length });
        }
        let damaged_filters = damaged_filters(connection, &damaged, &registered_rows);
        Ok(Self {
            packs,
            damaged,
            damaged_filters,
            fresh,
            rows: registered_rows,
            loose,
            loose_by_file,
            admissions: Mutex::new(HashMap::new()),
            recent: Mutex::new(RecentBlocks::default()),
            open_packs: Mutex::new(HashMap::new()),
            holds: std::sync::atomic::AtomicUsize::new(0),
        })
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
    ) -> Option<(u64, CanonicalObject)> {
        let _span = crate::perf::span("cas.read_recent");
        let raw = pack2::raw_digest(id).ok()?;
        let code = pack2::kind_code(id.kind());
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
            let body =
                pack2::record_body(&block, location, kind, loaded.index.version, &loaded.path)
                    .ok()?;
            let object =
                validate_pack_record(loaded.index.version, id, body, cas.whole_files).ok()?;
            crate::perf::count("cas.read_recent_hit", 1);
            return Some((u64::from(location.length), object));
        }
        None
    }

    /// The first unreadable registered pack, if any.
    pub(crate) fn damage(&self) -> Option<&CasError> {
        self.damaged.first().map(|(_, error)| error)
    }

    /// `Ok(value)` when the catalog answers exactly about `keys` (the
    /// keys the question asks): every unreadable registered pack's keys row
    /// excludes them all (council s17, B1b). Otherwise a negative or
    /// complete answer is refused with that pack's error: never absent,
    /// never present.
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

    /// `complete`, or for a `positive` question (a writer's: council s17,
    /// B1a) the answer of the readable packs alone: what they prove, where
    /// "not found" means "not proven", never "absent". A writer then keeps
    /// or writes its own copy, and a closure only they could prove fails.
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
        let digest = pack2::raw_digest(id)?;
        let code = pack2::kind_code(id.kind());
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

    /// The history record of `code` and `key` with its sequence, from the
    /// packs before `horizon` (all of them without one). Complete (council
    /// s27): an unreadable pack that may hold it, a damaged block, or two
    /// registered copies that differ is an error, never an answer.
    pub(crate) fn history_record(
        &self,
        cas: &NativeCas,
        code: u8,
        key: &[u8; 32],
        horizon: Option<&DurableHorizon>,
    ) -> CasResult<Option<(Vec<u8>, u64)>> {
        let mut found: Option<(Vec<u8>, u64)> = None;
        for (position, registered) in self.packs.iter().enumerate() {
            if horizon
                .and_then(|horizon| horizon.pack_seq)
                .is_some_and(|seq| registered.seq >= seq)
            {
                continue;
            }
            let index = &registered.pack.index;
            let Some(ordinal) = index.find(code, key) else {
                continue;
            };
            let vanished = || pack2::pack2_corruption(&self_path(), "history record vanished");
            let entry = index.history_entry(ordinal).ok_or_else(vanished)?;
            let sequence = entry.sequence;
            let (_, _, location) = index.explicit(ordinal).ok_or_else(vanished)?;
            let body = self.history_body(cas, position, code, location)?;
            match &found {
                None => found = Some((body, sequence)),
                Some((other, other_sequence)) => {
                    if *other != body || *other_sequence != sequence {
                        return Err(pack2::pack2_corruption(
                            &self_path(),
                            "two registered copies of a history record differ",
                        ));
                    }
                }
            }
        }
        // Complete whether or not a readable copy was found: an unreadable
        // pack that may hold the key could hold other bytes (council s28).
        self.complete(|| Ok(vec![super::keys::explicit_key(code, key)]), ())?;
        Ok(found)
    }

    /// The history records of `code` in `space`, in sequence order (equal
    /// copies once), from the packs before `horizon`. Complete: an
    /// unreadable pack that may hold history of `space` is an error.
    pub(crate) fn history_in_space(
        &self,
        cas: &NativeCas,
        code: u8,
        space: &str,
        horizon: Option<&DurableHorizon>,
        bounds: HistoryBounds,
    ) -> CasResult<Option<SpaceHistory>> {
        self.complete(|| Ok(vec![super::keys::space_history_key(space)]), ())?;
        // The section and the locations bound what is read before any body
        // is (council s28): records at or below the watermark, their count
        // and stored lengths.
        let mut wanted: Vec<(usize, u64, Location)> = Vec::new();
        let mut bytes = 0_u64;
        for (position, registered) in self.packs.iter().enumerate() {
            if horizon
                .and_then(|horizon| horizon.pack_seq)
                .is_some_and(|seq| registered.seq >= seq)
            {
                continue;
            }
            let index = &registered.pack.index;
            let Ok(table) = index
                .spaces
                .binary_search_by(|name| name.as_str().cmp(space))
            else {
                continue;
            };
            for entry in &index.history {
                if entry.space != Some(table as u32)
                    || bounds
                        .watermark
                        .is_some_and(|watermark| entry.sequence > watermark)
                {
                    continue;
                }
                let Some((kind, _, location)) = index.explicit(entry.ordinal as usize) else {
                    continue;
                };
                if kind != code {
                    continue;
                }
                bytes = bytes.saturating_add(u64::from(location.length));
                wanted.push((position, entry.sequence, location));
                if wanted.len() > bounds.max_records || bytes > bounds.max_bytes {
                    return Ok(None);
                }
            }
        }
        let mut records: BTreeMap<u64, ([u8; 32], Vec<u8>)> = BTreeMap::new();
        let mut sequences_of: HashMap<[u8; 32], u64> = HashMap::new();
        let mut decoded = 0_u64;
        for (position, registered) in self.packs.iter().enumerate() {
            if !wanted.iter().any(|(pack, _, _)| *pack == position) {
                continue;
            }
            if horizon
                .and_then(|horizon| horizon.pack_seq)
                .is_some_and(|seq| registered.seq >= seq)
            {
                continue;
            }
            let index = &registered.pack.index;
            let Ok(table) = index
                .spaces
                .binary_search_by(|name| name.as_str().cmp(space))
            else {
                continue;
            };
            for entry in &index.history {
                if entry.space != Some(table as u32)
                    || bounds
                        .watermark
                        .is_some_and(|watermark| entry.sequence > watermark)
                {
                    continue;
                }
                let vanished = || pack2::pack2_corruption(&self_path(), "history record vanished");
                let (kind, key, location) = index
                    .explicit(entry.ordinal as usize)
                    .ok_or_else(vanished)?;
                if kind != code {
                    continue;
                }
                // The canonical bytes it will hold are bounded before the
                // record is decoded (council s33).
                let raw = self.history_raw_body(cas, position, code, location)?;
                let expanded = if pack2::binary_trees(index.version) {
                    binary_expanded_len(code, None, &raw).ok_or_else(|| {
                        pack2::pack2_corruption(
                            &registered.pack.path,
                            "binary history record does not walk",
                        )
                    })?
                } else {
                    raw.len() as u64
                };
                decoded = decoded.saturating_add(expanded);
                if decoded > bounds.max_bytes {
                    return Ok(None);
                }
                let body = history_canonical(index.version, code, &raw, &registered.pack.path)?;
                if let Some(other) = sequences_of.insert(*key, entry.sequence) {
                    if other != entry.sequence {
                        return Err(pack2::pack2_corruption(
                            &self_path(),
                            "a history record is registered at two sequences",
                        ));
                    }
                }
                match records.get(&entry.sequence) {
                    None => {
                        records.insert(entry.sequence, (*key, body));
                    }
                    Some((other_key, other)) if other_key == key && *other == body => {}
                    Some(_) => {
                        return Err(pack2::pack2_corruption(
                            &self_path(),
                            "two history records share a sequence",
                        ));
                    }
                }
            }
        }
        Ok(Some(
            records
                .into_iter()
                .map(|(sequence, (key, body))| (sequence, key, body))
                .collect(),
        ))
    }

    /// Every history record of the readable packs, streamed: each read is
    /// authorized first (`HistoryStep::Authorize`); `false` stops the visit
    /// and returns `false` (fsck's budgets, council s28). A second
    /// registered copy of a key is reported, never read.
    pub(crate) fn visit_history(
        &self,
        cas: &NativeCas,
        mut visit: impl FnMut(HistoryStep) -> bool,
    ) -> bool {
        let mut seen: HashSet<(u8, [u8; 32])> = HashSet::new();
        for (position, registered) in self.packs.iter().enumerate() {
            let index = &registered.pack.index;
            for entry in &index.history {
                let Some((code, key, location)) = index.explicit(entry.ordinal as usize) else {
                    continue;
                };
                if !seen.insert((code, *key)) {
                    visit(HistoryStep::Duplicate { code, key: *key });
                    continue;
                }
                if !visit(HistoryStep::Authorize(u64::from(location.length))) {
                    return false;
                }
                // The canonical form is larger: authorized before it is
                // built (council s32: budgets charge expanded sizes).
                let raw = self.history_raw_body(cas, position, code, location);
                if let Ok(raw) = &raw {
                    let extra = pack2::binary_trees(index.version)
                        .then(|| binary_expanded_len(code, None, raw))
                        .flatten()
                        .map_or(0, |expanded| expanded.saturating_sub(raw.len() as u64));
                    if extra > 0 && !visit(HistoryStep::Expand(extra)) {
                        return false;
                    }
                }
                let body = raw.and_then(|raw| {
                    history_canonical(index.version, code, &raw, &registered.pack.path)
                });
                match body {
                    Ok(body) => {
                        visit(HistoryStep::Record((
                            code,
                            *key,
                            entry.sequence,
                            index.space_of(entry).map(str::to_owned),
                            body,
                        )));
                    }
                    Err(error) => {
                        visit(HistoryStep::Unreadable {
                            code,
                            key: *key,
                            sequence: entry.sequence,
                            error,
                        });
                    }
                }
            }
        }
        true
    }

    /// The highest history sequence of the readable packs (0: none).
    pub(crate) fn max_history_sequence(&self) -> u64 {
        self.packs
            .iter()
            .flat_map(|registered| registered.pack.index.history.iter())
            .map(|entry| entry.sequence)
            .max()
            .unwrap_or(0)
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
    /// canonical length, except a packs-v4 binary body (a Tree, Step, View
    /// or history record), which expands when decoded (`expanded_length`).
    pub(crate) fn stored_length(&self, id: &StoreObjectId) -> CasResult<Option<u64>> {
        let Some(placement) = self.placements(id)?.into_iter().next() else {
            return self.complete(|| object_keys(id), None);
        };
        self.placement_length(id, placement).map(Some)
    }

    /// What reading `id` may cost: the sum, over the copies that can be
    /// sized, of each one's decoded size (a binary record's exact
    /// expansion, else its stored length). A read decodes copies in order until one
    /// is `id`, so a copy that decodes as another Tree is paid for as well
    /// as the sound one after it (council s32 r2 and r3: budgets charge
    /// expanded sizes, and sizing follows the read's fallback). An error
    /// only when no copy can be sized.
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
                    if pack2::record_codec(loaded.index.version, code) == pack2::CODEC_BINARY {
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
                .get(&pack2::raw_digest(id)?)
                .map(|entry| entry.byte_length)
                .ok_or_else(|| corruption(id, "loose object vanished"))?,
        })
    }

    /// The stored bytes of a pack placement (an explicit record or the chunk
    /// a file record stands for), unverified; `None` for other placements.
    fn stored_bytes(&self, cas: &NativeCas, placement: Placement) -> CasResult<Option<Vec<u8>>> {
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

    fn read_placement(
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
                validate_pack_record(
                    loaded.index.version,
                    id,
                    &self.body(cas, pack, kind, location)?,
                    cas.whole_files,
                )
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
                    .get(&pack2::raw_digest(id)?)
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
                return cas.stream_loose_chunk(chunk_id, &id, consume);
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
                        pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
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
        // A File's length is set by its id: one a readable pack records is
        // the answer whatever an unreadable one holds (council s17, B1a).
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
            FileManifestId::parse(pack2::digest_text(digest))
                .map_err(|error| pack2::pack2_corruption(path, error.to_string()))
        };
        for (pack, registered) in self.packs.iter().enumerate() {
            let loaded = &registered.pack;
            for entry in loaded.index.fileid_manifests(&raw) {
                let ordinal = loaded
                    .index
                    .manifest_ordinal(entry.manifest)
                    .ok_or_else(|| {
                        pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                let (_, digest, _) = loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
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
        let registered = self.packs.get(pack).ok_or_else(|| {
            pack2::pack2_corruption(&self_path(), "file record of an unknown pack")
        })?;
        if file >= registered.pack.index.files.len() {
            return Err(pack2::pack2_corruption(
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

    /// Every registered pack record that is not content (Trees, Steps,
    /// Views, ...): format 8's audit reads them where formats 6 and 7 read
    /// `objects` rows. Loose objects of every kind are in `content_objects`.
    pub(crate) fn history_objects(&self) -> (Vec<StoreObjectId>, Vec<CasError>) {
        let mut ids = Vec::new();
        let mut errors = Vec::new();
        for registered in &self.packs {
            let index = &registered.pack.index;
            for ordinal in 0..index.explicit_count() {
                let Some((code, digest, _)) = index.explicit(ordinal) else {
                    continue;
                };
                match pack2::kind_of_code(code) {
                    Some(kind) if !super::is_content(kind) => {
                        match pack2::object_id_of(kind, digest) {
                            Ok(id) => ids.push(id),
                            Err(error) => errors.push(error),
                        }
                    }
                    Some(_) => {}
                    // History records (packs v4) are read by `all_history`.
                    None if pack2::is_history_code(code) => {}
                    None => errors.push(pack2::pack2_corruption(&self_path(), "pack record kind")),
                }
            }
        }
        (ids, errors)
    }

    /// Every registered content object: explicit content records, the chunk
    /// and the manifest each file record stands for, and loose objects (of
    /// every kind in format 8). Records whose identity cannot be rebuilt are
    /// returned as errors.
    pub(crate) fn content_objects(&self) -> (Vec<StoreObjectId>, Vec<CasError>) {
        let mut ids = Vec::new();
        let mut errors = Vec::new();
        for registered in &self.packs {
            let loaded = &registered.pack;
            for kind in [StoreObjectKind::ChunkRaw, StoreObjectKind::FileManifest] {
                for ordinal in loaded.index.kind_range(pack2::kind_code(kind)) {
                    if let Some((_, digest, _)) = loaded.index.explicit(ordinal) {
                        match pack2::object_id_of(kind, digest) {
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
                    .and_then(|digest| pack2::object_id_of(StoreObjectKind::FileManifest, &digest))
                {
                    Ok(id) => ids.push(id),
                    Err(error) => errors.push(error),
                }
            }
        }
        for (digest, entry) in &self.loose {
            match pack2::kind_of_code(entry.kind)
                .ok_or_else(|| pack2::pack2_corruption(&self_path(), "loose object kind"))
                .and_then(|kind| pack2::object_id_of(kind, digest))
            {
                Ok(id) => ids.push(id),
                Err(error) => errors.push(error),
            }
        }
        (ids, errors)
    }

    /// Logical admission ordinals of `id`'s pack copies: (pack_seq, ordinal).
    /// `loose` tells whether a registered loose copy exists.
    pub(crate) fn logical_ordinals(
        &self,
        id: &StoreObjectId,
    ) -> CasResult<(Vec<(i64, u64)>, bool)> {
        let mut ordinals = Vec::new();
        let mut loose = false;
        for placement in self.placements(id)? {
            match self.logical(placement) {
                Some(ordinal) => ordinals.push(ordinal),
                None => loose = true,
            }
        }
        Ok((ordinals, loose))
    }

    fn logical(&self, placement: Placement) -> Option<(i64, u64)> {
        let (pack, ordinal) = match placement {
            Placement::Record { pack, ordinal } => (pack, ordinal as u64),
            Placement::Chunk { pack, file } => {
                (pack, self.packs[pack].pack.index.chunk_alias_ordinal(file))
            }
            Placement::Manifest { pack, file } => (
                pack,
                self.packs[pack].pack.index.manifest_alias_ordinal(file),
            ),
            Placement::Loose => return None,
        };
        Some((self.packs[pack].seq, ordinal))
    }

    /// Every admission of an object that is not content (Trees, Steps,
    /// Views, ...), from the bitmaps and loose admissions: what format 8
    /// keeps instead of `space_object_admissions` (fsck rebuilds that table
    /// from it). Bits of a pack this catalog cannot read are left out (the
    /// catalog reports the pack).
    /// Rows are streamed and charged to `work` as they are read (a bitmap
    /// row one unit and one per 8 of its bytes, a loose row one unit), and
    /// at most `limit` + 1 admissions are kept: `None` once `work` is spent
    /// (council s26 r2, r3).
    pub(crate) fn non_content_admissions(
        &self,
        connection: &Connection,
        limit: usize,
        work: &mut u64,
        history_bits: &mut Vec<(String, i64)>,
    ) -> CasResult<Option<Vec<(String, StoreObjectId)>>> {
        fn spend(work: &mut u64, units: u64) -> bool {
            match work.checked_sub(units) {
                Some(left) => {
                    *work = left;
                    true
                }
                None => {
                    *work = 0;
                    false
                }
            }
        }
        let mut admitted = Vec::new();
        let mut statement = connection
            .prepare("SELECT space_id, pack_seq, bitmap FROM space_pack_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            let bytes = row.get_ref(2).map_err(sql_error)?.as_bytes().map_err(|_| {
                pack2::pack2_corruption(&self_path(), "admission bitmap is not a blob")
            })?;
            if !spend(work, 1 + (bytes.len() as u64).div_ceil(8)) {
                return Ok(None);
            }
            let seq: i64 = row.get(1).map_err(sql_error)?;
            let Some(registered) = self.packs.iter().find(|pack| pack.seq == seq) else {
                continue;
            };
            let space: String = row.get(0).map_err(sql_error)?;
            let index = &registered.pack.index;
            for (position, byte) in bytes.iter().enumerate() {
                if *byte == 0 {
                    continue;
                }
                for shift in 0..8 {
                    if byte & (1 << shift) == 0 {
                        continue;
                    }
                    let ordinal = position * 8 + shift;
                    if ordinal >= index.explicit_count() {
                        break;
                    }
                    let Some((code, digest, _)) = index.explicit(ordinal) else {
                        continue;
                    };
                    // History records are never admitted (council s27).
                    if pack2::is_history_code(code) {
                        history_bits.push((space.clone(), seq));
                        continue;
                    }
                    let Some(kind) = pack2::kind_of_code(code) else {
                        continue;
                    };
                    if super::is_content(kind) {
                        continue;
                    }
                    admitted.push((space.clone(), pack2::object_id_of(kind, digest)?));
                    if admitted.len() > limit {
                        return Ok(Some(admitted));
                    }
                }
            }
        }
        drop(rows);
        let mut statement = connection
            .prepare("SELECT space_id, object_id FROM space_loose_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            if !spend(work, 1) {
                return Ok(None);
            }
            let digest: Vec<u8> = row.get(1).map_err(sql_error)?;
            let Ok(digest) = <[u8; 32]>::try_from(digest) else {
                continue;
            };
            let Some(kind) = self
                .loose
                .get(&digest)
                .and_then(|entry| pack2::kind_of_code(entry.kind))
            else {
                continue;
            };
            if super::is_content(kind) {
                continue;
            }
            let space: String = row.get(0).map_err(sql_error)?;
            admitted.push((space, pack2::object_id_of(kind, &digest)?));
            if admitted.len() > limit {
                return Ok(Some(admitted));
            }
        }
        Ok(Some(admitted))
    }

    /// Content admissions of `space` in this snapshot, read once.
    pub(crate) fn space_admissions(
        &self,
        connection: &Connection,
        space: &str,
    ) -> CasResult<Arc<SpaceAdmissions>> {
        if let Some(found) = self
            .admissions
            .lock()
            .ok()
            .and_then(|cache| cache.get(space).cloned())
        {
            return Ok(found);
        }
        let mut admissions = SpaceAdmissions::default();
        let mut statement = connection
            .prepare_cached(
                "SELECT pack_seq, bitmap FROM space_pack_admissions WHERE space_id = ?1",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map([space], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(sql_error)?;
        for row in rows {
            let (seq, bitmap) = row.map_err(sql_error)?;
            if let Some(registered) = self.packs.iter().find(|pack| pack.seq == seq) {
                check_bitmap(&bitmap, registered.entries)
                    .map_err(|reason| pack2::pack2_corruption(&registered.pack.path, reason))?;
            } else if !self.damaged.iter().any(|(damaged, _)| *damaged == seq) {
                return Err(pack2::pack2_corruption(
                    &self_path(),
                    "an admission bitmap names an unregistered pack",
                ));
            }
            admissions.bitmaps.insert(seq, bitmap);
        }
        drop(statement);
        let mut statement = connection
            .prepare_cached("SELECT object_id FROM space_loose_admissions WHERE space_id = ?1")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([space], |row| row.get::<_, Vec<u8>>(0))
            .map_err(sql_error)?;
        for row in rows {
            let id: [u8; 32] = row
                .map_err(sql_error)?
                .try_into()
                .map_err(|_| pack2::pack2_corruption(&self_path(), "invalid loose admission"))?;
            admissions.loose.insert(id);
        }
        let admissions = Arc::new(admissions);
        if let Ok(mut cache) = self.admissions.lock() {
            cache.insert(space.to_owned(), Arc::clone(&admissions));
        }
        Ok(admissions)
    }

    pub(crate) fn placement_admitted(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
        placement: Placement,
    ) -> CasResult<bool> {
        Ok(match self.logical(placement) {
            Some((seq, ordinal)) => admissions
                .bitmaps
                .get(&seq)
                .is_some_and(|bitmap| bit(bitmap, ordinal)),
            None => admissions.loose.contains(&pack2::raw_digest(id)?),
        })
    }

    /// Whether some registered manifest of `file_id` is admitted to the
    /// Space whose admissions these are, decided from its placements' bits
    /// alone: no manifest id is built (council s13 Q2). Every copy of a
    /// manifest is reachable from its FileId (FileId sections, file records,
    /// loose manifests). Positive answers only: `false` also when the File
    /// has more placements than `max_manifests` (the exact path then
    /// reports it); a damaged catalog answers false itself (the exact path then
    /// reports it, council s14 r1).
    ///
    /// A file record's manifest bit is never set unless its alias rebuilt
    /// to that manifest's id: admission sets it only through `placements`
    /// (rebuilt digest compared), consolidation remaps it by identity and
    /// reads it back, and the pack is immutable under its registered digest.
    /// So the bit alone proves what the rebuilt alias would (council s14
    /// r1: the rebuild, the cost removed here, is what fsck still checks).
    pub(crate) fn file_manifest_admitted(
        &self,
        admissions: &SpaceAdmissions,
        file_id: &FileId,
        max_manifests: usize,
    ) -> CasResult<bool> {
        // An unreadable pack that may hold a manifest of the File leaves its
        // manifests unknown: the exact path reports it (council s14 r2).
        // One whose keys exclude the File changes nothing (council s17,
        // B1b).
        if self.unknown_to(|| Ok(file_keys(file_id)))?.is_some() {
            return Ok(false);
        }
        // With a pack unreadable, an explicit manifest's bit proves it was
        // admitted, not that its chunks are still readable (they may have
        // been in that pack): only a file record, whose chunk is in its own
        // readable pack, proves the File closed (council s18 r1).
        let explicit_counts = self.damaged.is_empty();
        let raw = file_id.digest_bytes();
        let set = |placement: Placement| {
            self.logical(placement).is_some_and(|(seq, ordinal)| {
                admissions
                    .bitmaps
                    .get(&seq)
                    .is_some_and(|bitmap| bit(bitmap, ordinal))
            })
        };
        let mut placements = 0_usize;
        let mut admitted = false;
        for (pack, registered) in self.packs.iter().enumerate() {
            let loaded = &registered.pack;
            for entry in loaded.index.fileid_manifests(&raw) {
                let ordinal = loaded
                    .index
                    .manifest_ordinal(entry.manifest)
                    .ok_or_else(|| {
                        pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack2::pack2_corruption(&loaded.path, "FileId entry names no manifest")
                })?;
                placements += 1;
                admitted |= explicit_counts && set(Placement::Record { pack, ordinal });
            }
            if let Some(file) = loaded.index.find_file(&raw) {
                placements += 1;
                admitted |= set(Placement::Manifest { pack, file });
            }
        }
        for (digest, _) in self.loose_by_file.get(&raw).into_iter().flatten() {
            placements += 1;
            admitted |= explicit_counts && admissions.loose.contains(digest);
        }
        Ok(admitted && placements <= max_manifests)
    }

    /// Whether some registered copy of `id` is admitted to the Space whose
    /// admissions these are.
    pub(crate) fn admitted(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
    ) -> CasResult<bool> {
        self.admitted_with(admissions, id, false)
    }

    /// `admitted`, `positive` as in `settle`: a bit of a readable pack.
    pub(crate) fn admitted_with(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
        positive: bool,
    ) -> CasResult<bool> {
        for placement in self.placements(id)? {
            if self.placement_admitted(admissions, id, placement)? {
                return Ok(true);
            }
        }
        self.settle(positive, || object_keys(id), false)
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

fn self_path() -> PathBuf {
    PathBuf::from("metadata/layrs.sqlite3")
}

/// A bitmap of a pack with `entries` logical objects: exactly
/// `ceil(entries / 8)` bytes and no bit at or past `entries`.
pub(crate) fn check_bitmap(bitmap: &[u8], entries: u64) -> Result<(), &'static str> {
    if bitmap.len() as u64 != entries.div_ceil(8) {
        return Err("admission bitmap length differs from the pack's entries");
    }
    if entries % 8 != 0 {
        let last = bitmap[bitmap.len() - 1];
        if last >> (entries % 8) != 0 {
            return Err("admission bitmap sets a bit past the pack's entries");
        }
    }
    Ok(())
}

pub(crate) fn bit(bitmap: &[u8], ordinal: u64) -> bool {
    bitmap
        .get((ordinal / 8) as usize)
        .is_some_and(|byte| byte & (1 << (ordinal % 8)) != 0)
}

pub(crate) fn set_bit(bitmap: &mut [u8], ordinal: u64) {
    if let Some(byte) = bitmap.get_mut((ordinal / 8) as usize) {
        *byte |= 1 << (ordinal % 8);
    }
}

/// A File the batch stores as one file record: a single-chunk manifest whose
/// chunk and manifest are both new in the batch (phase 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedFile {
    identity: FileIdentity,
    byte_length: u64,
}

/// Which new chunks become file records and which new manifests they cover.
#[derive(Debug, Default)]
pub(crate) struct FileRecordPlan {
    by_chunk: HashMap<[u8; 32], PlannedFile>,
    covered_manifests: HashSet<[u8; 32]>,
}

impl FileRecordPlan {
    /// Plans a file record for each single-chunk manifest of a recipe file
    /// records carry whose chunk is supplied by the batch, when neither is
    /// already registered in `catalog`. One record per chunk (and so per
    /// File); other manifests of the same File stay explicit.
    pub(crate) fn new<'m>(
        catalog: &RegisteredCatalog,
        manifests: impl IntoIterator<Item = &'m FileManifest>,
        supplied_chunks: &HashSet<ChunkId>,
        whole_files: &HashSet<[u8; 32]>,
    ) -> CasResult<Self> {
        let mut plan = Self::default();
        // Whole manifests first: their chunk can only be a file record, and
        // a batch keeps one record per FileId (council s13 Q5).
        let mut manifests: Vec<&FileManifest> = manifests.into_iter().collect();
        manifests.sort_by_key(|manifest| !manifest.chunks_are_whole());
        let mut planned_files: HashSet<[u8; 32]> = HashSet::new();
        for manifest in manifests {
            let Some(recipe) = Recipe::of(manifest) else {
                continue;
            };
            let file = manifest.file_id().digest_bytes();
            // A File whose whole chunk the batch supplies keeps its v1 form
            // explicit: its file record is the whole one.
            if planned_files.contains(&file)
                || (!manifest.chunks_are_whole() && whole_files.contains(&file))
            {
                continue;
            }
            let chunk = &manifest.chunks()[0];
            if !supplied_chunks.contains(chunk.chunk_id()) {
                continue;
            }
            let chunk_object = StoreObjectId::ChunkRaw(chunk.chunk_id().clone());
            let manifest_object = StoreObjectId::FileManifest(manifest.id().clone());
            let chunk_raw = pack2::raw_digest(&chunk_object)?;
            if plan.by_chunk.contains_key(&chunk_raw)
                || !catalog.placements(&chunk_object)?.is_empty()
                || !catalog.placements(&manifest_object)?.is_empty()
            {
                continue;
            }
            let file_raw = pack2::hex_digest(
                manifest
                    .file_id()
                    .as_str()
                    .strip_prefix("blake3:")
                    .unwrap_or_default(),
            )
            .ok_or_else(|| CasError::InvalidObjectId {
                kind: StoreObjectKind::FileManifest,
                id: manifest.file_id().to_string(),
            })?;
            let manifest_raw = pack2::raw_digest(&manifest_object)?;
            planned_files.insert(file_raw);
            plan.covered_manifests.insert(manifest_raw);
            plan.by_chunk.insert(
                chunk_raw,
                PlannedFile {
                    identity: FileIdentity {
                        file_id: file_raw,
                        chunk_id: chunk_raw,
                        recipe,
                        manifest_id: manifest_raw,
                    },
                    byte_length: manifest.byte_length(),
                },
            );
        }
        Ok(plan)
    }
}

/// A pack's registration: name, metadata digest, logical entries.
type PackRegistration = (OsString, [u8; 32], u64);

/// Where a pack being written goes: memory while it may still be registered
/// inline (council s7 Q1), else its staging file.
enum PackSink {
    Memory(Vec<u8>),
    File {
        file: PinnedFile,
        /// A staging pack's shared staging lease; none for a maintenance
        /// pack built in the packs directory.
        _lease: Option<StagingLease>,
    },
}

impl io::Write for PackSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self {
            Self::Memory(image) => {
                image.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            Self::File { file, .. } => file.file_mut().write(bytes),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Memory(_) => Ok(()),
            Self::File { file, .. } => file.file_mut().flush(),
        }
    }
}

/// The pack v2 being written by one `put_ordered` batch or consolidation.
struct OpenPack {
    sink: PackSink,
    path: PathBuf,
    builder: Pack2Builder,
    published: bool,
    /// The largest image registered inline (0: a file from the start).
    inline_limit: usize,
}

impl OpenPack {
    fn file(&self) -> CasResult<&PinnedFile> {
        match &self.sink {
            PackSink::File { file, .. } => Ok(file),
            PackSink::Memory(_) => Err(io_error(
                "write CAS pack",
                &self.path,
                io::Error::other("pack is in memory"),
            )),
        }
    }
}

impl Drop for OpenPack {
    fn drop(&mut self) {
        // An unpublished staging pack is never referenced. After a Windows
        // rename the handle names the published pack: never unlink it.
        #[cfg(windows)]
        if self.published {
            return;
        }
        if let PackSink::File { file, .. } = &self.sink {
            let _ = file.unlink();
        }
    }
}

/// The largest image `cas_pack_inline` accepts (its CHECK).
const MAX_INLINE_IMAGE_BYTES: usize = 1024 * 1024;

/// Bytes up to which a batch's pack is kept in memory and registered
/// inline, by default: `LAYRS_CAS_INLINE_MAX` (bytes; 0 never inlines; at
/// most `MAX_INLINE_IMAGE_BYTES`), else 256 KiB (council s13 Q1: a step
/// that rewrites a few large directories stays one database write, and a
/// fresh pack file costs its first open on a machine with real-time
/// antivirus scanning).
fn default_inline_pack_limit() -> usize {
    static FROM_ENV: OnceLock<usize> = OnceLock::new();
    *FROM_ENV.get_or_init(|| {
        std::env::var("LAYRS_CAS_INLINE_MAX")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(256 * 1024)
            .min(MAX_INLINE_IMAGE_BYTES)
    })
}

/// Test support: per Store root, the inline limits tests force. Consulted
/// only once one was set.
fn inline_limit_overrides() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static OVERRIDES: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    OVERRIDES.get_or_init(Default::default)
}

static INLINE_LIMIT_FORCED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test support: per Store root, the in-batch consolidation budget tests
/// force (on disk and decompressed). Consulted only once one was set.
fn budget_overrides() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static OVERRIDES: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    OVERRIDES.get_or_init(Default::default)
}

static BUDGET_FORCED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Test support: forces the in-batch consolidation budget of the Store at
/// `root` in this process to `bytes` (on disk and decompressed), so packs
/// past it wait for maintenance; `None` restores the default.
#[cfg(any(test, feature = "test-support"))]
pub fn set_consolidation_budget(root: &Path, bytes: Option<u64>) {
    BUDGET_FORCED.store(true, std::sync::atomic::Ordering::Release);
    if let Ok(mut overrides) = budget_overrides().lock() {
        match bytes {
            Some(bytes) => {
                overrides.insert(root.to_path_buf(), bytes);
            }
            None => {
                overrides.remove(root);
            }
        }
    }
}

/// Test support: per Store root, the largest candidate total copied
/// clustered that tests force. Consulted only once one was set.
fn cluster_max_overrides() -> &'static Mutex<HashMap<PathBuf, u64>> {
    static OVERRIDES: OnceLock<Mutex<HashMap<PathBuf, u64>>> = OnceLock::new();
    OVERRIDES.get_or_init(Default::default)
}

static CLUSTER_MAX_FORCED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test support: forces the largest raw total of candidates the Store at
/// `root` copies clustered (`Some(0)`: always the plain copy, as past
/// `CLUSTER_MAX_RAW`); `None` restores the default.
#[cfg(any(test, feature = "test-support"))]
pub fn set_cluster_max_raw(root: &Path, bytes: Option<u64>) {
    CLUSTER_MAX_FORCED.store(true, std::sync::atomic::Ordering::Release);
    if let Ok(mut overrides) = cluster_max_overrides().lock() {
        match bytes {
            Some(bytes) => {
                overrides.insert(root.to_path_buf(), bytes);
            }
            None => {
                overrides.remove(root);
            }
        }
    }
}

impl NativeCas {
    /// The packs of `catalog` an explicit maintenance pass consolidates
    /// into one (`RegisteredCatalog::whole_candidates`, within the
    /// clustering bound): format 8 only, else empty.
    pub(crate) fn whole_maintenance_candidates(
        &self,
        catalog: &RegisteredCatalog,
        excluded: &[usize],
    ) -> Vec<usize> {
        if !self.bitmap_admissions() {
            return Vec::new();
        }
        catalog.whole_candidates(excluded, self.cluster_max_raw())
    }

    /// `CLUSTER_MAX_RAW`, unless a test forced another bound.
    fn cluster_max_raw(&self) -> u64 {
        if CLUSTER_MAX_FORCED.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(bytes) = cluster_max_overrides()
                .lock()
                .ok()
                .and_then(|overrides| overrides.get(&self.root).copied())
            {
                return bytes;
            }
        }
        CLUSTER_MAX_RAW
    }

    /// This Store's in-batch consolidation budget (`Budget::IN_BATCH`,
    /// unless a test forced one).
    pub(crate) fn consolidation_budget(&self) -> Budget {
        if BUDGET_FORCED.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(bytes) = budget_overrides()
                .lock()
                .ok()
                .and_then(|overrides| overrides.get(&self.root).copied())
            {
                return Budget {
                    bytes,
                    raw: bytes,
                    records: u64::MAX,
                };
            }
        }
        Budget::IN_BATCH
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

/// Test support: forces the inline pack limit of the Store at `root` in
/// this process (`None` restores the default).
#[cfg(any(test, feature = "test-support"))]
pub fn set_inline_pack_limit(root: &Path, limit: Option<usize>) {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    if let Ok(mut overrides) = inline_limit_overrides().lock() {
        match limit {
            Some(limit) => {
                overrides.insert(root, limit);
            }
            None => {
                overrides.remove(&root);
            }
        }
        INLINE_LIMIT_FORCED.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static BLOCKS_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test support: pack blocks the catalogs of this thread read and
/// decompressed (a block served from a catalog's recent blocks is not
/// counted), and those a keys row's rebuild read, since the thread started.
#[cfg(any(test, feature = "test-support"))]
pub fn blocks_read_on_this_thread() -> usize {
    BLOCKS_READ.with(std::cell::Cell::get)
}

/// A loose content object a batch installed: SQLite registers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LooseInstall {
    pub(crate) object_id: StoreObjectId,
    pub(crate) byte_length: u64,
    /// For a manifest: its FileId and file length.
    pub(crate) file: Option<(FileId, u64)>,
}

/// What a format 6 batch published, for its SQLite registration.
#[derive(Debug, Default)]
pub(crate) struct CompactPublication {
    /// The batch's pack: name, metadata digest, logical entries.
    pub(crate) pack: Option<(OsString, [u8; 32], u64)>,
    /// Its image when it is registered inline (council s7 Q1).
    pub(crate) inline: Option<Vec<u8>>,
    /// Its sizes, as the consolidation budgets count them.
    pub(crate) stats: Option<PackStats>,
    /// Its keys row (council s17, B1b).
    pub(crate) keys: Option<super::keys::PackKeys>,
    pub(crate) loose: Vec<LooseInstall>,
    /// Format 8: the history clock's move, (from, to), registered with the
    /// pack (council s27).
    pub(crate) history_clock: Option<(u64, u64)>,
}

/// A Space's history records in sequence order: (sequence, key, body).
pub(crate) type SpaceHistory = Vec<(u64, [u8; 32], Vec<u8>)>;

/// A registered history record: (code, key, sequence, Space, body).
pub(crate) type HistoryCopy = (u8, [u8; 32], u64, Option<String>, Vec<u8>);

/// A history record's typed form, checked: its bytes canonical, its id the
/// one `key` names, its Space the one its section entry names.
pub(crate) fn decode_history_record(
    code: u8,
    key: &[u8; 32],
    body: &[u8],
    space: Option<&str>,
) -> Result<layrs_store::scm::EntityRecord, String> {
    use layrs_store::scm::EntityRecord;
    let record = if code == pack2::OPERATION_KIND {
        serde_json::from_slice(body).map(EntityRecord::Operation)
    } else {
        serde_json::from_slice(body).map(EntityRecord::StepObservation)
    }
    .map_err(|error| format!("history record does not decode: {error}"))?;
    let (canonical, record_space) = match &record {
        EntityRecord::Operation(value) => (
            layrs_core::scm::canonical_json(value),
            Some(value.space_id().as_str()),
        ),
        EntityRecord::StepObservation(value) => (
            layrs_core::scm::canonical_json(value),
            value.space_id().map(|space| space.as_str()),
        ),
        _ => return Err("history record of an unknown kind".into()),
    };
    if canonical.map_err(|error| error.to_string())? != body {
        return Err("history record is not canonical".into());
    }
    if pack2::history_key(code, record.id_str()) != *key {
        return Err("history record is filed under another id's key".into());
    }
    if record_space != space {
        return Err("history record's Space differs from its section entry".into());
    }
    Ok(record)
}

fn check_history_body(
    code: u8,
    key: &[u8; 32],
    body: &[u8],
    space: Option<&str>,
) -> Result<(), String> {
    decode_history_record(code, key, body, space).map(|_| ())
}

/// One step of `RegisteredCatalog::visit_history`.
pub(crate) enum HistoryStep {
    /// May `bytes` of the next record be read? (`false` stops the visit.)
    Authorize(u64),
    /// May the record just read grow by `bytes` when decoded (its
    /// canonical form, phase 3c)? A byte charge only.
    Expand(u64),
    /// A record read: (code, key, sequence, Space, body).
    Record(HistoryCopy),
    /// A record whose body cannot be read: unknown, not missing.
    Unreadable {
        code: u8,
        key: [u8; 32],
        sequence: u64,
        error: CasError,
    },
    /// A second registered copy of a key (one copy per key, council s27).
    Duplicate { code: u8, key: [u8; 32] },
}

/// What a history query may read: records at or below `watermark` (all
/// without one), at most `max_records` of them and `max_bytes` stored bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryBounds {
    pub(crate) watermark: Option<u64>,
    pub(crate) max_records: usize,
    pub(crate) max_bytes: u64,
}

/// A history record a format 8 batch places in its pack.
#[derive(Debug, Clone)]
pub(crate) struct HistoryPut {
    pub(crate) code: u8,
    pub(crate) key: [u8; 32],
    pub(crate) body: Vec<u8>,
    pub(crate) sequence: u64,
    pub(crate) space: Option<String>,
}

/// Format 6 state of one `put_ordered` batch.
#[derive(Default)]
pub(super) struct CompactBatch {
    plan: FileRecordPlan,
    pack: Option<OpenPack>,
    members: HashSet<(u8, [u8; 32])>,
    files: HashSet<[u8; 32]>,
    loose: Vec<LooseInstall>,
    publication: Option<CompactPublication>,
    history: Vec<HistoryPut>,
    history_clock: Option<(u64, u64)>,
}

impl NativeCas {
    /// Format 8: the history records of the next `put_ordered` batch, with
    /// the clock move they take (council s27). Called after
    /// `plan_file_records`, which starts a new batch state.
    pub(crate) fn plan_history(
        &self,
        records: Vec<HistoryPut>,
        clock: Option<(u64, u64)>,
    ) -> CasResult<()> {
        self.compact_state(|batch| {
            batch.history = records;
            batch.history_clock = clock;
            Ok(())
        })
    }

    /// Format 6: plans the file records of the next `put_ordered` batch.
    pub(crate) fn plan_file_records(&self, plan: FileRecordPlan) -> CasResult<()> {
        let mut batch = self
            .compact_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?;
        *batch = Some(CompactBatch {
            plan,
            ..CompactBatch::default()
        });
        Ok(())
    }

    /// Format 6: what the last `put_ordered` batch published.
    pub(crate) fn take_compact_publication(&self) -> CasResult<CompactPublication> {
        Ok(self
            .compact_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?
            .take()
            .and_then(|mut batch| batch.publication.take())
            .unwrap_or_default())
    }

    /// One `put_ordered` item of a format 6 batch. A registered copy that
    /// verifies byte for byte is reused (registered packs were durable
    /// before their registration committed); a record over 1 MiB is a loose
    /// file; anything else goes into the batch's pack.
    pub(super) fn put_compact(
        &self,
        catalog: &RegisteredCatalog,
        object: &CanonicalObject,
    ) -> CasResult<Slot> {
        let object_id = object.object_id();
        let bytes = encode_object(object)?;
        let bytes_len = bytes.len() as u64;
        let mut first_error = None;
        // Packs v4 store a Tree in its binary form, its one stored form
        // there: encoded once, and decoded back as its id before anything
        // compares or writes it (council s30, s32).
        let version = pack2::version_for_store(self.whole_files, self.bitmap_admissions);
        let packable = bytes.len() <= pack2::max_packed_bytes(object_id.kind(), self.whole_files);
        let binary = match object {
            CanonicalObject::Tree(tree) if pack2::binary_trees(version) && packable => {
                let binary = encode_tree_binary(tree);
                if binary_tree_fits_pack(&binary) {
                    decode_tree_binary(&object_id, &binary)?;
                    Some(binary)
                } else {
                    None
                }
            }
            // Phase 3c: a Step's and a View's records are binary too,
            // decoded back to their canonical bytes before they are used.
            CanonicalObject::Step(_) | CanonicalObject::RepositoryView(_)
                if pack2::binary_trees(version) && packable =>
            {
                let own = object_id.to_string();
                let binary = encode_value_binary(&bytes, Some(&own))
                    .ok_or_else(|| corruption(&object_id, "record is not JSON"))?;
                let limit =
                    pack2::max_record_body(version, pack2::kind_code(object_id.kind())) as u64;
                if decode_value_binary(&binary, Some(&own), limit).as_deref() != Some(&bytes[..]) {
                    return Err(corruption(&object_id, "binary record does not decode back"));
                }
                Some(binary)
            }
            _ => None,
        };
        // A Tree of packs v4 that has no binary form here goes loose.
        let loose_tree = matches!(object, CanonicalObject::Tree(_))
            && pack2::binary_trees(version)
            && binary.is_none();
        let stored_form: &[u8] = binary.as_deref().unwrap_or(&bytes);
        for placement in catalog.placements(&object_id)? {
            // A copy stored byte for byte as this object's canonical encoding
            // (which hashes to its id) is that object: no decoding needed.
            if let Ok(Some(stored)) = catalog.stored_bytes(self, placement) {
                if stored == stored_form {
                    crate::perf::count("cas.compact_reuse", 1);
                    return Ok(Slot::Done(InstallOutcome {
                        path: self.object_path(&object_id)?,
                        object_id,
                        existed: true,
                        bytes_len,
                    }));
                }
            }
            match catalog.read_placement(self, &object_id, placement) {
                Ok(existing) if encode_object(&existing)? == bytes => {
                    crate::perf::count("cas.compact_reuse", 1);
                    return Ok(Slot::Done(InstallOutcome {
                        path: self.object_path(&object_id)?,
                        object_id,
                        existed: true,
                        bytes_len,
                    }));
                }
                Ok(_) => {
                    first_error.get_or_insert(CasError::ExistingObjectMismatch {
                        kind: object_id.kind(),
                        id: object_id.to_string(),
                    });
                }
                // A damaged registered copy never blocks a write: a sound
                // copy is written again (reads try every copy).
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        if let Some(error @ CasError::ExistingObjectMismatch { .. }) = first_error {
            return Err(error);
        }
        if !packable || loose_tree {
            let outcome = match self.verified_existing(object_id.clone(), &bytes)? {
                Some(outcome) => outcome,
                None => {
                    let prepared =
                        self.stage_validated(self.validated(object_id.clone(), bytes)?)?;
                    self.install(prepared)?
                }
            };
            // Format 8 admits every kind by the catalog: a loose object of
            // any kind is registered.
            if self.bitmap_admissions
                || matches!(
                    object_id.kind(),
                    StoreObjectKind::ChunkRaw | StoreObjectKind::FileManifest
                )
            {
                let file = match object {
                    CanonicalObject::FileManifest(manifest) => {
                        Some((manifest.file_id().clone(), manifest.byte_length()))
                    }
                    _ => None,
                };
                self.compact_state(|batch| {
                    batch.loose.push(LooseInstall {
                        object_id: object_id.clone(),
                        byte_length: bytes_len,
                        file,
                    });
                    Ok(())
                })?;
            }
            // A loose content object is new to SQLite even when its file
            // already existed (an orphan of a failed batch, verified above).
            return Ok(Slot::Done(InstallOutcome {
                existed: false,
                ..outcome
            }));
        }
        // A whole file's chunk is verified in the file domain and stored only
        // as its file record (council s13 Q5).
        let whole_chunk = match object {
            CanonicalObject::ChunkRaw(chunk) if chunk.is_whole() => Some(chunk.id().clone()),
            _ => None,
        };
        match &whole_chunk {
            Some(chunk_id) => {
                validate_file_record_chunk(chunk_id.clone(), &bytes, Recipe::Whole)?;
            }
            None => {
                validate_stored_bytes(&object_id, &bytes, self.whole_files)?;
            }
        }
        let raw = pack2::raw_digest(&object_id)?;
        let code = pack2::kind_code(object_id.kind());
        // A large record is compressed before taking the batch lock, so
        // workers compress in parallel.
        let mut planned = match object {
            CanonicalObject::ChunkRaw(_) => {
                self.compact_state(|batch| Ok(batch.plan.by_chunk.get(&raw).copied()))?
            }
            _ => None,
        };
        if let (Some(chunk_id), None) = (&whole_chunk, planned) {
            // A whole chunk is stored only as its file's record: one not
            // planned (its manifest is not in the batch, or a registered
            // copy proved damaged above) gets its record now, which stands
            // for its manifest too (council s16 r1). One record per FileId
            // in a batch.
            let file_id = layrs_core::scm::FileId::from_digest_bytes(&chunk_id.digest_bytes());
            let manifest = layrs_core::scm::FileManifest::whole(file_id, bytes_len)
                .map_err(|error| corruption(&object_id, error.to_string()))?;
            let identity = FileIdentity {
                file_id: raw,
                chunk_id: raw,
                recipe: Recipe::Whole,
                manifest_id: pack2::raw_digest(&StoreObjectId::FileManifest(
                    manifest.id().clone(),
                ))?,
            };
            let file = PlannedFile {
                identity,
                byte_length: bytes_len,
            };
            planned = self.compact_state(|batch| {
                if batch
                    .plan
                    .by_chunk
                    .values()
                    .any(|planned| planned.identity.file_id == raw)
                {
                    return Err(corruption(
                        &object_id,
                        "a batch keeps one file record per FileId",
                    ));
                }
                batch.plan.by_chunk.insert(raw, file);
                Ok(Some(file))
            })?;
        }
        let covered = matches!(object, CanonicalObject::FileManifest(_))
            && self.compact_state(|batch| Ok(batch.plan.covered_manifests.contains(&raw)))?;
        if covered {
            // Written as the alias of its chunk's file record.
            let new = self.compact_state(|batch| Ok(batch.members.insert((code, raw))))?;
            return Ok(Slot::Packed {
                object_id,
                bytes_len,
                new,
            });
        }
        let record_kind = if planned.is_some() { FILE_KIND } else { code };
        // Packs v4: a Tree's record is its binary form (phase 3b).
        let body: &[u8] = stored_form;
        let encoded = if pack2::is_large(body.len()) {
            let _span = crate::perf::span("cas.encode_large");
            Some(
                pack2::EncodedBlock::single_record(record_kind, version, body).map_err(
                    |error| io_error("compress CAS pack block", &self.staging_dir, error),
                )?,
            )
        } else {
            None
        };
        let (new, full) = self.compact_state(|batch| {
            if !batch.members.insert((code, raw)) {
                return Ok((false, Vec::new()));
            }
            if batch.pack.is_none() {
                let mut open = self.open_new_pack(self.inline_pack_limit())?;
                open.builder.hand_out_blocks(true);
                batch.pack = Some(open);
            }
            let Some(open) = batch.pack.as_mut() else {
                return Err(io_error(
                    "open CAS pack",
                    &self.staging_dir,
                    io::Error::other("no pack"),
                ));
            };
            let path = open.path.clone();
            let write = |error| io_error("write CAS pack", &path, error);
            let sink = &mut open.sink;
            match (planned, object) {
                (Some(planned), CanonicalObject::ChunkRaw(_)) => {
                    if planned.byte_length != bytes_len
                        || !batch.files.insert(planned.identity.file_id)
                    {
                        return Err(corruption(
                            &object_id,
                            "file record plan differs from its chunk",
                        ));
                    }
                    open.builder
                        .add_file(sink, planned.identity, &bytes, encoded)
                        .map_err(write)?;
                }
                (_, CanonicalObject::FileManifest(manifest)) => {
                    open.builder
                        .add_record(sink, object_id.kind(), raw, &bytes, encoded)
                        .map_err(write)?;
                    let file_raw = pack2::hex_digest(
                        manifest
                            .file_id()
                            .as_str()
                            .strip_prefix("blake3:")
                            .unwrap_or_default(),
                    )
                    .ok_or_else(|| corruption(&object_id, "invalid FileId"))?;
                    open.builder
                        .add_manifest_file(file_raw, raw, manifest.byte_length());
                }
                _ => {
                    open.builder
                        .add_record(sink, object_id.kind(), raw, body, encoded)
                        .map_err(write)?;
                }
            }
            self.spill_if_over(open)?;
            Ok((true, open.builder.take_handed()))
        })?;
        // Compressed outside the lock every worker shares.
        for (index, raw) in full {
            let encoded = pack2::EncodedBlock::encode(&raw);
            self.compact_state(|batch| {
                let Some(open) = batch.pack.as_mut() else {
                    return Ok(());
                };
                encoded
                    .and_then(|block| open.builder.append_encoded(&mut open.sink, index, block))
                    .map_err(|error| io_error("write CAS pack", &open.path, error))?;
                self.spill_if_over(open)
            })?;
        }
        Ok(Slot::Packed {
            object_id,
            bytes_len,
            new,
        })
    }

    fn compact_state<T>(&self, f: impl FnOnce(&mut CompactBatch) -> CasResult<T>) -> CasResult<T> {
        let mut batch = self
            .compact_batch
            .lock()
            .map_err(|_| io_error("lock CAS batch", &self.root, io::Error::other("poisoned")))?;
        let batch = batch.get_or_insert_with(CompactBatch::default);
        f(batch)
    }

    /// Seals and publishes the batch's pack (when it holds anything), after
    /// every worker finished cleanly and before the batch's durability step,
    /// and records what SQLite must register.
    pub(super) fn finish_compact_batch(&self) -> CasResult<()> {
        let (mut open, loose, history, history_clock) = self.compact_state(|batch| {
            Ok((
                batch.pack.take(),
                std::mem::take(&mut batch.loose),
                std::mem::take(&mut batch.history),
                batch.history_clock.take(),
            ))
        })?;
        if let Some(open) = &mut open {
            open.builder.hand_out_blocks(false);
        }
        if !history.is_empty() {
            if open.is_none() {
                open = Some(self.open_new_pack(self.inline_pack_limit())?);
            }
            if let Some(open) = open.as_mut() {
                let path = open.path.clone();
                // After the batch's content records, in plan order
                // (Operations, then StepObservations): copies into packs v4
                // keep this order, which places a batch's history next to
                // its Steps and Views (phase 3d). A batch of several Steps
                // places its Operations, then its Observations, after all
                // of them.
                for record in history {
                    open.builder
                        .add_history_record(
                            &mut open.sink,
                            record.code,
                            record.key,
                            &record.body,
                            record.sequence,
                            record.space,
                        )
                        .map_err(|error| io_error("write CAS pack", &path, error))?;
                }
            }
        }
        let mut publication = CompactPublication {
            pack: None,
            inline: None,
            stats: None,
            keys: None,
            loose,
            history_clock,
        };
        if let Some(open) = open {
            let (pack, inline, stats, keys) = self.publish_pack2(open)?;
            publication.pack = Some(pack);
            publication.inline = inline;
            publication.stats = Some(stats);
            publication.keys = Some(keys);
        }
        self.compact_state(|batch| {
            batch.publication = Some(publication);
            Ok(())
        })
    }

    /// Abandons the batch's pack (its staging file is removed).
    pub(super) fn abandon_compact_batch(&self) {
        if let Ok(mut batch) = self.compact_batch.lock() {
            if let Some(batch) = batch.as_mut() {
                drop(batch.pack.take());
                batch.loose.clear();
                batch.history.clear();
                batch.history_clock = None;
            }
        }
    }

    /// This Store's inline pack limit (`default_inline_pack_limit`).
    fn inline_pack_limit(&self) -> usize {
        if INLINE_LIMIT_FORCED.load(std::sync::atomic::Ordering::Acquire) {
            if let Some(limit) = inline_limit_overrides()
                .lock()
                .ok()
                .and_then(|overrides| overrides.get(&self.root).copied())
            {
                return limit.min(MAX_INLINE_IMAGE_BYTES);
            }
        }
        default_inline_pack_limit()
    }

    /// A new pack: in memory while it may be registered inline (up to
    /// `inline_limit` bytes), else a staging file under a shared staging
    /// lease.
    fn open_new_pack(&self, inline_limit: usize) -> CasResult<OpenPack> {
        if inline_limit > 0 {
            let mut sink = PackSink::Memory(Vec::new());
            let path = self.staging_dir.join("inline-pack");
            let builder =
                Pack2Builder::start_for(&mut sink, self.whole_files, self.bitmap_admissions)
                    .map_err(|error| io_error("write CAS pack", &path, error))?;
            return Ok(OpenPack {
                sink,
                path,
                builder,
                published: false,
                inline_limit,
            });
        }
        let lease = StagingLease::shared(&self.staging_lease_path)?;
        let staging = self.pinned_staging()?;
        open_pack(
            &staging,
            &self.staging_dir,
            lease,
            self.whole_files,
            self.bitmap_admissions,
        )
    }

    /// Moves a pack kept in memory to a staging file once it outgrows the
    /// inline limit.
    fn spill_if_over(&self, open: &mut OpenPack) -> CasResult<()> {
        match &open.sink {
            PackSink::Memory(image) if image.len() > open.inline_limit => self.spill(open),
            _ => Ok(()),
        }
    }

    /// Moves a pack kept in memory to a staging file.
    fn spill(&self, open: &mut OpenPack) -> CasResult<()> {
        let PackSink::Memory(image) = &open.sink else {
            return Ok(());
        };
        let _span = crate::perf::span("cas.pack_spill");
        let lease = StagingLease::shared(&self.staging_lease_path)?;
        let staging = self.pinned_staging()?;
        let (mut file, path) = create_staging_pack(&staging, &self.staging_dir)?;
        let written = file.file_mut().write_all(image);
        let spilled = PackSink::File {
            file,
            _lease: Some(lease),
        };
        // From here the staging file is the pack (removed if it fails).
        let PackSink::Memory(_) = std::mem::replace(&mut open.sink, spilled) else {
            unreachable!("checked above");
        };
        open.path = path;
        written.map_err(|error| io_error("write CAS pack", &open.path, error))
    }

    /// Seals and publishes `open`: inline when it fits (its image validated
    /// as untrusted input, as a reread file is), else as a pack file. Returns
    /// its registration and, inline, its image.
    #[allow(clippy::type_complexity)]
    fn publish_pack2(
        &self,
        mut open: OpenPack,
    ) -> CasResult<(
        PackRegistration,
        Option<Vec<u8>>,
        PackStats,
        super::keys::PackKeys,
    )> {
        let builder = std::mem::replace(&mut open.builder, empty_builder());
        let sealed = builder
            .finish(&mut open.sink)
            .map_err(|error| io_error("write CAS pack index", &open.path, error))?;
        if let PackSink::Memory(image) = &open.sink {
            if image.len() <= open.inline_limit {
                let _span = crate::perf::span("cas.pack2_inline");
                let image = std::mem::take(match &mut open.sink {
                    PackSink::Memory(image) => image,
                    PackSink::File { .. } => unreachable!("checked above"),
                });
                let name = pack2::new_pack2_name();
                let path = self.inline_label(&name);
                let index =
                    pack2::verify_written_from(pack2::PackSource::Image(&image), &path, &sealed)?;
                self.hit(CasFaultPoint::BeforePackPublication)?;
                self.hit(CasFaultPoint::AfterPackPublication)?;
                crate::perf::count("cas.pack2_objects", sealed.logical);
                return Ok((
                    (name, sealed.digest, sealed.logical),
                    Some(image),
                    pack_stats(&index),
                    sealed.keys,
                ));
            }
        }
        // Not inline (decided once): the pack is a file.
        self.spill(&mut open)?;
        let (registration, stats) = self.publish_pack_file(open, &sealed)?;
        Ok((registration, None, stats, sealed.keys))
    }

    fn publish_pack_file(
        &self,
        mut open: OpenPack,
        sealed: &pack2::SealedPack2,
    ) -> CasResult<(PackRegistration, PackStats)> {
        let _span = crate::perf::span("cas.pack2_publish");
        let path = open.path.clone();
        {
            let _span = crate::perf::span("cas.pack_sync");
            let file = open.file()?;
            match self.batch_mode()? {
                Some(BatchDurability::JournalOrdered) => write_through(file.file()),
                _ => file.file().sync_all(),
            }
            .map_err(|error| io_error("sync CAS pack", &path, error))?;
        }
        let stats = {
            let _span = crate::perf::span("cas.pack_verify");
            pack_stats(&pack2::verify_written(open.file()?.file(), &path, sealed)?)
        };
        self.hit(CasFaultPoint::BeforePackPublication)?;
        let objects = self.pinned_objects()?;
        let packs_path = self.objects_dir.join(PACKS_DIR);
        let packs = objects
            .ensure_child_unsynced(OsStr::new(PACKS_DIR))
            .map_err(|error| io_error("create CAS packs directory", &packs_path, error))?;
        let objects_dir = self.objects_dir.clone();
        let deferred = self.defer_directory(&objects_dir, &objects)?
            && self.defer_directory(&packs_path, &packs)?;
        let name = pack2::new_pack2_name();
        let target = packs_path.join(&name);
        if publish_no_clobber(open.file()?, &packs, &name)? {
            return Err(io_error(
                "publish CAS pack",
                &target,
                io::Error::new(io::ErrorKind::AlreadyExists, "pack name collision"),
            ));
        }
        // From here the file is the published pack (a Windows rename moved
        // the handle): never unlink it.
        open.published = true;
        let installed = packs
            .open_file(&name)
            .map_err(|error| io_error("reread published CAS pack", &target, error))?;
        if !open.file()?.same_file(&installed) {
            return Err(pack2::pack2_corruption(
                &target,
                "published pack is not the file written",
            ));
        }
        self.hit(CasFaultPoint::AfterPackPublication)?;
        if !deferred {
            for directory in [&packs, &objects] {
                sync_directory_compatible(directory.sync())
                    .map_err(|error| io_error("sync CAS packs directory", &packs_path, error))?;
            }
        }
        self.cleanup_published_staging(open.file()?, &path, false)?;
        crate::perf::count("cas.pack2_objects", sealed.logical);
        Ok(((name, sealed.digest, sealed.logical), stats))
    }

    /// Scrub of the registered packs (`audit_registered`; loose files are
    /// walked by `scrub` itself).
    pub(super) fn scrub_registered(
        &self,
        catalog: &RegisteredCatalog,
        report: &mut CasScrubReport,
    ) -> CasResult<()> {
        catalog.audit_registered(self, false, |event| {
            let AuditEvent::Copy(copy) = event else {
                return true;
            };
            if !copy.block_level {
                report.checked_objects += 1;
            }
            if let Err(error) = copy.result {
                report.issues.push(CasScrubIssue {
                    path: copy.path,
                    code: error.code(),
                    message: format!("{}{error}", copy.message_prefix),
                });
            }
            true
        });
        Ok(())
    }
}

impl RegisteredCatalog {
    /// Verifies every registered physical copy at its own place, never
    /// through the lookup by id (a sound copy elsewhere cannot hide a
    /// damaged one), from the metadata on disk now (never the process
    /// cache): each registered pack's metadata against its registered digest
    /// and entry count, then every block decompressed and every record
    /// verified; with `loose`, every registered loose object. A damaged
    /// block names every record whose index entry points into it; an
    /// unreadable pack is one copy (its records are then named by
    /// reachability, as `git fsck` does). Unregistered pack files are not
    /// present and are not checked. `visit` returns `false` to stop.
    pub(crate) fn audit_registered(
        &self,
        cas: &NativeCas,
        loose: bool,
        mut event: impl FnMut(AuditEvent) -> bool,
    ) {
        let unreadable = |path: PathBuf, name: &OsStr, error: CasError| {
            AuditEvent::Copy(AuditedCopy {
                path,
                object: name.to_string_lossy().into_owned(),
                message_prefix: String::new(),
                result: Err(error),
                pack_level: true,
                block_level: false,
            })
        };
        for row in &self.rows {
            let path = row.location(cas);
            // An audit catalog already holds this pack's fresh metadata (or
            // why it is unreadable); any other catalog is reread now.
            let loaded = if self.fresh {
                match self.packs.iter().find(|pack| pack.seq == row.seq) {
                    Some(pack) => Ok(Arc::clone(&pack.pack)),
                    None => Err(self
                        .damaged
                        .iter()
                        .find(|(seq, _)| *seq == row.seq)
                        .map(|(_, error)| error.clone())
                        .unwrap_or_else(|| {
                            pack2::pack2_corruption(&path, "registered pack is unreadable")
                        })),
                }
            } else {
                row.load(cas, &PacksDirectory::default(), true)
                    .and_then(|pack| {
                        check_registration(&pack, &row.name, &row.digest, row.entries)
                            .map(|()| pack)
                    })
            };
            let loaded = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    if !event(unreadable(path, &row.name, error)) {
                        return;
                    }
                    continue;
                }
            };
            // One handle for the whole pack, closed when its audit ends (an
            // inline pack is read from its image).
            let file = match &loaded.image {
                Some(_) => None,
                None => Some(loaded.open(cas)),
            };
            for (block, records) in loaded.index.records_by_block().into_iter().enumerate() {
                let (mut envelope_bytes, mut chunk_bytes) = (0_u64, 0_u64);
                for record in &records {
                    match record {
                        pack2::RecordRef::Explicit(ordinal) => {
                            if let Some((kind, _, location)) = loaded.index.explicit(*ordinal) {
                                let length = u64::from(location.length);
                                if kind == pack2::kind_code(StoreObjectKind::ChunkRaw) {
                                    chunk_bytes += length;
                                } else {
                                    envelope_bytes += length;
                                }
                            }
                        }
                        pack2::RecordRef::File(file) => {
                            chunk_bytes += u64::from(loaded.index.files[*file].location.length);
                        }
                    }
                }
                if !event(AuditEvent::Block {
                    envelope_bytes,
                    chunk_bytes,
                }) {
                    return;
                }
                let raw = match (&loaded.image, &file) {
                    (Some(image), _) => pack2::read_block_from(
                        pack2::PackSource::Image(image),
                        &loaded.path,
                        &loaded.index,
                        block as u32,
                    ),
                    (None, Some(file)) => file.as_ref().map_err(Clone::clone).and_then(|file| {
                        pack2::read_block(file.file(), &loaded.path, &loaded.index, block as u32)
                    }),
                    (None, None) => Err(pack2::pack2_corruption(&loaded.path, "pack not opened")),
                };
                // Packs v4: the block against its registered hash, which
                // commits to its history records' bytes (council s30). A
                // failure is reported once for the block and fails its
                // history records; its content records are still checked
                // against their ids.
                let hash = match &raw {
                    Ok(raw) => {
                        pack2::check_block_hash(&loaded.index, block as u32, raw, &loaded.path)
                    }
                    Err(_) => Ok(()),
                };
                if let Err(error) = &hash {
                    let copy = AuditedCopy {
                        path: loaded.path.clone(),
                        object: format!("block {block}"),
                        message_prefix: String::new(),
                        result: Err(error.clone()),
                        pack_level: false,
                        block_level: true,
                    };
                    if !event(AuditEvent::Copy(copy)) {
                        return;
                    }
                }
                for record in records {
                    // A binary Tree expands when decoded: the auditor
                    // authorizes the difference first (council s32).
                    if let (Ok(block), pack2::RecordRef::Explicit(ordinal)) = (&raw, record) {
                        if let Some((code, _, location)) = loaded.index.explicit(ordinal) {
                            // History records are decoded and charged by
                            // fsck's history visit, not here.
                            if pack2::record_codec(loaded.index.version, code)
                                == pack2::CODEC_BINARY
                                && !pack2::is_history_code(code)
                            {
                                let extra = pack2::record_body(
                                    block,
                                    location,
                                    code,
                                    loaded.index.version,
                                    &loaded.path,
                                )
                                .ok()
                                .and_then(|body| {
                                    let own = pack2::kind_of_code(code)
                                        .and_then(|kind| {
                                            pack2::object_id_of(
                                                kind,
                                                loaded.index.explicit(ordinal)?.1,
                                            )
                                            .ok()
                                        })
                                        .map(|id| id.to_string());
                                    binary_expanded_len(code, own.as_deref(), body)
                                })
                                .map_or(0, |expanded| {
                                    expanded.saturating_sub(u64::from(location.length))
                                });
                                if extra > 0
                                    && !event(AuditEvent::Block {
                                        envelope_bytes: extra,
                                        chunk_bytes: 0,
                                    })
                                {
                                    return;
                                }
                            }
                        }
                    }
                    let (object, name, result) = scrub_record(
                        &loaded,
                        record,
                        raw.as_ref(),
                        hash.as_ref(),
                        cas.whole_files,
                    );
                    let copy = AuditedCopy {
                        path: loaded.path.clone(),
                        object,
                        message_prefix: format!("{name}: "),
                        result,
                        pack_level: false,
                        block_level: false,
                    };
                    if !event(AuditEvent::Copy(copy)) {
                        return;
                    }
                }
            }
        }
        if !loose {
            return;
        }
        for (digest, entry) in &self.loose {
            let chunk = entry.kind == pack2::kind_code(StoreObjectKind::ChunkRaw);
            if !event(AuditEvent::Loose {
                envelope: !chunk,
                bytes: entry.byte_length,
            }) {
                return;
            }
            let audited = pack2::kind_of_code(entry.kind)
                .ok_or_else(|| pack2::pack2_corruption(&self_path(), "loose object kind"))
                .and_then(|kind| pack2::object_id_of(kind, digest))
                .and_then(|id| {
                    let path = cas.object_path(&id)?;
                    let missing = |error| match error {
                        CasError::NotFound { .. } => {
                            corruption(&id, "registered loose object is missing")
                        }
                        other => other,
                    };
                    // A chunk is streamed and hashed, never held whole.
                    let length = match &id {
                        StoreObjectId::ChunkRaw(chunk_id) => cas
                            .stream_loose_chunk(chunk_id, &id, &mut |_| {})
                            .map_err(missing),
                        _ => cas
                            .read_loose(&id)
                            .map_err(missing)
                            .and_then(|object| Ok(encode_object(&object)?.len() as u64)),
                    };
                    let result = length.and_then(|length| {
                        if length == entry.byte_length {
                            Ok(())
                        } else {
                            Err(corruption(&id, "loose object length differs from its row"))
                        }
                    });
                    Ok((id.to_string(), path, result))
                });
            let copy = match audited {
                Ok((object, path, result)) => AuditedCopy {
                    path,
                    message_prefix: format!("{object}: "),
                    object,
                    result,
                    pack_level: false,
                    block_level: false,
                },
                Err(error) => AuditedCopy {
                    path: self_path(),
                    object: pack2::digest_text(digest),
                    message_prefix: String::new(),
                    result: Err(error),
                    pack_level: false,
                    block_level: false,
                },
            };
            if !event(AuditEvent::Copy(copy)) {
                return;
            }
        }
    }

    /// Each readable registered pack whose keys row is missing, bound to
    /// another index, fails its checksum, or differs from what its index
    /// gives (council s17, B1c), with why. The rows of unreadable packs
    /// cannot be checked against anything. Every readable pack's keys row
    /// is checked against its index and (packs v4) its
    /// history bodies, read under `authorize` (fsck's budget): the row
    /// problems, the packs whose history blocks are damaged (corruption,
    /// not a row problem), and whether the budget stopped the check.
    pub(crate) fn keys_row_problems(
        &self,
        connection: &Connection,
        cas: &NativeCas,
        authorize: &mut dyn FnMut(u64) -> bool,
    ) -> CasResult<KeysRowCheck> {
        let mut statement = connection
            .prepare(
                "SELECT layout_digest,keys_digest,key_count,rice_bits,group_digests,filter,checksum \
                 FROM cas_pack_keys WHERE pack_seq=?1",
            )
            .map_err(sql_error)?;
        let mut problems = Vec::new();
        let mut corrupt = Vec::new();
        for registered in &self.packs {
            let path = registered.pack.path.clone();
            let Some(row) = self.rows.iter().find(|row| row.seq == registered.seq) else {
                continue;
            };
            let stored = statement
                .query_row([registered.seq], |stored| {
                    Ok((
                        stored.get::<_, Vec<u8>>(0)?,
                        stored.get::<_, Vec<u8>>(1)?,
                        stored.get::<_, i64>(2)?,
                        stored.get::<_, i64>(3)?,
                        stored.get::<_, Vec<u8>>(4)?,
                        stored.get::<_, Vec<u8>>(5)?,
                        stored.get::<_, Vec<u8>>(6)?,
                    ))
                })
                .map(Some)
                .or_else(|error| match error {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    error => Err(error),
                })
                .map_err(sql_error)?;
            let Some((layout, keys_digest, count, bits, groups, filter, checksum)) = stored else {
                problems.push((path, "registered pack has no keys row".to_owned()));
                continue;
            };
            if layout != row.digest {
                problems.push((path, "keys row is bound to another index".to_owned()));
                continue;
            }
            let (Ok(keys_digest), Ok(key_count), Ok(rice_bits)) = (
                <[u8; 32]>::try_from(keys_digest.as_slice()),
                u64::try_from(count),
                u8::try_from(bits),
            ) else {
                problems.push((path, "keys row is malformed".to_owned()));
                continue;
            };
            let stored = super::keys::PackKeys {
                key_count,
                rice_bits,
                keys_digest,
                group_digests: groups,
                filter,
            };
            let layout: [u8; 32] = match layout.as_slice().try_into() {
                Ok(layout) => layout,
                Err(_) => {
                    problems.push((path, "keys row is malformed".to_owned()));
                    continue;
                }
            };
            if stored.checksum(&layout)[..] != checksum[..] {
                problems.push((path, "keys row checksum differs".to_owned()));
                continue;
            }
            match registered.pack.rebuild_keys(cas, rice_bits, authorize) {
                Ok(RebuiltKeys::Keys(rebuilt)) if rebuilt == stored => {}
                Ok(RebuiltKeys::Keys(_)) => {
                    problems.push((path, "keys row differs from the pack's index".to_owned()))
                }
                Ok(RebuiltKeys::Incomplete) => {
                    return Ok(KeysRowCheck {
                        problems,
                        corrupt,
                        complete: false,
                    });
                }
                Ok(RebuiltKeys::HistoryUnreadable(error)) => corrupt.push((path, error)),
                // As in formats 5 to 7: any other failure is a row problem.
                Err(error) => problems.push((path, error.to_string())),
            }
        }
        // An unreadable pack's row cannot be checked against its index, but
        // it must exist and check: without it, every negative answer about
        // the Store is unknown (council s18 r1).
        for (seq, _) in &self.damaged {
            if self.damaged_filters.contains_key(seq) {
                continue;
            }
            let path = self
                .rows
                .iter()
                .find(|row| row.seq == *seq)
                .map_or_else(|| cas.objects_dir.join(PACKS_DIR), |row| row.location(cas));
            problems.push((
                path,
                "unreadable pack has no usable keys row: no absence can be proven beside it"
                    .to_owned(),
            ));
        }
        Ok(KeysRowCheck {
            problems,
            corrupt,
            complete: true,
        })
    }

    /// Whether an unreadable registered pack may hold a manifest of `file`
    /// (its keys row does not exclude it): `false` on a sound catalog.
    pub(crate) fn file_may_be_unreadable(&self, file: &FileId) -> bool {
        self.unknown_to(|| Ok(file_keys(file)))
            .map_or(true, |unknown| unknown.is_some())
    }

    /// Whether an unreadable registered pack may hold `id` (its keys row
    /// does not exclude it): `false` on a sound catalog.
    pub(crate) fn may_hold_unreadably(&self, id: &StoreObjectId) -> CasResult<bool> {
        Ok(self.unknown_to(|| object_keys(id))?.is_some())
    }

    /// The registered packs that cannot be read, with their paths.
    pub(crate) fn unreadable_packs(&self, cas: &NativeCas) -> Vec<(PathBuf, CasError)> {
        self.damaged
            .iter()
            .map(|(seq, error)| {
                let path = self
                    .rows
                    .iter()
                    .find(|row| row.seq == *seq)
                    .map_or_else(|| cas.objects_dir.join(PACKS_DIR), |row| row.location(cas));
                (path, error.clone())
            })
            .collect()
    }
}

/// A loaded pack must be the one SQLite registered: its metadata digest
/// and logical entry count.
fn check_registration(
    pack: &LoadedPack,
    name: &OsStr,
    digest: &[u8],
    entries: i64,
) -> CasResult<()> {
    if !pack2::valid_pack2_name(name) || digest.len() != 32 || entries < 0 {
        return Err(pack2::pack2_corruption(&pack.path, "invalid cas_packs row"));
    }
    if pack.index.digest[..] != digest[..] {
        return Err(pack2::pack2_corruption(
            &pack.path,
            "pack metadata digest differs from the registered one",
        ));
    }
    if pack.index.logical_count() != entries as u64 {
        return Err(pack2::pack2_corruption(
            &pack.path,
            "pack entry count differs from the registered one",
        ));
    }
    Ok(())
}

/// (object id, display name, verification) of one pack record.
fn scrub_record(
    loaded: &LoadedPack,
    record: pack2::RecordRef,
    raw: Result<&Vec<u8>, &CasError>,
    hash: Result<&(), &CasError>,
    whole_files: bool,
) -> (String, String, CasResult<()>) {
    match record {
        pack2::RecordRef::Explicit(ordinal) => {
            let Some((kind, digest, location)) = loaded.index.explicit(ordinal) else {
                return (
                    "pack entry".into(),
                    "pack entry".into(),
                    Err(pack2::pack2_corruption(&loaded.path, "entry vanished")),
                );
            };
            // A history record (packs v4): its block was checked against its
            // registered hash by the caller; its id, key and canonical bytes
            // are checked by fsck's history projection.
            if pack2::is_history_code(kind) {
                let name = format!("history:{}", pack2::digest_text(digest));
                let checked = raw
                    .and_then(|block| hash.map(|()| block))
                    .map_err(Clone::clone)
                    .and_then(|block| {
                        pack2::record_body(
                            block,
                            location,
                            kind,
                            loaded.index.version,
                            &loaded.path,
                        )
                        .map(|_| ())
                    });
                return (name.clone(), name, checked);
            }
            let Some(object_kind) = pack2::kind_of_code(kind) else {
                return (
                    "pack entry".into(),
                    "pack entry".into(),
                    Err(pack2::pack2_corruption(&loaded.path, "unknown kind")),
                );
            };
            let id = match pack2::object_id_of(object_kind, digest) {
                Ok(id) => id,
                Err(error) => return ("pack entry".into(), "pack entry".into(), Err(error)),
            };
            let checked = raw.map_err(Clone::clone).and_then(|block| {
                let body =
                    pack2::record_body(block, location, kind, loaded.index.version, &loaded.path)?;
                validate_pack_record(loaded.index.version, &id, body, whole_files).map(|_| ())
            });
            (id.to_string(), id.to_string(), checked)
        }
        pack2::RecordRef::File(file) => {
            let file_record = loaded.index.files[file];
            let name = pack2::digest_text(&file_record.file_id);
            let chunk = StoreObjectId::ChunkRaw(
                ChunkId::parse(pack2::digest_text(&file_record.chunk_id))
                    .unwrap_or_else(|_| unreachable!("a 32-byte digest is a ChunkId")),
            )
            .to_string();
            let checked = (|| {
                let block = raw.map_err(Clone::clone)?;
                let body = pack2::record_body(
                    block,
                    file_record.location,
                    FILE_KIND,
                    loaded.index.version,
                    &loaded.path,
                )?;
                let (file_id, chunk_id) = loaded.alias_ids(file)?;
                validate_file_record_chunk(chunk_id, body, file_record.recipe)?;
                if FileId::from_bytes(body) != file_id {
                    return Err(pack2::pack2_corruption(
                        &loaded.path,
                        "file record bytes differ from its FileId",
                    ));
                }
                loaded.alias_manifest_digest(file).map(|_| ())
            })();
            (chunk, format!("file {name}"), checked)
        }
    }
}

// A whole file is one record of its pack: its largest size is a record's.
const _: () = assert!(layrs_core::scm::WHOLE_MAX_BYTES as usize <= pack2::MAX_RECORD_BYTES);

/// A file record's body as its chunk: named in the file domain for a
/// `whole` record (council s13 Q5), else as any raw chunk.
fn validate_file_record_chunk(
    chunk_id: ChunkId,
    body: &[u8],
    recipe: Recipe,
) -> CasResult<CanonicalObject> {
    let id = StoreObjectId::ChunkRaw(chunk_id);
    if recipe != Recipe::Whole {
        return validate_stored_bytes(&id, body, false);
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

fn empty_builder() -> Pack2Builder {
    // Only replaces a builder being finished; never written.
    Pack2Builder::start(&mut io::sink(), false).unwrap_or_else(|_| unreachable!("sink never fails"))
}

fn open_pack(
    staging: &PinnedDirectory,
    staging_dir: &Path,
    lease: StagingLease,
    whole_files: bool,
    history: bool,
) -> CasResult<OpenPack> {
    let (file, path) = create_staging_pack(staging, staging_dir)?;
    let mut sink = PackSink::File {
        file,
        _lease: Some(lease),
    };
    let builder = Pack2Builder::start_for(&mut sink, whole_files, history)
        .map_err(|error| io_error("write CAS pack", &path, error))?;
    Ok(OpenPack {
        sink,
        path,
        builder,
        published: false,
        inline_limit: 0,
    })
}

/// A new staging file for a pack.
fn create_staging_pack(
    staging: &PinnedDirectory,
    staging_dir: &Path,
) -> CasResult<(PinnedFile, PathBuf)> {
    let mut last_error = None;
    for _ in 0..64 {
        let name = staging_name();
        match staging.create_file(OsStr::new(&name)) {
            Ok(file) => return Ok((file, staging_dir.join(&name))),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(io_error("create CAS pack", staging_dir, error)),
        }
    }
    Err(io_error(
        "allocate CAS pack",
        staging_dir,
        last_error.unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "collision")),
    ))
}

#[cfg(test)]
mod recent_block_tests {
    use super::{RECENT_BLOCKS, RECENT_BYTES, RecentBlocks};
    use std::sync::Arc;

    /// Council s31 r2: a check is recorded only on the buffer that was
    /// hashed, not on other bytes cached under the same key meanwhile.
    #[test]
    fn a_check_marks_only_the_buffer_it_hashed() {
        let hashed = Arc::new(vec![1_u8; 8]);
        let replaced = Arc::new(vec![1_u8; 8]);
        let mut recent = RecentBlocks::default();
        recent.insert((0, 7), Arc::clone(&replaced), None);
        recent.mark_checked((0, 7), &hashed, true);
        assert_eq!(recent.get((0, 7)).unwrap().1, None);
        recent.mark_checked((0, 7), &replaced, false);
        assert_eq!(recent.get((0, 7)).unwrap().1, Some(false));
        recent.insert((0, 8), Arc::clone(&hashed), None);
        recent.mark_checked((0, 8), &hashed, true);
        assert_eq!(recent.get((0, 8)).unwrap().1, Some(true));
    }

    /// Council s34: up to `RECENT_BLOCKS` small blocks stay (a whole
    /// checkout of 16 KiB blocks in random order), the bytes stay within
    /// `RECENT_BYTES`, the oldest leave first, the newest always stays, and
    /// a block kept already is not kept twice.
    #[test]
    fn recent_blocks_keep_many_small_blocks_within_their_bytes() {
        let mut recent = RecentBlocks::default();
        for block in 0..RECENT_BLOCKS as u32 {
            recent.insert((0, block), Arc::new(vec![0; 16 * 1024]), None);
        }
        assert!((0..RECENT_BLOCKS as u32).all(|block| recent.get((0, block)).is_some()));
        recent.insert((0, 0), Arc::new(vec![1; 16 * 1024]), Some(true));
        assert_eq!(recent.get((0, 0)).unwrap().1, None);
        recent.insert((1, 0), Arc::new(vec![0; 16 * 1024]), None);
        assert!(recent.get((0, 0)).is_none());
        assert!(recent.get((0, 1)).is_some());
        assert_eq!(recent.order.len(), RECENT_BLOCKS);
        let large = RECENT_BYTES / 4 + 1;
        for block in 0..4 {
            recent.insert((2, block), Arc::new(vec![0; large]), None);
        }
        assert!(recent.bytes <= RECENT_BYTES);
        assert!(recent.get((2, 3)).is_some() && recent.get((2, 0)).is_none());
        recent.insert((3, 0), Arc::new(vec![0; RECENT_BYTES + 1]), None);
        assert!(recent.get((3, 0)).is_some());
        assert_eq!(recent.order.len(), 1);
    }

    /// Council s34: blocks past 256 KiB join the recent blocks only as
    /// blocks of Trees of packs v4; packs v1 to v3 keep their bound.
    #[test]
    fn only_tree_blocks_of_packs_v4_are_kept_past_the_shared_bound() {
        use super::{
            CLUSTER_BLOCK, RECENT_BLOCK_MAX, RECENT_TREE_BLOCK_MAX, TREE_CLUSTER_BLOCK,
            kept_in_recent, pack2,
        };
        use layrs_store::scm::StoreObjectKind;
        let tree = pack2::kind_code(StoreObjectKind::Tree);
        let chunk = pack2::kind_code(StoreObjectKind::ChunkRaw);
        let block = |kind: u8, len: usize| {
            let mut raw = vec![0_u8; len];
            raw[0] = kind;
            raw
        };
        let v4 = pack2::PACK2_VERSION_HISTORY;
        for version in [v4 - 1, v4] {
            assert!(kept_in_recent(version, &block(chunk, CLUSTER_BLOCK)));
            assert!(kept_in_recent(version, &block(chunk, RECENT_BLOCK_MAX)));
            assert!(!kept_in_recent(
                version,
                &block(chunk, RECENT_BLOCK_MAX + 1)
            ));
            assert!(!kept_in_recent(
                version,
                &block(tree, RECENT_TREE_BLOCK_MAX + 1)
            ));
        }
        assert!(!kept_in_recent(v4 - 1, &block(tree, TREE_CLUSTER_BLOCK)));
        assert!(kept_in_recent(v4, &block(tree, TREE_CLUSTER_BLOCK)));
        assert!(kept_in_recent(v4, &block(tree, RECENT_TREE_BLOCK_MAX)));
    }
}

#[cfg(test)]
mod consolidation_tests {
    use super::{
        Budget, bounded_group, candidates_among, consolidation_group, consolidation_group_within,
    };

    fn packs(sizes: &[u64]) -> Vec<(u64, u64, u64, u64, usize)> {
        let mut packs: Vec<_> = sizes
            .iter()
            .enumerate()
            .map(|(position, size)| (*size, 1, 1, *size, position))
            .collect();
        packs.sort_unstable();
        packs
    }

    #[test]
    fn small_packs_merge_geometrically_and_a_lone_tiny_one_blocks_nothing() {
        // The tiny ones; 44 is more than twice their 12: it waits.
        assert_eq!(
            consolidation_group(&packs(&[1220, 88, 44, 4, 4, 4, 44])),
            vec![3, 4, 5]
        );
        // A lone 1 KiB pack below five of 100 KiB: those five merge.
        assert_eq!(
            consolidation_group(&packs(&[1, 100, 100, 100, 100, 100])),
            vec![1, 2, 3, 4, 5]
        );
        // Sizes too far apart: nothing.
        assert!(consolidation_group(&packs(&[1, 10, 100, 1000])).is_empty());
    }

    #[test]
    fn a_group_stays_within_half_the_reader_limits() {
        let half = crate::scm_v1::cas::pack2::MAX_PACK_ENTRIES / 2;
        let packs = vec![
            (10, half - 1, 1, 10, 0),
            (10, 2, 1, 10, 1),
            (11, 1, 1, 11, 2),
        ];
        // The first two would exceed the entries limit: the second and
        // third form the group.
        assert_eq!(consolidation_group(&packs), vec![1, 2]);
    }

    /// A rewrite costs per record (council s36): a batch rewrites at most
    /// `QUICK_REWRITE_RECORDS` records, and a geometric group rewrites a
    /// pack past them only once the others hold half its records. A pack of
    /// 99,000 files waits beside packs of a few wide Trees, smaller or
    /// larger on disk.
    #[test]
    fn a_group_is_balanced_in_records_and_a_batch_rewrites_few() {
        let mib = 1024 * 1024;
        let import = (8 * mib, 99_000, 1, 8 * mib, 0);
        // Tails smaller, then larger on disk than the import.
        let small = vec![(mib, 10, 1, mib, 1), (mib, 10, 1, mib, 2), import];
        assert_eq!(
            consolidation_group_within(&small, Budget::MAINTENANCE),
            vec![1, 2]
        );
        let large = vec![import, (10 * mib, 200, 1, 10 * mib, 1)];
        assert!(consolidation_group_within(&large, Budget::MAINTENANCE).is_empty());
        // Small packs of few records, half its size on disk: still not.
        let half = vec![
            (3 * mib, 10, 1, 3 * mib, 1),
            (3 * mib, 10, 1, 3 * mib, 2),
            (3 * mib, 10, 1, 3 * mib, 3),
            import,
        ];
        assert_eq!(
            consolidation_group_within(&half, Budget::MAINTENANCE),
            vec![1, 2, 3]
        );
        // Alternating densities (council s37): stopping at the first
        // imbalance found no group; skipping it, the dense packs group, then
        // the sparse ones join a group they no longer unbalance.
        let alternating: Vec<_> = [20_000, 100, 20_000, 100, 20_000, 100]
            .into_iter()
            .enumerate()
            .map(|(position, records)| {
                let size = mib + position as u64 * mib / 10;
                (size, records, 1, size, position)
            })
            .collect();
        assert_eq!(
            consolidation_group_within(&alternating, Budget::MAINTENANCE),
            vec![0, 2, 3, 4, 5]
        );
        // Once the others hold half its records, maintenance takes it.
        let grown = vec![import, (10 * mib, 50_000, 1, 10 * mib, 1)];
        assert_eq!(
            consolidation_group_within(&grown, Budget::MAINTENANCE),
            vec![0, 1]
        );
        // A batch's own consolidation leaves it to maintenance.
        assert!(consolidation_group(&grown).is_empty());
        // Below the bound, records never hold a group back.
        let lopsided = vec![(mib, 1, 1, mib, 0), (mib, 9_000, 1, mib, 1)];
        assert_eq!(consolidation_group(&lopsided), vec![0, 1]);
        let few = vec![(mib, 9_000, 1, mib, 0), (mib, 9_000, 1, mib, 1)];
        assert!(consolidation_group(&few).is_empty());
        assert_eq!(
            consolidation_group_within(&few, Budget::MAINTENANCE),
            vec![0, 1]
        );
    }

    /// Inline packs merge whatever records they hold (council s37): the
    /// inline limit bounds them, and nothing else would merge them.
    #[test]
    fn inline_packs_of_many_records_still_merge() {
        let inline: Vec<_> = (0..8)
            .map(|p| (64 * 1024, 9_000, 1, 64 * 1024, p))
            .collect();
        assert_eq!(
            candidates_among(&inline, &[], 0),
            (0..8).collect::<Vec<_>>()
        );
    }

    /// With twice the trigger's pack files, a batch takes a group past
    /// the record bound (council s37): with no maintenance running, the
    /// pack count stays bounded.
    #[test]
    fn many_pack_files_lift_a_batch_record_bound() {
        let mib = 1024 * 1024;
        let files: Vec<_> = (0..12).map(|p| (mib, 10_000, 1, mib, p)).collect();
        assert!(candidates_among(&[], &files[..6], 6).is_empty());
        assert!(candidates_among(&[], &files[..11], 11).is_empty());
        assert!(candidates_among(&[], &files, 12).len() >= 2);
    }

    #[test]
    fn an_inline_group_stays_within_the_byte_budget() {
        let mib = 1024 * 1024;
        // 40 + 40 MiB exceeds 64 MiB: the large tier waits, the small one
        // above it still merges.
        assert!(consolidation_group(&packs(&[40 * mib, 40 * mib])).is_empty());
        assert_eq!(
            consolidation_group(&packs(&[40 * mib, 40 * mib, mib, mib, mib])),
            vec![2, 3, 4]
        );
        // The group stops at the budget: 30 + 30 fits, the third does not.
        assert_eq!(
            consolidation_group(&packs(&[30 * mib, 30 * mib, 30 * mib])),
            vec![0, 1]
        );
        // Compressible content is bounded by what it decompresses to:
        // three 1 MiB packs of 100 MiB each exceed 256 MiB at the third.
        let compressible: Vec<_> = (0..3).map(|p| (mib, 1, 1, 100 * mib, p)).collect();
        assert_eq!(consolidation_group(&compressible), vec![0, 1]);
    }

    #[test]
    fn an_inline_merge_stays_within_the_same_budgets() {
        let (kib, mib) = (1024, 1024 * 1024);
        // Eight inline packs of 64 KiB, each 64 MiB decompressed: four fit
        // the 256 MiB decompressed budget (council s8 r2).
        let inline: Vec<_> = (0..8).map(|p| (64 * kib, 1, 1, 64 * mib, p)).collect();
        assert_eq!(bounded_group(&inline, false), vec![0, 1, 2, 3]);
        // The smallest pack alone over the decompressed budget is skipped:
        // the eight after it still merge (council s8 r3).
        let mut blocked = vec![(kib, 1, 1, 300 * mib, 0)];
        blocked.extend((1..9).map(|p| (2 * kib, 1, 1, kib, p)));
        assert_eq!(bounded_group(&blocked, false), (1..9).collect::<Vec<_>>());
        // Without the geometric rule, sizes far apart still merge.
        let mixed = vec![(1, 1, 1, 1, 0), (10, 1, 1, 10, 1), (1000, 1, 1, 1000, 2)];
        assert_eq!(bounded_group(&mixed, false), vec![0, 1, 2]);
        assert_eq!(bounded_group(&mixed, true), vec![0]);
    }

    /// The trigger asks for a group that fits, not a count of packs: six
    /// pack files above the budgets wait for maintenance instead of making
    /// every batch reopen the CAS to find nothing (council s17, B2a).
    #[test]
    fn a_consolidation_is_due_only_when_a_group_fits() {
        let mib = 1024 * 1024;
        let files = |sizes: &[u64]| -> Vec<(u64, u64, u64, u64, usize)> {
            sizes
                .iter()
                .enumerate()
                .map(|(position, size)| (*size, 1, 1, *size, position))
                .collect()
        };
        let none: Vec<(u64, u64, u64, u64, usize)> = Vec::new();
        // Six tiers of 40 MiB: no two fit 64 MiB.
        let large = files(&[40 * mib; 6]);
        assert!(candidates_among(&none, &large, 6).is_empty());
        // Six small pack files: a group.
        let small = files(&[mib; 6]);
        assert_eq!(candidates_among(&none, &small, 6).len(), 6);
        // Five are not enough, whatever their sizes.
        assert!(candidates_among(&none, &files(&[mib; 5]), 5).is_empty());
        // Eight inline packs merge whatever the pack files.
        let inline: Vec<_> = (0..8).map(|p| (1024, 1, 1, 1024, p)).collect();
        assert_eq!(candidates_among(&inline, &large, 6).len(), 8);
    }
}
