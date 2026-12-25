//! The native repository: each batch is applied in one exclusive Store session
//! and one transaction, and each read opens the Store for itself.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use layrs_core::scm::{
    ActorId, Chunk, ChunkId, ConflictId, DeviceId, FileId, FileManifest, FileManifestId, Layer,
    LayerId, Marker, MarkerId, ObservationId, Operation, OperationId, ProofId, Release, ReleaseId,
    ReleasePublication, ReleasePublicationId, RepositoryView, RepositoryViewId, Space, SpaceId,
    Step, StepId, StepObservation, StoreId, Symlink, SymlinkId, Tombstone, TombstoneId, Tree,
    TreeId, Worktree, WorktreeId, canonical_json,
};
use layrs_store::scm::{
    ApplyBatchOutcome, CanonicalConflict, CanonicalObject, CurrentRepositoryView, EntityRecord,
    FileAvailability, Result, ScmReader, ScmRepository, StoreError, StoreMutation, StoreObjectId,
    WriteBatch,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use super::acquisition::{SHORT_WAIT, acquire};

use super::cas::{
    CasFaultInjector, CasFaultPoint, DurableHorizon, NativeCasWriter, PackPublication, PutItem,
    RegisteredCatalog,
};
use super::recovery::{self, RecoveryLease};
use super::write_batch::{
    ApplyBatchReceipt, RepositoryFaultInjector, RepositoryFaultPoint, no_faults,
};
use super::{
    CompositeAdmissionResolver, InstallOutcome, NativeCas, NativeScmReader, NativeStoreExclusive,
    NativeStoreOpen, NativeTransactionalScmReader, open, open_exclusive, write_batch,
};

mod entities;
mod history;
mod mutations;
#[cfg(any(test, feature = "test-support"))]
mod planting;
mod publication;
mod receipts;
mod streaming;
mod transaction;
pub(super) use mutations::precheck as precheck_mutations;
#[cfg(any(test, feature = "test-support"))]
pub use planting::plant_records;
pub(super) use publication::whole_external_chunks;
pub(super) use receipts::read_receipt;
pub(super) use streaming::preflight as streaming_preflight;
use transaction::BatchTransaction;

/// Path-owned native repository. Store capabilities are deliberately short lived:
/// reads take a shared capability and each write takes one exclusive capability.
pub struct NativeScmRepository {
    root: PathBuf,
    faults: Arc<dyn RepositoryFaultInjector>,
    cas_faults: Arc<dyn CasFaultInjector>,
    expected_identity: Option<String>,
    expected_metadata_identity: Option<String>,
    expected_store_id: Option<StoreId>,
    acquisition_budget: Duration,
}

fn wall_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Lets a batch move the Worktree whose checkout write a journal covers, and
/// completes that journal in the batch's own transaction: both commit, or
/// neither.
pub(crate) struct JournalPermit<'c> {
    pub lease: &'c RecoveryLease,
    /// The lease clock, read when the journal completes.
    pub clock: &'c dyn Fn() -> Result<i64>,
}

/// The exclusive Store session that applies a batch.
pub(crate) struct BatchSession {
    // Dropped in this order: the writer checkpoints its WAL before the Store's
    // lock is released.
    pub writer: Connection,
    pub store: NativeStoreExclusive,
    /// When the Store was taken, on the lease clock.
    pub locked_at_ms: i64,
    /// Whether the batch was validated in this session, for its journal: it is
    /// not validated again, since no other writer could run meanwhile.
    pub validated: bool,
}

struct NoCasFaults;
impl CasFaultInjector for NoCasFaults {
    fn check(&self, _point: CasFaultPoint) -> std::result::Result<(), String> {
        Ok(())
    }
}

/// Where a batch's guard runs: with the exclusive Store held, before the
/// CAS installation, then right before COMMIT once the batch is validated
/// (`replay`: it was applied earlier, nothing new commits).
#[derive(Clone, Copy, Debug)]
pub(crate) enum GuardPoint {
    BeforeInstall,
    BeforeCommit { replay: bool },
}

