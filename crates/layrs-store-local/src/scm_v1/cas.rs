//! Native SCM V1 content-addressed storage.
//!
//! This module installs immutable bytes only. Space admission and mutable
//! database references are deliberately handled by higher layers after every
//! required object has been installed successfully.

use super::layout::{NativeStoreAudit, NativeStoreExclusive, NativeStoreLayout, NativeStoreOpen};
use crate::layout::reject_reparse_components;
use crate::secure_fs::{PinnedDirectory, PinnedFile};
use layrs_core::scm::{
    Chunk, ChunkId, ConflictId, FileManifest, FileManifestId, RepositoryView, RepositoryViewId,
    Step, StepId, Symlink, SymlinkId, Tombstone, TombstoneId, Tree, TreeId, canonical_json,
};
use layrs_store::scm::{CanonicalConflict, CanonicalObject, StoreObjectId, StoreObjectKind};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

mod audit;
mod batch;
mod candidates;
mod catalog;
mod codec;
mod consolidate;
mod durability;
mod error;
pub(crate) mod keys;
mod loaded_pack;
mod location;
mod loose;
mod pack;
mod pack_writer;
mod paths;
mod put_ordered;
mod scrub;
mod staging;
mod value_codec;
mod writer;

use batch::*;
use candidates::*;
use catalog::*;
use codec::*;
use consolidate::*;
use durability::*;
use error::*;
use loaded_pack::*;
use pack_writer::*;
use paths::*;
use staging::*;
use value_codec::*;

pub(crate) use audit::Audited;
pub(crate) use batch::{FileRecordPlan, HistoryPut, LooseInstall, PackPublication};
pub(crate) use candidates::{AddedPack, Budget, Candidates};
pub(crate) use catalog::{
    DurableHorizon, HistoryBounds, Placement, RegisteredCatalog, RegisteredPack, SpaceAdmissions,
    bit, check_bitmap, decode_history_record, set_bit,
};
pub(crate) use consolidate::{
    BuiltPack, ConsolidatedPack, Consolidation, ConsolidationFailure, Identity,
};
pub use error::{CasError, CasFaultInjector, CasFaultPoint, CasResult};
pub use location::CasLocation;
pub(crate) use pack::{
    FILE_KIND, OBSERVATION_KIND, OPERATION_KIND, digest_text, hex, history_key, identity_of,
    is_history_code, kind_code, kind_of_code, raw_digest,
};
pub(crate) use paths::{kind_name, parse_kind, valid_object_id};
pub use put_ordered::{InstallOutcome, PutItem};
pub use scrub::{CasScrubIssue, CasScrubReport};
pub use writer::NativeCasWriter;

const OBJECTS_DIR: &str = "objects";
const STAGING_DIR: &str = "staging";
const PACKS_DIR: &str = "packs";
const ENVELOPE_VERSION: &str = "layrs.cas-envelope.v1";
const IO_BUFFER_SIZE: usize = 64 * 1024;

#[derive(Clone)]
pub struct NativeCas {
    root: PathBuf,
    /// The Store this view was opened for: a scrub reopening the database
    /// authenticates it.
    store_id: layrs_core::scm::StoreId,
    root_identity: String,
    objects_dir: PathBuf,
    staging_dir: PathBuf,
    faults: Arc<dyn CasFaultInjector>,
    /// The objects directory pinned by the last full path check. Reads stay
    /// bound to it (as the Store's SQLite handle stays bound to its database)
    /// and its path is checked from the volume root again now and then;
    /// staging and publication always pin again.
    read_pin: Arc<Mutex<Option<ReadPin>>>,
    /// Set for the duration of a `put_ordered` batch: how the whole batch is
    /// made durable at its end instead of object by object.
    batch: Arc<Mutex<Option<BatchState>>>,
    /// The registered packs and loose objects of this view's SQLite snapshot
    /// (the Store's read connection, or the snapshot a writer took under its
    /// exclusive lock). `None` for a view opened without it (`open_lazy`),
    /// which refuses every content operation of its own.
    catalog: Option<Arc<RegisteredCatalog>>,
    /// The pack and loose objects of the running batch.
    pack_batch: Arc<Mutex<Option<PackBatch>>>,
}