impl NativeScmRepository {
    /// Filesystem-only optimistic guard, executed with the exclusive Store held
    /// before CAS installation and immediately before COMMIT. It must not reopen
    /// this Store or acquire another Store capability.
    pub fn apply_batch_guarded(
        &mut self,
        batch: &WriteBatch,
        guard: impl FnMut() -> Result<()>,
    ) -> Result<ApplyBatchOutcome> {
        self.apply_batch_with_chunks_guarded(
            batch,
            &[],
            |_| unreachable!("no external chunks"),
            guard,
        )
    }

    /// `apply_batch_with_chunks`, under the guard of `apply_batch_guarded`.
    pub fn apply_batch_with_chunks_guarded(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        mut guard: impl FnMut() -> Result<()>,
    ) -> Result<ApplyBatchOutcome> {
        self.apply_chunked(batch, chunks, read_chunk, |_| guard(), SHORT_WAIT, None)
    }

    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_fault_injectors(root, no_faults(), Arc::new(NoCasFaults))
    }

    pub fn with_fault_injector(
        root: impl AsRef<Path>,
        faults: Arc<dyn RepositoryFaultInjector>,
    ) -> Self {
        Self::with_fault_injectors(root, faults, Arc::new(NoCasFaults))
    }

    pub fn with_fault_injectors(
        root: impl AsRef<Path>,
        faults: Arc<dyn RepositoryFaultInjector>,
        cas_faults: Arc<dyn CasFaultInjector>,
    ) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            faults,
            cas_faults,
            expected_identity: None,
            expected_metadata_identity: None,
            expected_store_id: None,
            acquisition_budget: super::acquisition::ordinary_wait(),
        }
    }

    pub fn with_cas_fault_injector(
        root: impl AsRef<Path>,
        cas_faults: Arc<dyn CasFaultInjector>,
    ) -> Self {
        Self::with_fault_injectors(root, no_faults(), cas_faults)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn with_store_identity(mut self, identity: impl Into<String>) -> Self {
        self.expected_identity = Some(identity.into());
        self
    }
    pub fn with_metadata_identity(mut self, identity: impl Into<String>) -> Self {
        self.expected_metadata_identity = Some(identity.into());
        self
    }

    pub fn with_store_id(mut self, store_id: StoreId) -> Self {
        self.expected_store_id = Some(store_id);
        self
    }

    fn validate_store_id(&self, store_id: &StoreId) -> Result<()> {
        if self
            .expected_store_id
            .as_ref()
            .is_some_and(|expected| expected != store_id)
        {
            return Err(native_backend("Store identity changed"));
        }
        Ok(())
    }

    /// `apply_batch_with_chunks` for a journaled checkout write, on the
    /// `session` that validated the batch, when the caller held it.
    pub(crate) fn apply_journaled_batch(
        &mut self,
        permit: &JournalPermit<'_>,
        session: Option<BatchSession>,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
    ) -> Result<ApplyBatchOutcome> {
        let Some(session) = session else {
            return self.apply_chunked(
                batch,
                chunks,
                read_chunk,
                |_| Ok(()),
                SHORT_WAIT,
                Some(permit),
            );
        };
        Self::preflight_batch(batch, chunks)?;
        self.validate_store_id(session.store.store_id())?;
        self.apply_in_session(session, batch, chunks, read_chunk, |_| Ok(()), Some(permit))
    }

    /// `apply_batch_with_chunks`, running `before_commit` once with the
    /// exclusive Store held, after the batch was validated in its own
    /// transaction (admission, CAS expectations) and right before its
    /// COMMIT; an error rolls the transaction back (a fast-forward writes its
    /// folder there, `materialize::direct`). Not run when the batch was
    /// applied earlier (`AlreadyApplied`).
    pub(crate) fn apply_batch_with_chunks_before_commit(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        before_commit: impl FnOnce() -> Result<()>,
    ) -> Result<ApplyBatchOutcome> {
        let mut before_commit = Some(before_commit);
        self.apply_chunked(
            batch,
            chunks,
            read_chunk,
            |point| match (point, before_commit.take()) {
                // A new batch, validated, right before its COMMIT.
                (GuardPoint::BeforeCommit { replay: false }, Some(action)) => action(),
                (_, taken) => {
                    before_commit = taken;
                    Ok(())
                }
            },
            self.acquisition_budget,
            None,
        )
    }

    pub(crate) fn with_short_acquisition(mut self) -> Self {
        self.acquisition_budget = SHORT_WAIT;
        self
    }

    fn hit(&self, point: RepositoryFaultPoint) -> Result<()> {
        self.faults
            .check(point)
            .map_err(|message| StoreError::Backend {
                message: format!("injected repository fault at {point:?}: {message}"),
            })
    }

    fn with_reader<T>(&self, f: impl FnOnce(&NativeScmReader<'_>) -> Result<T>) -> Result<T> {
        let store = open_read_retry(&self.root)?;
        let store = match &self.expected_identity {
            Some(identity) => store
                .with_filesystem_identity(identity)
                .map_err(native_backend)?,
            None => store,
        };
        let store = match &self.expected_metadata_identity {
            Some(identity) => store
                .with_metadata_identity(identity)
                .map_err(native_backend)?,
            None => store,
        };
        self.validate_store_id(store.store_id())?;
        let reader = NativeScmReader::new(&store)?;
        f(&reader)
    }
}

impl ScmRepository for NativeScmRepository {
    fn apply_batch(&mut self, batch: &WriteBatch) -> Result<ApplyBatchOutcome> {
        self.apply_batch_with_chunks(batch, &[], |_| {
            unreachable!("an empty external chunk set has no content callback")
        })
    }
}

impl NativeScmRepository {
    /// Atomically admits metadata and separately prepared, locally readable chunks.
    /// The callback MUST perform local I/O only: one exclusive Store capability
    /// covers all staging and SQL validation/commit. No network may occur here.
    /// Every chunk identity must be bound into the batch digest by an admission.
    /// Failures may leave verified unreferenced CAS files, never partial metadata.
    pub fn apply_batch_with_chunks(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
    ) -> Result<ApplyBatchOutcome> {
        self.apply_chunked(
            batch,
            chunks,
            read_chunk,
            |_| Ok(()),
            self.acquisition_budget,
            None,
        )
    }

    fn apply_chunked(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        mut guard: impl FnMut(GuardPoint) -> Result<()>,
        acquisition_budget: Duration,
        permit: Option<&JournalPermit<'_>>,
    ) -> Result<ApplyBatchOutcome> {
        Self::preflight_batch(batch, chunks)?;
        let store = acquire("repository acceptance", acquisition_budget, || {
            open_exclusive(&self.root)
        })
        .map_err(native_backend)?;
        // From here until COMMIT no other process can take this Store, so
        // none can claim a materialization lease: one valid now stays ours
        // however long the import below takes (a receive of any size).
        let locked_at_ms = wall_time_ms();
        let store = match &self.expected_identity {
            Some(identity) => store
                .with_filesystem_identity(identity)
                .map_err(native_backend)?,
            None => store,
        };
        let store = match &self.expected_metadata_identity {
            Some(identity) => store
                .with_metadata_identity(identity)
                .map_err(native_backend)?,
            None => store,
        };
        self.validate_store_id(store.store_id())?;
        guard(GuardPoint::BeforeInstall)?;
        let session = {
            let _span = crate::perf::span("batch.writer_open");
            BatchSession {
                writer: store.begin_session_writer().map_err(corruption)?,
                store,
                locked_at_ms,
                validated: false,
            }
        };
        self.apply_in_session(session, batch, chunks, read_chunk, guard, permit)
    }

    /// Checks a batch before any Store is taken: budgets and streaming chunk
    /// descriptors. Its order, duplicates, publication coupling and digest are
    /// those `WriteBatch::new` checked: nothing changes a batch after it.
    fn preflight_batch(batch: &WriteBatch, chunks: &[(ChunkId, u64)]) -> Result<()> {
        let _span = crate::perf::span("batch.preflight");
        super::admission::preflight_batch_budgets(batch)?;
        streaming::preflight(batch, chunks)
    }

    /// The batch applied in `session`: its objects are installed, then
    /// everything else is written in one transaction, durable when this
    /// returns.
    fn apply_in_session(
        &self,
        session: BatchSession,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        mut guard: impl FnMut(GuardPoint) -> Result<()>,
        permit: Option<&JournalPermit<'_>>,
    ) -> Result<ApplyBatchOutcome> {
        let BatchSession {
            store,
            locked_at_ms,
            validated,
            writer,
        } = session;
        // A batch that is stale already installs nothing. A replay goes on
        // whatever the current heads: its receipt decides.
        let writer = Mutex::new(writer);
        let replayed = {
            let _span = crate::perf::span("batch.precheck");
            let replayed = receipts::exists(&writer, batch)?;
            if !replayed {
                mutations::precheck(&writer, batch)?;
            }
            store.verify_filesystem_identity().map_err(native_backend)?;
            replayed
        };
        let writer = writer.into_inner().map_err(|_| poisoned())?;
        let cas =
            NativeCasWriter::with_session_writer(&store, Arc::clone(&self.cas_faults), &writer)
                .map_err(cas_backend)?;
        let catalog = Arc::clone(cas.catalog().map_err(cas_backend)?);
        let installed = {
            let _span = crate::perf::span("batch.cas_writer");
            let whole = whole_external_chunks(batch, chunks, &catalog);
            publication::plan_file_records(&cas, &catalog, batch, chunks, &whole)?;
            if !replayed {
                let (records, clock) = history::plan_history(&writer, &cas, &catalog, batch)?;
                cas.plan_history(records, clock).map_err(cas_backend)?;
            }
            self.install(&cas, batch, chunks, &whole, read_chunk)?
        };
        // The pack and loose objects just published and made durable; SQLite
        // registers them in the batch transaction below.
        let publication = cas.take_publication().map_err(cas_backend)?;
        self.hit(RepositoryFaultPoint::AfterAllCas)?;
        self.hit(RepositoryFaultPoint::AfterWriterOpen)?;
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(sql_backend)?;
        self.hit(RepositoryFaultPoint::AfterBeginImmediate)?;
        let writer = Mutex::new(writer);
        let transaction = BatchTransaction {
            repository: self,
            connection: &writer,
            cas: &cas,
            batch,
            permit,
            locked_at_ms,
        };
        let memo_scope = super::admission::memo_scope_of(store.store_id(), store.layout().root());
        let admission = (!validated).then_some(memo_scope);
        let applied = transaction
            .apply(&installed, &publication, admission)
            .and_then(|outcome| {
                store.verify_filesystem_identity().map_err(native_backend)?;
                guard(GuardPoint::BeforeCommit {
                    replay: matches!(outcome, ApplyBatchOutcome::AlreadyApplied { .. }),
                })?;
                store.verify_filesystem_identity().map_err(native_backend)?;
                Ok(outcome)
            });
        let writer = writer.into_inner().map_err(|_| poisoned())?;
        let outcome = match applied {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = writer.execute_batch("ROLLBACK");
                return Err(error);
            }
        };
        writer.execute_batch("COMMIT").map_err(sql_backend)?;
        self.hit(RepositoryFaultPoint::AfterCommit)?;
        // The commit is durable once this checked checkpoint returns, before
        // the caller acts on it.
        super::sqlite::finish_writer(writer, store.layout().sqlite_path()).map_err(corruption)?;
        let budget = cas.consolidation_budget();
        drop(cas);
        self.consolidate(&store, &catalog, &publication, budget);
        Ok(outcome)
    }

    /// Installs the external chunks, read and checked in order, then every
    /// object of the batch. The work is concurrent; outcomes and fault points
    /// come in that order.
    fn install(
        &self,
        cas: &NativeCasWriter<'_>,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        whole: &HashSet<ChunkId>,
        mut read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
    ) -> Result<Vec<InstallOutcome>> {
        let mut external = chunks.iter();
        let mut objects = batch.canonical_objects().iter();
        let mut read_external = |id: &ChunkId, length: u64| {
            let bytes = read_chunk(id)?;
            if bytes.len() as u64 != length {
                return Err(corruption(
                    "external chunk length differs from its descriptor",
                ));
            }
            let chunk = Chunk::verified(id, bytes, whole.contains(id))
                .map_err(|error| corruption(format!("invalid external chunk: {error}")))?;
            Ok(PutItem::Owned(CanonicalObject::ChunkRaw(chunk)))
        };
        let outcomes = cas
            .put_ordered(|| match external.next() {
                Some((id, length)) => Some(read_external(id, *length)),
                None => objects.next().map(|object| Ok(PutItem::Borrowed(object))),
            })?
            .map_err(cas_backend)?;
        for _ in &outcomes {
            self.hit(RepositoryFaultPoint::AfterEachCas)?;
        }
        Ok(outcomes)
    }

    /// Merges small packs when enough of them wait, still under the exclusive
    /// Store. Best effort: a failure changes nothing. Whether it is due is told
    /// from this batch's catalog, without opening the Store again.
    fn consolidate(
        &self,
        store: &NativeStoreExclusive,
        catalog: &RegisteredCatalog,
        publication: &PackPublication,
        budget: super::cas::Budget,
    ) {
        use super::consolidation;
        let added = publication
            .pack
            .as_ref()
            .map(|pack| (pack.image.is_some(), pack.stats));
        let left = || consolidation::left_to_consolidate(store, catalog, added);
        let mut consolidated = 0;
        if left().is_some_and(|left| !left.batch_group(budget).is_empty()) {
            let after_commit = || {
                self.hit(RepositoryFaultPoint::AfterConsolidationCommit)
                    .map_err(|error| error.to_string())
            };
            match consolidation::consolidate_if_due(
                store,
                Arc::clone(&self.cas_faults),
                &after_commit,
            ) {
                Ok(packs) => consolidated = packs,
                Err(_) => crate::perf::count("store.consolidation_failed", 1),
            }
        }
        // A group only maintenance may write, when this batch wrote none: the
        // CLI starts it detached once its command is done.
        if consolidated == 0 && left().is_some_and(|left| left.maintenance_due()) {
            consolidation::note_maintenance_due(store.layout().root());
        }
    }
}

/// Runs one row-writing statement, prepared once per connection.
pub(super) fn run(c: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
    c.prepare_cached(sql)
        .and_then(|mut statement| statement.execute(params))
        .map_err(sql_backend)
}

pub(super) fn json<T: Serialize>(v: &T) -> Result<String> {
    String::from_utf8(canonical_json(v).map_err(|e| StoreError::Serialization {
        message: e.to_string(),
    })?)
    .map_err(|e| StoreError::Serialization {
        message: e.to_string(),
    })
}
fn native_backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend {
        message: e.to_string(),
    }
}
fn corruption(e: impl std::fmt::Display) -> StoreError {
    StoreError::Corruption {
        message: e.to_string(),
    }
}
pub(super) fn open_read_retry(root: &Path) -> Result<NativeStoreOpen> {
    acquire("short repository read", SHORT_WAIT, || open(root)).map_err(native_backend)
}

pub(super) fn open_exclusive_retry(root: &Path) -> Result<NativeStoreExclusive> {
    acquire("short repository write", SHORT_WAIT, || {
        open_exclusive(root)
    })
    .map_err(native_backend)
}
fn cas_backend(e: super::CasError) -> StoreError {
    let message = e.to_string();
    match e {
        super::CasError::InjectedFault { .. } | super::CasError::Io { .. } => {
            StoreError::Backend { message }
        }
        _ => StoreError::Corruption { message },
    }
}
pub(super) fn sql_backend(e: rusqlite::Error) -> StoreError {
    StoreError::Backend {
        message: e.to_string(),
    }
}
fn poisoned() -> StoreError {
    StoreError::Backend {
        message: "SQLite connection mutex poisoned".into(),
    }
}