/// Read-only CAS view created exclusively from a native audit capability.
#[derive(Debug, Clone)]
pub struct NativeCasAudit {
    cas: NativeCas,
}

impl NativeCasAudit {
    pub(crate) fn into_inner(self) -> NativeCas {
        self.cas
    }

    pub fn objects_dir(&self) -> &Path {
        self.cas.objects_dir()
    }

    pub fn object_path(&self, object_id: &StoreObjectId) -> CasResult<PathBuf> {
        self.cas.object_path(object_id)
    }

    pub fn contains(&self, object_id: &StoreObjectId) -> CasResult<bool> {
        self.cas.contains(object_id)
    }

    pub fn read(&self, object_id: &StoreObjectId) -> CasResult<CanonicalObject> {
        self.cas.read(object_id)
    }

    pub fn verify(&self, object_id: &StoreObjectId) -> CasResult<()> {
        self.cas.verify(object_id)
    }

    pub fn locate(&self, object_id: &StoreObjectId) -> CasResult<Option<CasLocation>> {
        self.cas.locate(object_id)
    }

    /// Streams and verifies one Chunk through the same pinned, no-follow file
    /// handle. The callback never observes bytes from a path reopened after
    /// validation.
    pub fn stream_verified_chunk(
        &self,
        chunk_id: &ChunkId,
        consume: impl FnMut(&[u8]),
    ) -> CasResult<u64> {
        self.cas.stream_verified_chunk(chunk_id, consume)
    }
}

impl fmt::Debug for NativeCas {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeCas")
            .field("root", &self.root)
            .field("objects_dir", &self.objects_dir)
            .field("staging_dir", &self.staging_dir)
            .finish_non_exhaustive()
    }
}

impl NativeCas {
    pub fn open(store: &NativeStoreOpen) -> CasResult<Self> {
        Self::with_fault_injector(store, Arc::new(NoFaults))
    }

    /// Opens a read-only CAS view under an authenticated audit capability.
    pub fn open_audit(store: &NativeStoreAudit) -> CasResult<NativeCasAudit> {
        let mut cas =
            Self::open_layout(store.layout(), store.store_id(), Arc::new(NoFaults), None)?;
        let connection = store
            .try_connection()
            .map_err(|error| catalog_connection_error(store.layout(), error))?;
        // Audits read the metadata on disk now, never the process cache.
        cas.catalog = Some(Arc::new(RegisteredCatalog::load_fresh(&connection, &cas)?));
        Ok(NativeCasAudit { cas })
    }

    /// The registered catalog of this view's snapshot; an error for a view
    /// opened without one.
    pub(crate) fn catalog(&self) -> CasResult<&Arc<RegisteredCatalog>> {
        self.catalog.as_ref().ok_or_else(|| {
            io_error(
                "read CAS",
                &self.root,
                io::Error::other("this CAS view has no registered catalog"),
            )
        })
    }

    /// For a bulk read through this view (a Room's population): its
    /// catalog keeps the pack files it reads open until the hold is dropped,
    /// instead of opening one per block.
    pub fn hold_pack_files(&self) -> CasResult<PackFileHold> {
        Ok(PackFileHold(self.catalog()?.hold_pack_files()))
    }