macro_rules! delegate {($($name:ident($id:ident:$ty:ty)->$out:ty);* $(;)?)=>{$(fn $name(&self,$id:$ty)->Result<$out>{self.with_reader(|r|r.$name($id))})*}}
impl ScmReader for NativeScmRepository {
    fn products_in_space(&self, space: &SpaceId) -> Result<Vec<layrs_core::scm::ObjectId>> {
        self.with_reader(|reader| reader.products_in_space(space))
    }
    fn get_product(
        &self,
        id: &layrs_core::scm::ObjectId,
    ) -> Result<Option<layrs_store::scm::CanonicalProduct>> {
        self.with_reader(|reader| reader.get_product(id))
    }
    delegate! {get_chunk(id:&ChunkId)->Option<Chunk>;get_file_manifest(id:&FileManifestId)->Option<FileManifest>;get_tree(id:&TreeId)->Option<Tree>;get_symlink(id:&SymlinkId)->Option<Symlink>;get_tombstone(id:&TombstoneId)->Option<Tombstone>;get_step(id:&StepId)->Option<Step>;get_repository_view(id:&RepositoryViewId)->Option<RepositoryView>;get_conflict(id:&ConflictId)->Option<CanonicalConflict>;get_space(id:&SpaceId)->Option<Space>;get_layer(id:&LayerId)->Option<Layer>;get_step_observation(id:&ObservationId)->Option<StepObservation>;get_operation(id:&OperationId)->Option<Operation>;get_worktree(id:&WorktreeId)->Option<Worktree>;get_marker(id:&MarkerId)->Option<Marker>;get_release(id:&ReleaseId)->Option<Release>;get_release_publication(id:&ReleasePublicationId)->Option<ReleasePublication>;file_availability(id:&FileId)->FileAvailability;store_exists(id:&StoreId)->bool;conflict_exists(id:&ConflictId)->bool;actor_exists(id:&ActorId)->bool;device_exists(id:&DeviceId)->bool;current_repository_view(id:&SpaceId)->Option<CurrentRepositoryView>;operation_heads(id:&SpaceId)->Vec<OperationId>;initializer_in_space(id:&SpaceId)->Option<Operation>;worktree_active_operation(id:&WorktreeId)->Option<OperationId>;}
    fn object_admitted_to_space(&self, o: &StoreObjectId, s: &SpaceId) -> Result<bool> {
        self.with_reader(|r| r.object_admitted_to_space(o, s))
    }
    fn is_step_ancestor(&self, a: &StepId, d: &StepId) -> Result<bool> {
        self.with_reader(|r| r.is_step_ancestor(a, d))
    }
    fn operation_reaches_step(&self, o: &OperationId, s: &StepId) -> Result<bool> {
        self.with_reader(|r| r.operation_reaches_step(o, s))
    }
    fn proof_in_space(&self, p: &ProofId, s: &SpaceId) -> Result<bool> {
        self.with_reader(|r| r.proof_in_space(p, s))
    }
}

#[cfg(test)]
mod before_commit_tests {
    use super::*;
    use std::cell::Cell;

    /// The folder write of a fast-forward runs once, for the batch's first
    /// application only: a replay never writes the folder.
    #[test]
    fn a_replayed_batch_never_runs_before_commit() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "layrs-before-commit-{}-{nonce}",
            std::process::id()
        ));
        let id = layrs_core::scm::StoreId::parse(format!("store:replay-{nonce}")).unwrap();
        drop(super::super::init(&root, id).unwrap());
        let batch = WriteBatch::new(
            layrs_store::scm::TransactionId::new("transaction:replay-probe").unwrap(),
            vec![CanonicalObject::Tree(
                layrs_core::scm::Tree::new(vec![]).unwrap(),
            )],
            vec![],
            vec![],
            vec![],
        )
        .unwrap();
        let calls = Cell::new(0);
        let apply = || {
            NativeScmRepository::new(&root).apply_batch_with_chunks_before_commit(
                &batch,
                &[],
                |_| unreachable!("no external chunks"),
                || {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
            )
        };
        assert!(matches!(
            apply().unwrap(),
            ApplyBatchOutcome::Applied { .. }
        ));
        assert!(matches!(
            apply().unwrap(),
            ApplyBatchOutcome::AlreadyApplied { .. }
        ));
        assert_eq!(calls.get(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }
}