    /// Opens CAS maintenance under an already-acquired exclusive Store
    /// capability. This does not create or repair any path.
    pub fn open_exclusive(store: &NativeStoreExclusive) -> CasResult<NativeCasWriter<'_>> {
        NativeCasWriter::open(store)
    }

    pub fn with_fault_injector(
        store: &NativeStoreOpen,
        faults: Arc<dyn CasFaultInjector>,
    ) -> CasResult<Self> {
        let mut cas = Self::open_store(store, faults)?;
        cas.catalog = Some(cas.store_catalog(store)?);
        Ok(cas)
    }

    /// A view of a Ready Store without its catalog: the SCM reader loads that
    /// catalog only when it first needs content (`store_catalog`), so a
    /// command that reads none (a clean `status`) never pays for it.
    pub(crate) fn open_lazy(store: &NativeStoreOpen) -> CasResult<Self> {
        if let Some(view) = store.cas_view().get() {
            store
                .verify_filesystem_identity()
                .map_err(|error| io_error("verify Store binding", store.layout().root(), error))?;
            return Ok(view.session_copy());
        }
        let view = Self::open_store(store, Arc::new(NoFaults))?;
        Ok(store.cas_view().get_or_init(|| view).session_copy())
    }

    /// Another view of the same validated session: shared read pins and
    /// catalog; its own (empty) write state.
    fn session_copy(&self) -> Self {
        Self {
            batch: Arc::default(),
            pack_batch: Arc::default(),
            ..self.clone()
        }
    }

    fn open_store(store: &NativeStoreOpen, faults: Arc<dyn CasFaultInjector>) -> CasResult<Self> {
        store
            .verify_filesystem_identity()
            .map_err(|error| io_error("verify Store binding", store.layout().root(), error))?;
        let cas = Self::open_layout(
            store.layout(),
            store.store_id(),
            faults,
            store.bound_root_identity(),
        )?;
        store
            .verify_filesystem_identity()
            .map_err(|error| io_error("verify Store binding", store.layout().root(), error))?;
        Ok(cas)
    }

    /// A hold on `store`'s catalog for a bulk read (`hold_pack_files`).
    pub(crate) fn hold_store_pack_files(&self, store: &NativeStoreOpen) -> CasResult<PackFileHold> {
        Ok(PackFileHold(self.store_catalog(store)?.hold_pack_files()))
    }

    /// The registered catalog of `store`'s immutable snapshot, loaded once
    /// per open Store.
    pub(crate) fn store_catalog(
        &self,
        store: &NativeStoreOpen,
    ) -> CasResult<Arc<RegisteredCatalog>> {
        if let Some(catalog) = store.registered_catalog().get() {
            return Ok(Arc::clone(catalog));
        }
        let connection = store
            .connection()
            .map_err(|error| catalog_connection_error(store.layout(), error))?;
        let loaded = Arc::new(RegisteredCatalog::load(&connection, self)?);
        drop(connection);
        Ok(Arc::clone(
            store.registered_catalog().get_or_init(|| loaded),
        ))
    }

    /// A view without a catalog. `bound`, for a session whose root is already
    /// pinned (its identity, rechecked by the caller): the root is not pinned
    /// again, and a Ready Store whose boundaries this process validated in
    /// full is not walked for reparse points again.
    fn open_layout(
        layout: &NativeStoreLayout,
        store_id: &layrs_core::scm::StoreId,
        faults: Arc<dyn CasFaultInjector>,
        bound: Option<String>,
    ) -> CasResult<Self> {
        let root = layout.root().to_path_buf();
        let root_identity = match bound {
            Some(identity) => identity,
            None => PinnedDirectory::open(&root)
                .map_err(|error| io_error("pin CAS root", &root, error))?
                .identity_token(),
        };
        let objects_dir = layout.objects_dir().to_path_buf();
        let staging_dir = layout.staging_dir().to_path_buf();
        let validated = super::layout::ready_boundaries_validated(&root);
        for directory in [&root, &objects_dir, &staging_dir] {
            // Each must still be a regular directory; only the walk of every
            // ancestor is skipped once validated.
            if !validated {
                reject_reparse_components(directory)
                    .map_err(|error| io_error("validate CAS directory", directory, error))?;
            }
            let metadata = fs::symlink_metadata(directory)
                .map_err(|error| io_error("inspect CAS directory", directory, error))?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(io_error(
                    "validate CAS directory",
                    directory,
                    io::Error::new(io::ErrorKind::InvalidData, "expected a regular directory"),
                ));
            }
        }
        Ok(Self {
            root,
            store_id: store_id.clone(),
            objects_dir,
            staging_dir,
            root_identity,
            faults,
            read_pin: Arc::default(),
            batch: Arc::default(),
            catalog: None,
            pack_batch: Arc::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn objects_dir(&self) -> &Path {
        &self.objects_dir
    }

    pub fn staging_dir(&self) -> &Path {
        &self.staging_dir
    }

    pub fn object_path(&self, object_id: &StoreObjectId) -> CasResult<PathBuf> {
        Ok(self.objects_dir.join(object_relative_path(object_id)?))
    }

    /// Whether some copy is registered. Presence is not content proof.
    pub fn contains(&self, object_id: &StoreObjectId) -> CasResult<bool> {
        self.catalog()?.contains(object_id)
    }

    /// The first registered copy of `object_id` that verifies.
    pub fn read(&self, object_id: &StoreObjectId) -> CasResult<CanonicalObject> {
        self.read_registered(self.catalog()?, object_id)
    }

    /// Verifies one object through its first sound registered copy.
    pub fn verify(&self, object_id: &StoreObjectId) -> CasResult<()> {
        self.read(object_id).map(|_| ())
    }

    /// Where the first registered copy of `object_id` is, from metadata.
    pub fn locate(&self, object_id: &StoreObjectId) -> CasResult<Option<CasLocation>> {
        self.catalog()?.locate(self, object_id)
    }

    /// `read` through `catalog` (a view's own, or a transaction's).
    pub(crate) fn read_registered(
        &self,
        catalog: &RegisteredCatalog,
        object_id: &StoreObjectId,
    ) -> CasResult<CanonicalObject> {
        catalog
            .read(self, object_id)?
            .ok_or_else(|| CasError::NotFound {
                kind: object_id.kind(),
                id: object_id.to_string(),
            })
    }

    /// Streams one verified Chunk. A pack member is verified before the
    /// callback sees it; a separate file is streamed and verified as it is
    /// read, so its failure is final.
    pub fn stream_verified_chunk(
        &self,
        chunk_id: &ChunkId,
        mut consume: impl FnMut(&[u8]),
    ) -> CasResult<u64> {
        self.catalog()?.stream_chunk(self, chunk_id, &mut consume)
    }

    fn hit(&self, point: CasFaultPoint) -> CasResult<()> {
        self.faults
            .check(point)
            .map_err(|message| CasError::InjectedFault { point, message })
    }
}

/// A bulk read's hold on a catalog's pack files
/// (`NativeCas::hold_pack_files`): they stay open until it is dropped.
pub struct PackFileHold(CatalogHold);

impl PackFileHold {
    /// Whether this hold is on `cas`'s catalog.
    pub fn holds(&self, cas: &NativeCas) -> bool {
        cas.catalog
            .as_ref()
            .is_some_and(|catalog| self.0.holds(catalog))
    }
}

/// The kinds that hold file content.
pub(crate) fn is_content(kind: StoreObjectKind) -> bool {
    matches!(
        kind,
        StoreObjectKind::ChunkRaw | StoreObjectKind::FileManifest
    )
}

#[cfg(any(test, feature = "test-support"))]
pub use catalog::blocks_read_on_this_thread;
#[cfg(any(test, feature = "test-support"))]
pub use loaded_pack::forget_loaded_packs;
#[cfg(any(test, feature = "test-support"))]
pub use pack::set_history_key_bytes;

/// Test support: how many pack files `cas`'s catalog keeps open now
/// (`NativeCas::hold_pack_files`).
#[cfg(any(test, feature = "test-support"))]
pub fn held_pack_files(cas: &NativeCas) -> usize {
    cas.catalog
        .as_ref()
        .map_or(0, |catalog| catalog.held_pack_count())
}
