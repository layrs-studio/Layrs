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
use super::sqlite::rfc3339_to_epoch_millis;
use super::write_batch::{
    ApplyBatchReceipt, RepositoryFaultInjector, RepositoryFaultPoint, no_faults,
};
use super::{
    CompositeAdmissionResolver, NativeScmReader, NativeTransactionalScmReader, open, open_exclusive,
};

#[cfg(any(test, feature = "test-support"))]
mod planting;
mod streaming;
#[cfg(any(test, feature = "test-support"))]
pub use planting::plant_records;
pub(super) use streaming::preflight as streaming_preflight;

/// Path-owned native repository. Store capabilities are deliberately short lived:
/// reads take a shared capability and each write takes one exclusive capability.
pub struct NativeScmRepository {
    root: PathBuf,
    faults: Arc<dyn RepositoryFaultInjector>,
    cas_faults: Arc<dyn CasFaultInjector>,
    materialization_permit: Option<(String, String)>,
    expected_identity: Option<String>,
    expected_metadata_identity: Option<String>,
    expected_store_id: Option<StoreId>,
    acquisition_budget: Duration,
}

/// The materializer's lease (`materialize::lease::LEASE_MS`): what a lease
/// still live when a batch took the Store is extended to, from now.
const MATERIALIZATION_LEASE_MS: i64 = 300_000;

fn wall_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// What completes a materialization journal (`completing`).
pub(crate) struct MaterializationCompletion {
    pub(crate) leases: Vec<super::recovery::ResourceLease>,
    pub(crate) evidence: serde_json::Value,
    pub(crate) path_results: Vec<super::recovery::RecoveryPathResult>,
}

/// A completion and the lease clock it reads when it runs, inside the
/// batch's transaction.
type Completing<'c> = Option<(&'c MaterializationCompletion, &'c dyn Fn() -> Result<i64>)>;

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
        mut guard: impl FnMut() -> Result<()>,
    ) -> Result<ApplyBatchOutcome> {
        self.apply_batch_with_chunks_guarded(
            batch,
            &[],
            |_| unreachable!("no external chunks"),
            |_| guard(),
            SHORT_WAIT,
            None,
        )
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
            materialization_permit: None,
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

    pub(crate) fn for_materialization(root: &Path, recovery_id: &str, owner: &str) -> Self {
        let mut repository = Self::new(root).with_short_acquisition();
        repository.materialization_permit = Some((recovery_id.into(), owner.into()));
        repository
    }

    /// `apply_batch_with_chunks` that also completes the permit's journal in
    /// the batch's own transaction: the new metadata and the completed
    /// journal commit together, or neither. `clock` is the lease clock, read
    /// when the completion runs.
    pub(crate) fn apply_batch_completing(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        completion: &MaterializationCompletion,
        clock: &dyn Fn() -> Result<i64>,
    ) -> Result<ApplyBatchOutcome> {
        self.apply_batch_with_chunks_guarded(
            batch,
            chunks,
            read_chunk,
            |_| Ok(()),
            self.acquisition_budget,
            Some((completion, clock)),
        )
    }

    /// `apply_batch_completing` on the exclusive capability `store` that the
    /// caller has held since it validated `batch` and committed its journal
    /// on `writer` (one held session for a small materialization). The batch's admission is not validated again: no
    /// other writer could run since. `locked_at_ms` is when `store` was
    /// taken. Ends with the checked checkpoint, as every writer session.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_batch_completing_held(
        &mut self,
        store: &super::NativeStoreExclusive,
        writer: Connection,
        locked_at_ms: i64,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        completion: &MaterializationCompletion,
        clock: &dyn Fn() -> Result<i64>,
    ) -> Result<ApplyBatchOutcome> {
        Self::preflight_batch(batch, chunks)?;
        self.validate_store_id(store.store_id())?;
        self.apply_on_store(
            store,
            Some(writer),
            locked_at_ms,
            batch,
            chunks,
            read_chunk,
            |_| Ok(()),
            Some((completion, clock)),
        )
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
        self.apply_batch_with_chunks_guarded(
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
        self.apply_batch_with_chunks_guarded(
            batch,
            chunks,
            read_chunk,
            |_| Ok(()),
            self.acquisition_budget,
            None,
        )
    }

    fn apply_batch_with_chunks_guarded(
        &mut self,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        mut guard: impl FnMut(GuardPoint) -> Result<()>,
        acquisition_budget: Duration,
        completing: Completing<'_>,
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
        self.apply_on_store(
            &store,
            None,
            locked_at_ms,
            batch,
            chunks,
            read_chunk,
            guard,
            completing,
        )
    }

    /// Checks a batch before any Store is taken: budgets and streaming chunk
    /// descriptors. Its order, duplicates, publication coupling and digest are
    /// those `WriteBatch::new` checked: nothing changes a batch after it.
    fn preflight_batch(batch: &WriteBatch, chunks: &[(ChunkId, u64)]) -> Result<()> {
        let _span = crate::perf::span("batch.preflight");
        super::admission::preflight_batch_budgets(batch)?;
        streaming::preflight(batch, chunks)
    }

    /// The batch applied under the exclusive capability `store`, taken at
    /// `locked_at_ms`. `held`: the writer of a held session, which already
    /// validated the batch's admission and holds a committed journal; else a writer is opened here and the batch is
    /// validated in its transaction.
    #[allow(clippy::too_many_arguments)]
    fn apply_on_store(
        &mut self,
        store: &super::NativeStoreExclusive,
        held: Option<Connection>,
        locked_at_ms: i64,
        batch: &WriteBatch,
        chunks: &[(ChunkId, u64)],
        mut read_chunk: impl FnMut(&ChunkId) -> Result<Vec<u8>>,
        mut guard: impl FnMut(GuardPoint) -> Result<()>,
        completing: Completing<'_>,
    ) -> Result<ApplyBatchOutcome> {
        let validated = held.is_some();
        let precheck = crate::perf::span("batch.precheck");
        // Reject an already-stale new request before installing any bytes. The
        // immutable reader uses this same exclusive capability, never another
        // Store lock (a held session reads through its own writer: its WAL
        // holds the journal). Any existing receipt preserves the original
        // CAS-before-replay path, including digest collisions and corrupt
        // receipts.
        // The batch's own writer serves every read before its transaction
        // (the precheck, the CAS catalog), as a held session's does: one
        // SQLite connection per batch.
        let held = match held {
            Some(writer) => writer,
            None => {
                let _span = crate::perf::span("batch.writer_open");
                store.begin_session_writer().map_err(schema_backend)?
            }
        };
        let (held, has_receipt) = {
            let writer = Mutex::new(held);
            let has_receipt = Self::precheck_new(&writer, batch)?;
            (writer.into_inner().map_err(|_| poisoned())?, has_receipt)
        };
        store.verify_filesystem_identity().map_err(native_backend)?;
        drop(precheck);
        let cas_span = crate::perf::span("batch.cas_writer");
        let cas = NativeCasWriter::with_session_writer(store, Arc::clone(&self.cas_faults), &held)
            .map_err(cas_backend)?;
        // A chunk a `whole` manifest of the batch names, or whose registered
        // record is whole, is checked in the file domain and planned as its
        // File's record.
        let catalog = Arc::clone(cas.catalog().map_err(cas_backend)?);
        let whole = whole_external_chunks(batch, chunks, &catalog);
        plan_file_records(&cas, &catalog, batch, chunks, &whole)?;
        // The batch's new history records join its pack, with their
        // sequences. A replay places none: its receipt decides, whatever the
        // history packs' state.
        if !has_receipt {
            let (records, clock) = plan_history(&held, &cas, &catalog, batch)?;
            cas.plan_history(records, clock).map_err(cas_backend)?;
        }
        drop(cas_span);
        let mut installed = Vec::with_capacity(batch.canonical_objects().len() + chunks.len());
        // External chunks are read and checked here in order, then every
        // object is installed, concurrently; outcomes and fault boundaries
        // are consumed in the original order.
        let mut external = chunks.iter();
        let mut objects = batch.canonical_objects().iter();
        let outcomes = cas.put_ordered(|| {
            if let Some((id, length)) = external.next() {
                let checked = (|| {
                    let bytes = read_chunk(id)?;
                    if bytes.len() as u64 != *length {
                        return Err(StoreError::Corruption {
                            message: "external chunk length differs from its descriptor".into(),
                        });
                    }
                    let chunk =
                        Chunk::verified(id, bytes, whole.contains(id)).map_err(|error| {
                            StoreError::Corruption {
                                message: format!("invalid external chunk: {error}"),
                            }
                        })?;
                    Ok(PutItem::Owned(CanonicalObject::ChunkRaw(chunk)))
                })();
                return Some(checked);
            }
            objects.next().map(|object| Ok(PutItem::Borrowed(object)))
        })?;
        for outcome in outcomes {
            installed.push(outcome.map_err(cas_backend)?);
            self.hit(RepositoryFaultPoint::AfterEachCas)?;
        }
        // The pack and loose objects just published and made durable; SQLite
        // registers them in the batch transaction below.
        let publication = cas.take_publication().map_err(cas_backend)?;
        self.hit(RepositoryFaultPoint::AfterAllCas)?;

        // Ends with a checked checkpoint below (durable before the caller
        // acts on the commit).
        let connection = held;
        self.hit(RepositoryFaultPoint::AfterWriterOpen)?;
        connection
            .execute_batch("BEGIN IMMEDIATE")
            .map_err(sql_backend)?;
        self.hit(RepositoryFaultPoint::AfterBeginImmediate)?;
        let connection = Mutex::new(connection);

        let result = self
            .apply_inside_transaction(
                &connection,
                &cas,
                batch,
                &installed,
                &publication,
                completing,
                locked_at_ms,
                &super::admission::memo_scope_of(store.store_id(), store.layout().root()),
                validated,
            )
            .and_then(|outcome| {
                store.verify_filesystem_identity().map_err(native_backend)?;
                guard(GuardPoint::BeforeCommit {
                    replay: matches!(outcome, ApplyBatchOutcome::AlreadyApplied { .. }),
                })?;
                Ok(outcome)
            });
        match result {
            Ok(outcome) => {
                store.verify_filesystem_identity().map_err(native_backend)?;
                let guard = connection.lock().map_err(|_| poisoned())?;
                guard.execute_batch("COMMIT").map_err(sql_backend)?;
                drop(guard);
                self.hit(RepositoryFaultPoint::AfterCommit)?;
                // The commit is durable once this checked checkpoint
                // returns, before the caller acts on it.
                super::sqlite::finish_writer(
                    connection.into_inner().map_err(|_| poisoned())?,
                    store.layout().sqlite_path(),
                )
                .map_err(schema_backend)?;
                // Best effort, still under the exclusive lock: a failed
                // consolidation changes nothing. Due is decided from this
                // batch's catalog (no reopening).
                let added = publication
                    .stats
                    .map(|stats| (publication.inline.is_some(), stats));
                let left = || super::consolidation::left_to_consolidate(store, &catalog, added);
                let budget = cas.consolidation_budget();
                let due = left().is_some_and(|left| !left.batch_group(budget).is_empty());
                drop(cas);
                let mut consolidated = 0;
                if due {
                    let after_commit = || {
                        self.hit(RepositoryFaultPoint::AfterConsolidationCommit)
                            .map_err(|error| error.to_string())
                    };
                    match super::consolidation::consolidate_if_due(
                        store,
                        Arc::clone(&self.cas_faults),
                        &after_commit,
                    ) {
                        Ok(packs) => consolidated = packs,
                        Err(_) => crate::perf::count("store.consolidation_failed", 1),
                    }
                }
                // A group only maintenance may write, when this batch wrote
                // none (none due, paused, failed or found nothing): started
                // detached by the CLI once its command is done.
                if consolidated == 0 && left().is_some_and(|left| left.maintenance_due()) {
                    super::consolidation::note_maintenance_due(store.layout().root());
                }
                Ok(outcome)
            }
            Err(error) => {
                if let Ok(guard) = connection.lock() {
                    let _ = guard.execute_batch("ROLLBACK");
                }
                Err(error)
            }
        }
    }
}

impl NativeScmRepository {
    #[allow(clippy::too_many_arguments)]
    fn apply_inside_transaction(
        &self,
        connection: &Mutex<Connection>,
        cas: &NativeCasWriter<'_>,
        batch: &WriteBatch,
        installed: &[super::InstallOutcome],
        publication: &PackPublication,
        completing: Completing<'_>,
        locked_at_ms: i64,
        memo_scope: &str,
        validated: bool,
    ) -> Result<ApplyBatchOutcome> {
        // CAS publication intentionally precedes replay inspection. Therefore a
        // transaction-ID/digest mismatch may leave verified, unreferenced CAS
        // objects supplied by the losing request. This is safe by contract:
        // no metadata points at them and normal reachability GC may remove them.
        if let Some(outcome) = replay(connection, batch)? {
            return Ok(outcome);
        }
        self.hit(RepositoryFaultPoint::AfterReplayCheck)?;

        self.check_materializations(connection, batch, locked_at_ms)?;

        precheck_mutations(connection, batch)?;
        // The batch's pack and loose objects are registered (present) before
        // validation, visible only inside this transaction: the admission
        // resolver reads and rehashes streamed chunks without retaining
        // their bytes in WriteBatch, and any later failure rolls back all
        // these rows. Admission bits come after it.
        let horizon =
            register_publication(&*connection.lock().map_err(|_| poisoned())?, publication)?;
        let validation = crate::perf::span("batch.validate");
        let immutables = crate::perf::span("batch.immutables");
        // A writer's reads: positive evidence only; the batch's own records
        // are told from durable ones by reading earlier registrations only.
        let reader = NativeTransactionalScmReader::new(connection, cas)?
            .with_positive_evidence()
            .with_durable_horizon(horizon);
        // Objects this batch just wrote (`existed == false`) had no
        // registered copy to disagree with; rereading them from the new pack
        // would only reread the batch.
        let new: std::collections::HashSet<&StoreObjectId> = installed
            .iter()
            .filter(|outcome| !outcome.existed)
            .map(|outcome| &outcome.object_id)
            .collect();
        ensure_immutables(&reader, batch, &new)?;
        drop(immutables);
        // A held session validated this batch under the same exclusive
        // capability, before its journal.
        if !validated {
            let resolver = {
                let _span = crate::perf::span("batch.resolver_new");
                CompositeAdmissionResolver::bounded(&reader, batch)?
                    .with_memo_scope(memo_scope.to_owned())
            };
            resolver.validate_batch()?;
        }
        let moved = MovedRoots::resolve(&reader, batch)?;
        drop(reader);
        drop(validation);
        self.hit(RepositoryFaultPoint::AfterValidation)?;

        let rows = crate::perf::span("batch.insert_rows");
        let guard = connection.lock().map_err(|_| poisoned())?;
        insert_products(&guard, batch)?;
        self.hit(RepositoryFaultPoint::AfterObjects)?;
        insert_entities(&guard, batch)?;
        self.hit(RepositoryFaultPoint::AfterEntitiesAndProjections)?;
        let catalog = RegisteredCatalog::load(&guard, cas.reader()).map_err(cas_backend)?;
        insert_admissions(&guard, batch, &catalog)?;
        self.hit(RepositoryFaultPoint::AfterAdmissions)?;
        apply_mutations(&guard, batch, self)?;
        super::references::check_batch(
            &guard,
            batch,
            |id| catalog.contains(id).map_err(cas_backend),
            |code, id| {
                let key = super::cas::history_key(code, id);
                // The record under the key, if it is that id's: keys keep 16
                // bytes, two ids may share one.
                Ok(catalog
                    .history_record(cas.reader(), code, &key, None)
                    .map_err(cas_backend)?
                    .is_some_and(|(body, _)| history_body_id(code, &body).as_deref() == Some(id)))
            },
        )?;
        drop(rows);
        let gc_roots = crate::perf::span("batch.update_gc_roots");
        update_mutable_roots(&guard, &moved)?;
        insert_immutable_roots(&guard, batch)?;
        drop(gc_roots);
        self.hit(RepositoryFaultPoint::BeforeReceipt)?;
        let receipt = ApplyBatchReceipt::new(batch);
        run(
            &guard,
            "INSERT INTO applied_transactions(transaction_key,request_digest,receipt,applied_at_ms) VALUES(?1,?2,?3,CAST(unixepoch('subsec')*1000 AS INTEGER))",
            params![
                super::write_batch::receipt_key(batch.transaction_id().as_str()),
                &batch.request_digest().as_bytes()[..],
                receipt.to_bytes()
            ],
        )?;
        if let Some((completion, clock)) = completing {
            let (id, owner) = self
                .materialization_permit
                .as_ref()
                .ok_or_else(|| native_backend("a journal completion needs a permit"))?;
            let id = super::recovery::RecoveryId::parse(id.clone())
                .map_err(|error| native_backend(error.to_string()))?;
            // The lease clock read now, inside the transaction: a lease that
            // expired while the batch was validated is refused.
            let now_ms = clock()?;
            super::recovery::complete_in_transaction(
                &guard,
                &id,
                owner,
                &completion.leases,
                completion.evidence.clone(),
                &completion.path_results,
                now_ms,
            )
            .map_err(|error| native_backend(error.to_string()))?;
        }
        self.hit(RepositoryFaultPoint::AfterReceiptBeforeCommit)?;
        Ok(ApplyBatchOutcome::Applied {
            request_digest: batch.request_digest(),
        })
    }
}

impl NativeScmRepository {
    /// Before any byte is installed: a batch with no receipt yet must still
    /// match every compare-and-swap target (a stale request installs
    /// nothing).
    fn precheck_new(connection: &Mutex<Connection>, batch: &WriteBatch) -> Result<bool> {
        let has_receipt: bool = connection
            .lock()
            .map_err(|_| poisoned())?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM applied_transactions WHERE transaction_key=?1)",
                [super::write_batch::receipt_key(
                    batch.transaction_id().as_str(),
                )],
                |row| row.get(0),
            )
            .map_err(sql_backend)?;
        if !has_receipt {
            precheck_mutations(connection, batch)?;
        }
        Ok(has_receipt)
    }

    /// A pending materialization of a Worktree this batch moves must be ours
    /// (permit, owner, `applying`, digest) with every lease live when this
    /// batch took the exclusive Store (`locked_at_ms`). Those leases are then
    /// extended from now: nothing could claim them since, and the journal
    /// completion later in this transaction checks them at its own time.
    fn check_materializations(
        &self,
        connection: &Mutex<Connection>,
        batch: &WriteBatch,
        locked_at_ms: i64,
    ) -> Result<()> {
        let guard = connection.lock().map_err(|_| poisoned())?;
        for mutation in batch.mutations() {
            let StoreMutation::WorktreeActiveOperation(change) = mutation else {
                continue;
            };
            let mut query = guard.prepare("SELECT recovery_operation_id,state,owner_token,json_extract(payload_json,'$.batchDigest') FROM recovery_operations WHERE worktree_id=?1 AND recovery_type IN ('materialize','restore') AND state <> 'completed'").map_err(sql_backend)?;
            let rows = query
                .query_map([change.worktree_id().as_str()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(sql_backend)?;
            for row in rows {
                let (id, state, owner, digest) = row.map_err(sql_backend)?;
                let permitted =
                    self.materialization_permit
                        .as_ref()
                        .is_some_and(|(permit_id, token)| {
                            permit_id == &id && owner.as_ref() == Some(token)
                        })
                        && state == "applying"
                        && digest.as_deref() == Some(batch.request_digest().to_string().as_str());
                let (total, expired): (i64,i64) = guard.query_row("SELECT count(*),COALESCE(sum(CASE WHEN released_at_ms IS NOT NULL OR expires_at_ms <= ?2 THEN 1 ELSE 0 END),0) FROM materialization_leases WHERE recovery_operation_id=?1", params![&id, locked_at_ms], |r| Ok((r.get(0)?,r.get(1)?))).map_err(sql_backend)?;
                if !permitted || total == 0 || expired != 0 {
                    return Err(StoreError::Backend {
                        message: format!("worktree_needs_repair: pending materialization {id}"),
                    });
                }
                guard
                    .execute(
                        "UPDATE materialization_leases SET expires_at_ms = MAX(expires_at_ms, ?2) \
                         WHERE recovery_operation_id = ?1 AND released_at_ms IS NULL",
                        params![&id, wall_time_ms().saturating_add(MATERIALIZATION_LEASE_MS)],
                    )
                    .map_err(sql_backend)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn precheck_mutations(connection: &Mutex<Connection>, batch: &WriteBatch) -> Result<()> {
    let guard = connection.lock().map_err(|_| poisoned())?;
    for mutation in batch.mutations() {
        match mutation {
            StoreMutation::RepositoryView(cas) => {
                let current: Option<(u64, String)> = guard
                    .query_row(
                        "SELECT generation,repository_view_id FROM current_repository_views WHERE space_id=?1",
                        [cas.space_id().as_str()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(sql_backend)?;
                let matches = current
                    .as_ref()
                    .map(|(generation, view_id)| {
                        *generation == cas.expected_generation()
                            && cas
                                .expected_view_id()
                                .is_some_and(|id| id.as_str() == view_id)
                    })
                    .unwrap_or(cas.expected_generation() == 0 && cas.expected_view_id().is_none());
                if !matches {
                    return Err(StoreError::CasMismatch {
                        target: format!("repository_view:{}", cas.space_id()),
                    });
                }
            }
            StoreMutation::OperationHeads(cas) => {
                let mut statement = guard
                    .prepare("SELECT operation_id FROM operation_heads WHERE space_id=?1 ORDER BY ordinal")
                    .map_err(sql_backend)?;
                let actual = statement
                    .query_map([cas.space_id().as_str()], |row| row.get::<_, String>(0))
                    .map_err(sql_backend)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql_backend)?;
                if actual
                    != cas
                        .expected_head_ids()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                {
                    return Err(StoreError::CasMismatch {
                        target: format!("operation_heads:{}", cas.space_id()),
                    });
                }
            }
            StoreMutation::WorktreeActiveOperation(cas) => {
                let actual: Option<String> = guard
                    .query_row(
                        "SELECT active_operation_id FROM worktrees WHERE worktree_id=?1",
                        [cas.worktree_id().as_str()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql_backend)?;
                if actual.as_deref() != Some(cas.expected_operation_id().as_str()) {
                    return Err(StoreError::CasMismatch {
                        target: format!("worktree_active_operation:{}", cas.worktree_id()),
                    });
                }
            }
        }
    }
    Ok(())
}

fn replay(connection: &Mutex<Connection>, batch: &WriteBatch) -> Result<Option<ApplyBatchOutcome>> {
    let guard = connection.lock().map_err(|_| poisoned())?;
    let Some((digest, receipt)) =
        read_receipt(&guard, batch.transaction_id().as_str()).map_err(sql_backend)?
    else {
        return Ok(None);
    };
    // The digest is compared before a decoding failure is reported.
    if digest != batch.request_digest().to_string() {
        return Err(StoreError::TransactionReplayMismatch {
            transaction_id: batch.transaction_id().clone(),
        });
    }
    let receipt = receipt.map_err(|message| StoreError::Corruption { message })?;
    receipt.validate(batch.transaction_id(), batch.request_digest(), batch)?;
    Ok(Some(ApplyBatchOutcome::AlreadyApplied {
        request_digest: batch.request_digest(),
    }))
}

/// A stored receipt: its request digest (`blake3:` hex) and the decoded
/// receipt, or why it does not decode.
pub(super) type StoredReceipt = (String, std::result::Result<ApplyBatchReceipt, String>);

/// The receipt of `transaction_id`, kept under its key.
pub(super) fn read_receipt(
    connection: &Connection,
    transaction_id: &str,
) -> rusqlite::Result<Option<StoredReceipt>> {
    let row: Option<(Vec<u8>, Vec<u8>)> = connection
        .query_row(
            "SELECT request_digest,receipt FROM applied_transactions WHERE transaction_key=?1",
            [super::write_batch::receipt_key(transaction_id)],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((digest, bytes)) = row else {
        return Ok(None);
    };
    // The schema keeps 32 bytes; other lengths never equal a digest.
    let digest = digest
        .iter()
        .fold(String::from("blake3:"), |mut text, byte| {
            use std::fmt::Write as _;
            let _ = write!(text, "{byte:02x}");
            text
        });
    let receipt = ApplyBatchReceipt::from_bytes(transaction_id, &digest, &bytes);
    Ok(Some((digest, receipt)))
}

/// A record the Store already holds under an id of `batch` is that very
/// record; the objects in `new` were not held.
fn ensure_immutables(
    reader: &dyn ScmReader,
    batch: &WriteBatch,
    new: &std::collections::HashSet<&StoreObjectId>,
) -> Result<()> {
    for object in batch.canonical_objects() {
        if new.contains(&object.object_id()) {
            continue;
        }
        let differs = match object {
            CanonicalObject::ChunkRaw(v) => reader.get_chunk(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::FileManifest(v) => {
                reader.get_file_manifest(v.id())?.is_some_and(|x| x != *v)
            }
            CanonicalObject::Tree(v) => reader.get_tree(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Symlink(v) => reader.get_symlink(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Tombstone(v) => reader.get_tombstone(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Step(v) => reader.get_step(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::RepositoryView(v) => {
                reader.get_repository_view(v.id())?.is_some_and(|x| x != *v)
            }
            CanonicalObject::Conflict(v) => reader.get_conflict(v.id())?.is_some_and(|x| x != *v),
            CanonicalObject::Product(v) => reader.get_product(v.id())?.is_some_and(|x| x != *v),
        };
        if differs {
            return Err(StoreError::Corruption {
                message: format!(
                    "immutable object {} has conflicting payload",
                    object.object_id()
                ),
            });
        }
    }
    for entity in batch.entity_records() {
        let differs = match entity {
            EntityRecord::Space(v) => reader.get_space(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Layer(v) => reader.get_layer(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::StepObservation(v) => reader
                .get_step_observation(v.id())?
                .is_some_and(|x| x != *v),
            EntityRecord::Operation(v) => reader.get_operation(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Worktree(v) => reader.get_worktree(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Marker(v) => reader.get_marker(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::Release(v) => reader.get_release(v.id())?.is_some_and(|x| x != *v),
            EntityRecord::ReleasePublication(v) => reader
                .get_release_publication(v.id())?
                .is_some_and(|x| x != *v),
        };
        if differs {
            return Err(StoreError::Corruption {
                message: format!(
                    "immutable entity {} has conflicting payload",
                    entity.id_str()
                ),
            });
        }
    }
    Ok(())
}

/// Runs one row-writing statement, prepared once per connection.
pub(super) fn run(c: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
    c.prepare_cached(sql)
        .and_then(|mut statement| statement.execute(params))
        .map_err(sql_backend)
}

/// The logical id of each Product the batch carries.
fn insert_products(connection: &Connection, batch: &WriteBatch) -> Result<()> {
    for object in batch.canonical_objects() {
        if let CanonicalObject::Product(value) = object {
            run(
                connection,
                "INSERT OR IGNORE INTO products(product_object_id,product_id) VALUES(?1,?2)",
                params![value.id().as_str(), value.envelope().logical_id()],
            )?;
        }
    }
    Ok(())
}

fn insert_entities(connection: &Connection, batch: &WriteBatch) -> Result<()> {
    // A record after those it references.
    let mut records: Vec<&EntityRecord> = batch.entity_records().iter().collect();
    records.sort_by_key(|record| match record {
        EntityRecord::Space(_) => 0,
        EntityRecord::Layer(_) => 1,
        EntityRecord::Operation(_) => 2,
        EntityRecord::Worktree(_) => 3,
        EntityRecord::Marker(_) => 4,
        EntityRecord::Release(_) => 5,
        EntityRecord::ReleasePublication(_) => 6,
        EntityRecord::StepObservation(_) => 7,
    });
    for record in records {
        insert_entity(connection, record)?;
    }
    Ok(())
}

/// What an Operation or a StepObservation keeps in SQLite (its record is in
/// the batch's pack): its actor and device.
fn insert_identities(
    c: &Connection,
    actor: Option<&ActorId>,
    device: Option<&DeviceId>,
) -> Result<()> {
    for (kind, id) in [
        ("actor", actor.map(|id| id.as_str())),
        ("device", device.map(|id| id.as_str())),
    ] {
        if let Some(id) = id {
            run(
                c,
                "INSERT OR IGNORE INTO history_identities(identity_kind,identity_id) VALUES(?1,?2)",
                params![kind, id],
            )?;
        }
    }
    Ok(())
}

/// The one Initialize Operation of a Space.
fn insert_initializer(c: &Connection, operation: &Operation) -> Result<()> {
    run(
        c,
        "INSERT OR IGNORE INTO space_initializers(space_id,operation_id) VALUES(?1,?2)",
        params![operation.space_id().as_str(), operation.id().as_str()],
    )?;
    let stored: String = c
        .query_row(
            "SELECT operation_id FROM space_initializers WHERE space_id=?1",
            [operation.space_id().as_str()],
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    if stored != operation.id().as_str() {
        return Err(StoreError::AdmissionRejected {
            kind: "Initialize Operation",
            id: operation.id().to_string(),
        });
    }
    Ok(())
}

fn insert_entity(c: &Connection, e: &EntityRecord) -> Result<()> {
    match e {
        EntityRecord::Space(v) => {
            let created_at_ms =
                rfc3339_to_epoch_millis(v.created_at().as_str()).map_err(schema_backend)?;
            run(
                c,
                "INSERT OR IGNORE INTO spaces(space_id,payload_json,created_at_ms) VALUES(?1,?2,?3)",
                params![v.id().as_str(), json(v)?, created_at_ms],
            )?;
        }
        EntityRecord::Layer(v) => {
            let created_at_ms =
                rfc3339_to_epoch_millis(v.created_at().as_str()).map_err(schema_backend)?;
            run(
                c,
                "INSERT OR IGNORE INTO layers(layer_id,space_id,layer_kind,layer_status,payload_json,created_at_ms) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    enum_name(v.kind())?,
                    enum_name(v.status())?,
                    json(v)?,
                    created_at_ms
                ],
            )?;
            for (i, p) in v.parent_layer_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO layer_parents(layer_id,parent_layer_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::Operation(v) => {
            if v.kind() == layrs_core::scm::OperationKind::Initialize {
                insert_initializer(c, v)?;
            }
            insert_identities(c, v.actor_id(), v.device_id())?;
        }
        EntityRecord::Worktree(v) => {
            let created_at_ms =
                rfc3339_to_epoch_millis(v.created_at().as_str()).map_err(schema_backend)?;
            run(
                c,
                "INSERT OR IGNORE INTO worktrees(worktree_id,store_id,space_id,active_operation_id,checkout_root,filesystem_identity,payload_json,created_at_ms) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                params![
                    v.id().as_str(),
                    v.store_id().as_str(),
                    v.space_id().as_str(),
                    v.active_operation_id().as_str(),
                    v.checkout_root(),
                    v.filesystem_identity(),
                    json(v)?,
                    created_at_ms
                ],
            )?;
        }
        EntityRecord::Marker(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO markers(marker_id,space_id,target_step_id,marker_kind,created_at,payload_json) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.target_step_id().as_str(),
                    enum_name(v.kind())?,
                    v.created_at().as_str(),
                    json(v)?
                ],
            )?;
            for (i, p) in v.proof_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO marker_proofs(marker_id,proof_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::Release(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO releases(release_id,space_id,target_step_id,version,created_at,payload_json) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    v.id().as_str(),
                    v.space_id().as_str(),
                    v.target_step_id().as_str(),
                    v.version(),
                    v.created_at().as_str(),
                    json(v)?
                ],
            )?;
            for (i, p) in v.proof_ids().iter().enumerate() {
                run(
                    c,
                    "INSERT OR IGNORE INTO release_proofs(release_id,proof_id,ordinal) VALUES(?1,?2,?3)",
                    params![v.id().as_str(), p.as_str(), i],
                )?;
            }
        }
        EntityRecord::ReleasePublication(v) => {
            run(
                c,
                "INSERT OR IGNORE INTO release_publications(release_publication_id,release_id,space_id,operation_id,published_at,payload_json) VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    v.id().as_str(),
                    v.release_id().as_str(),
                    v.space_id().as_str(),
                    v.operation_id().map(|x| x.as_str()),
                    v.published_at().as_str(),
                    json(v)?
                ],
            )?;
        }
        EntityRecord::StepObservation(v) => insert_identities(c, v.actor_id(), v.device_id())?,
    };
    Ok(())
}

/// The external `chunks` of `batch` in the file domain: those its whole
/// manifests name, and those no manifest of the batch names whose registered
/// record is whole (the domain that record declares). Shared by every path
/// that installs external chunks.
pub(super) fn whole_external_chunks(
    batch: &WriteBatch,
    chunks: &[(ChunkId, u64)],
    catalog: &RegisteredCatalog,
) -> std::collections::HashSet<ChunkId> {
    let mut whole = std::collections::HashSet::new();
    let mut named = std::collections::HashSet::new();
    for object in batch.canonical_objects() {
        if let CanonicalObject::FileManifest(manifest) = object {
            for chunk in manifest.chunks() {
                named.insert(chunk.chunk_id());
                if manifest.chunks_are_whole() {
                    whole.insert(chunk.chunk_id().clone());
                }
            }
        }
    }
    for (id, _) in chunks {
        if !named.contains(id) && catalog.whole_record(id) {
            whole.insert(id.clone());
        }
    }
    whole
}

/// The history records a batch places, and the clock move they take.
type PlannedHistory = (Vec<super::cas::HistoryPut>, Option<(u64, u64)>);

/// The batch's new history records (Operations, then StepObservations, in
/// batch order), with consecutive sequences from the clock and the clock
/// move. Complete: a record the Store holds with other bytes, or that an
/// unreadable pack may hold, refuses the batch; one it holds with equal
/// bytes keeps its sequence and is not placed again.
fn plan_history(
    connection: &Connection,
    cas: &NativeCasWriter<'_>,
    catalog: &RegisteredCatalog,
    batch: &WriteBatch,
) -> Result<PlannedHistory> {
    let mut records: Vec<(u8, &str, Vec<u8>, Option<String>)> = Vec::new();
    for record in batch.entity_records() {
        if let EntityRecord::Operation(value) = record {
            records.push((
                super::cas::OPERATION_KIND,
                value.id().as_str(),
                json(value)?.into_bytes(),
                Some(value.space_id().as_str().to_owned()),
            ));
        }
    }
    for record in batch.entity_records() {
        if let EntityRecord::StepObservation(value) = record {
            records.push((
                super::cas::OBSERVATION_KIND,
                value.id().as_str(),
                json(value)?.into_bytes(),
                value.space_id().map(|space| space.as_str().to_owned()),
            ));
        }
    }
    let mut planned = Vec::new();
    let mut planned_ids: std::collections::HashMap<(u8, [u8; 32]), &str> =
        std::collections::HashMap::new();
    for (code, id, body, space) in records {
        let key = super::cas::history_key(code, id);
        // Keys keep 16 bytes: an id whose key another id holds, stored or in
        // this batch, is refused, never merged.
        let collision = || StoreError::AdmissionRejected {
            kind: "history key collision",
            id: id.to_owned(),
        };
        match catalog
            .history_record(cas.reader(), code, &key, None)
            .map_err(cas_backend)?
        {
            Some((stored, _)) if stored == body => {}
            Some((stored, _)) => match history_body_id(code, &stored) {
                Some(other) if other != id => return Err(collision()),
                Some(_) => {
                    return Err(StoreError::Corruption {
                        message: format!("immutable entity {id} has conflicting payload"),
                    });
                }
                None => {
                    return Err(StoreError::Corruption {
                        message: format!("the history record filed for {id} does not decode"),
                    });
                }
            },
            None => {
                if planned_ids
                    .insert((code, key), id)
                    .is_some_and(|other| other != id)
                {
                    return Err(collision());
                }
                planned.push((code, key, body, space));
            }
        }
    }
    if planned.is_empty() {
        return Ok((Vec::new(), None));
    }
    let next: i64 = connection
        .query_row(
            "SELECT next_sequence FROM history_clock WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    let from = u64::try_from(next)
        .ok()
        .filter(|next| *next >= 1 && *next > catalog.max_history_sequence())
        .ok_or_else(|| StoreError::Corruption {
            message: "the history clock is behind the registered history".into(),
        })?;
    let to = from
        .checked_add(planned.len() as u64)
        .filter(|to| *to <= i64::MAX as u64)
        .ok_or_else(|| StoreError::Corruption {
            message: "the history clock is exhausted".into(),
        })?;
    let records = planned
        .into_iter()
        .enumerate()
        .map(
            |(position, (code, key, body, space))| super::cas::HistoryPut {
                code,
                key,
                body,
                sequence: from + position as u64,
                space,
            },
        )
        .collect();
    Ok((records, Some((from, to))))
}

/// Plans which objects of the batch become file records, from the writer's
/// registered snapshot.
fn plan_file_records(
    cas: &NativeCasWriter<'_>,
    catalog: &RegisteredCatalog,
    batch: &WriteBatch,
    chunks: &[(ChunkId, u64)],
    whole_external: &std::collections::HashSet<ChunkId>,
) -> Result<()> {
    let mut supplied: std::collections::HashSet<ChunkId> =
        chunks.iter().map(|(id, _)| id.clone()).collect();
    let mut manifests = Vec::new();
    // Files whose whole chunk the batch supplies: their file record is the
    // whole one, even without its manifest, and also when the chunk is
    // external and takes its domain from its registered record.
    let mut whole_files: std::collections::HashSet<[u8; 32]> =
        whole_external.iter().map(ChunkId::digest_bytes).collect();
    for object in batch.canonical_objects() {
        match object {
            CanonicalObject::ChunkRaw(chunk) => {
                supplied.insert(chunk.id().clone());
                if chunk.is_whole() {
                    whole_files.insert(chunk.id().digest_bytes());
                }
            }
            CanonicalObject::FileManifest(manifest) => manifests.push(manifest),
            _ => {}
        }
    }
    let plan = super::cas::FileRecordPlan::new(catalog, manifests, &supplied, &whole_files)
        .map_err(cas_backend)?;
    cas.plan_file_records(plan).map_err(cas_backend)
}

/// Registers the batch's pack and loose objects. Their
/// bytes were published and made durable by `put_ordered` before this
/// transaction began (CAS before reference).
///
/// Safety rule of orphan collection (`NativeCas::collect_orphan_packs`):
/// a pack is registered only here, by the exclusive session that published
/// it, so a pack unregistered when an exclusive session starts never will
/// be and is removed. Anything that would register a pack another session
/// published (consolidation, receiving packs) must keep that rule, or give
/// orphan collection a grace period first.
fn register_publication(c: &Connection, publication: &PackPublication) -> Result<DurableHorizon> {
    let mut horizon = DurableHorizon::default();
    if let Some((name, digest, entries)) = &publication.pack {
        let name = name
            .to_str()
            .ok_or_else(|| native_backend("pack name is not UTF-8"))?;
        run(
            c,
            "INSERT INTO cas_packs(name,index_digest,entries,stored_inline,created_at_ms) VALUES(?1,?2,?3,?4,CAST(unixepoch('subsec')*1000 AS INTEGER))",
            params![
                name,
                &digest[..],
                i64::try_from(*entries).map_err(native_backend)?,
                i64::from(publication.inline.is_some())
            ],
        )?;
        let seq = c.last_insert_rowid();
        horizon.pack_seq = Some(seq);
        // The clock moves with the pack holding the sequences it gave, by
        // compare-and-set.
        if let Some((from, to)) = publication.history_clock {
            let from = i64::try_from(from).map_err(native_backend)?;
            let to = i64::try_from(to).map_err(native_backend)?;
            let moved = run(
                c,
                "UPDATE history_clock SET next_sequence=?2 WHERE singleton=1 AND next_sequence=?1",
                params![from, to],
            )?;
            if moved != 1 {
                return Err(StoreError::Corruption {
                    message: "the history clock moved under the batch".into(),
                });
            }
        }
        // A small pack's image commits with its registration: durable with
        // the batch, no file.
        if let Some(image) = &publication.inline {
            run(
                c,
                "INSERT INTO cas_pack_inline(pack_seq,image) VALUES(?1,?2)",
                params![seq, image],
            )?;
        }
        let keys = publication
            .keys
            .as_ref()
            .ok_or_else(|| native_backend("a registered pack has no keys row"))?;
        keys.insert(c, seq, digest).map_err(sql_backend)?;
    }
    for loose in &publication.loose {
        let id = super::cas::raw_object_digest(&loose.object_id).map_err(cas_backend)?;
        let kind = super::cas::content_kind_code(loose.object_id.kind());
        let length = i64::try_from(loose.byte_length).map_err(native_backend)?;
        let file = match &loose.file {
            Some((file_id, file_length)) => Some((
                super::cas::raw_file_digest(file_id)
                    .ok_or_else(|| native_backend("invalid FileId"))?
                    .to_vec(),
                i64::try_from(*file_length).map_err(native_backend)?,
            )),
            None => None,
        };
        let (file_id, file_length) = file.unzip();
        let inserted = run(
            c,
            "INSERT OR IGNORE INTO loose_objects(object_id,object_kind,byte_length,file_id,file_byte_length) VALUES(?1,?2,?3,?4,?5)",
            params![&id[..], kind, length, file_id, file_length],
        )?;
        if inserted == 0 {
            let same: bool = c
                .query_row(
                    "SELECT object_kind=?2 AND byte_length=?3 AND file_id IS ?4 AND file_byte_length IS ?5 FROM loose_objects WHERE object_id=?1",
                    params![&id[..], kind, length, file_id, file_length],
                    |row| row.get(0),
                )
                .map_err(sql_backend)?;
            if !same {
                return Err(StoreError::Corruption {
                    message: format!(
                        "loose_objects row for {} differs from the installed object",
                        loose.object_id
                    ),
                });
            }
        } else {
            horizon.loose.insert(loose.object_id.clone());
        }
    }
    Ok(horizon)
}

/// Admissions set the bit of each registered copy in its (Space, pack)
/// bitmap (or a loose admission row); bitmaps only grow.
fn insert_admissions(c: &Connection, b: &WriteBatch, catalog: &RegisteredCatalog) -> Result<()> {
    let entries: std::collections::HashMap<i64, u64> = catalog
        .packs()
        .iter()
        .map(|pack| (pack.seq, pack.entries))
        .collect();
    let mut bitmaps: std::collections::BTreeMap<(String, i64), Vec<u8>> = Default::default();
    for a in b.admissions() {
        let object = a.object_id();
        let (ordinals, loose) = catalog.logical_ordinals(object).map_err(cas_backend)?;
        if ordinals.is_empty() && !loose {
            return Err(StoreError::Corruption {
                message: format!("admitted object {object} has no registered copy"),
            });
        }
        for (seq, ordinal) in ordinals {
            let key = (a.space_id().as_str().to_owned(), seq);
            if !bitmaps.contains_key(&key) {
                let pack_entries = *entries
                    .get(&seq)
                    .ok_or_else(|| native_backend("admitted copy in an unknown pack"))?;
                let existing: Option<Vec<u8>> = c
                    .query_row(
                        "SELECT bitmap FROM space_pack_admissions WHERE space_id=?1 AND pack_seq=?2",
                        params![key.0, seq],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(sql_backend)?;
                let bitmap = match existing {
                    Some(bitmap) => {
                        super::cas::check_bitmap(&bitmap, pack_entries).map_err(|reason| {
                            StoreError::Corruption {
                                message: format!("space_pack_admissions: {reason}"),
                            }
                        })?;
                        bitmap
                    }
                    None => vec![0; pack_entries.div_ceil(8) as usize],
                };
                bitmaps.insert(key.clone(), bitmap);
            }
            if let Some(bitmap) = bitmaps.get_mut(&key) {
                super::cas::set_bit(bitmap, ordinal);
            }
        }
        if loose {
            let id = super::cas::raw_object_digest(object).map_err(cas_backend)?;
            run(
                c,
                "INSERT OR IGNORE INTO space_loose_admissions(space_id,object_id) VALUES(?1,?2)",
                params![a.space_id().as_str(), &id[..]],
            )?;
        }
    }
    for ((space, seq), bitmap) in bitmaps {
        run(
            c,
            "INSERT INTO space_pack_admissions(space_id,pack_seq,bitmap) VALUES(?1,?2,?3) ON CONFLICT(space_id,pack_seq) DO UPDATE SET bitmap=excluded.bitmap",
            params![space, seq, bitmap],
        )?;
    }
    Ok(())
}

fn apply_mutations(c: &Connection, b: &WriteBatch, repo: &NativeScmRepository) -> Result<()> {
    for m in b.mutations() {
        match m {
            StoreMutation::RepositoryView(v) => {
                let current:Option<(u64,String)>=c.query_row("SELECT generation,repository_view_id FROM current_repository_views WHERE space_id=?1",[v.space_id().as_str()],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(sql_backend)?;
                let matches = current
                    .as_ref()
                    .map(|(g, id)| {
                        *g == v.expected_generation()
                            && v.expected_view_id().is_some_and(|x| x.as_str() == id)
                    })
                    .unwrap_or(v.expected_generation() == 0 && v.expected_view_id().is_none());
                if !matches {
                    return Err(StoreError::CasMismatch {
                        target: format!("repository_view:{}", v.space_id()),
                    });
                }
                run(
                    c,
                    "INSERT INTO current_repository_views(space_id,generation,repository_view_id,updated_by_transaction_id) VALUES(?1,?2,?3,?4) ON CONFLICT(space_id) DO UPDATE SET generation=excluded.generation,repository_view_id=excluded.repository_view_id,updated_by_transaction_id=excluded.updated_by_transaction_id",
                    params![
                        v.space_id().as_str(),
                        v.new_generation(),
                        v.new_view_id().as_str(),
                        b.transaction_id().as_str()
                    ],
                )?;
                repo.hit(RepositoryFaultPoint::AfterRepositoryViewCas)?;
            }
            StoreMutation::OperationHeads(v) => {
                let mut stmt=c.prepare("SELECT operation_id FROM operation_heads WHERE space_id=?1 ORDER BY ordinal").map_err(sql_backend)?;
                let actual = stmt
                    .query_map([v.space_id().as_str()], |r| r.get::<_, String>(0))
                    .map_err(sql_backend)?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(sql_backend)?;
                if actual
                    != v.expected_head_ids()
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                {
                    return Err(StoreError::CasMismatch {
                        target: format!("operation_heads:{}", v.space_id()),
                    });
                }
                run(
                    c,
                    "DELETE FROM operation_heads WHERE space_id=?1",
                    [v.space_id().as_str()],
                )?;
                for (i, h) in v.new_head_ids().iter().enumerate() {
                    run(
                        c,
                        "INSERT INTO operation_heads(space_id,operation_id,ordinal,updated_by_transaction_id) VALUES(?1,?2,?3,?4)",
                        params![
                            v.space_id().as_str(),
                            h.as_str(),
                            i,
                            b.transaction_id().as_str()
                        ],
                    )?;
                }
                repo.hit(RepositoryFaultPoint::AfterOperationHeadsCas)?;
            }
            StoreMutation::WorktreeActiveOperation(v) => {
                let payload:String=c.query_row("SELECT payload_json FROM worktrees WHERE worktree_id=?1 AND active_operation_id=?2",params![v.worktree_id().as_str(),v.expected_operation_id().as_str()],|r|r.get(0)).optional().map_err(sql_backend)?.ok_or_else(||StoreError::CasMismatch{target:format!("worktree_active_operation:{}",v.worktree_id())})?;
                let mut value: serde_json::Value =
                    serde_json::from_str(&payload).map_err(|e| StoreError::Corruption {
                        message: e.to_string(),
                    })?;
                value
                    .as_object_mut()
                    .ok_or_else(|| StoreError::Corruption {
                        message: "Worktree payload is not an object".into(),
                    })?
                    .insert(
                        "activeOperationId".into(),
                        serde_json::Value::String(v.new_operation_id().to_string()),
                    );
                let payload = String::from_utf8(canonical_json(&value).map_err(|e| {
                    StoreError::Serialization {
                        message: e.to_string(),
                    }
                })?)
                .map_err(|e| StoreError::Serialization {
                    message: e.to_string(),
                })?;
                run(
                    c,
                    "UPDATE worktrees SET active_operation_id=?1,payload_json=?2 WHERE worktree_id=?3",
                    params![
                        v.new_operation_id().as_str(),
                        payload,
                        v.worktree_id().as_str()
                    ],
                )?;
                repo.hit(RepositoryFaultPoint::AfterWorktreeCas)?;
            }
        }
    }
    Ok(())
}

/// A Worktree whose active Operation this batch sets, with the roots that
/// Operation gives it: its resulting View, then the base Step and the
/// materialized Tree that View records for the Worktree.
struct MovedWorktree {
    worktree: String,
    operation: String,
    roots: Vec<String>,
}

/// The Operation heads a batch replaces in one Space (the expected ones),
/// and the heads it sets with each one's resulting View.
type MovedHeads = (Vec<String>, Vec<(String, String)>);

/// The GC roots of the mutable state a batch moves.
struct MovedRoots {
    worktrees: Vec<MovedWorktree>,
    heads: Vec<MovedHeads>,
}

impl MovedRoots {
    fn resolve(reader: &dyn ScmReader, batch: &WriteBatch) -> Result<Self> {
        Ok(Self {
            worktrees: moved_worktree_roots(reader, batch)?,
            heads: moved_head_roots(reader, batch)?,
        })
    }
}

/// The Operation heads `batch` moves, each new head's View read from the
/// batch or `reader`.
fn moved_head_roots(reader: &dyn ScmReader, batch: &WriteBatch) -> Result<Vec<MovedHeads>> {
    let mut moved = Vec::new();
    for mutation in batch.mutations() {
        let StoreMutation::OperationHeads(change) = mutation else {
            continue;
        };
        let retired = change
            .expected_head_ids()
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        let mut heads = Vec::new();
        for head in change.new_head_ids() {
            let carried = batch
                .entity_records()
                .iter()
                .find_map(|record| match record {
                    EntityRecord::Operation(value) if value.id() == head => {
                        Some(value.resulting_view_id().clone())
                    }
                    _ => None,
                });
            let view = match carried {
                Some(view) => view,
                None => reader
                    .get_operation(head)?
                    .ok_or_else(|| StoreError::Corruption {
                        message: format!("Operation head {head} cannot be read"),
                    })?
                    .resulting_view_id()
                    .clone(),
            };
            heads.push((head.as_str().to_owned(), view.as_str().to_owned()));
        }
        moved.push((retired, heads));
    }
    Ok(moved)
}

/// The Worktrees `batch` moves (an active Operation compare-and-swap, or a
/// new Worktree record), with their roots read from the batch or `reader`.
fn moved_worktree_roots(reader: &dyn ScmReader, batch: &WriteBatch) -> Result<Vec<MovedWorktree>> {
    let mut moved: Vec<(&WorktreeId, &OperationId)> = Vec::new();
    for mutation in batch.mutations() {
        if let StoreMutation::WorktreeActiveOperation(change) = mutation {
            moved.push((change.worktree_id(), change.new_operation_id()));
        }
    }
    for record in batch.entity_records() {
        if let EntityRecord::Worktree(value) = record {
            moved.push((value.id(), value.active_operation_id()));
        }
    }
    let mut roots = Vec::with_capacity(moved.len());
    for (worktree, operation) in moved {
        let carried = batch
            .entity_records()
            .iter()
            .find_map(|record| match record {
                EntityRecord::Operation(value) if value.id() == operation => {
                    Some(value.resulting_view_id().clone())
                }
                _ => None,
            });
        let view_id = match carried {
            Some(view) => view,
            None => reader
                .get_operation(operation)?
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("Worktree Operation {operation} cannot be read"),
                })?
                .resulting_view_id()
                .clone(),
        };
        let carried = batch
            .canonical_objects()
            .iter()
            .find_map(|object| match object {
                CanonicalObject::RepositoryView(value) if value.id() == &view_id => {
                    Some(value.clone())
                }
                _ => None,
            });
        let view = match carried {
            Some(view) => view,
            None => {
                reader
                    .get_repository_view(&view_id)?
                    .ok_or_else(|| StoreError::Corruption {
                        message: format!("View {view_id} of a Worktree Operation cannot be read"),
                    })?
            }
        };
        let mut objects = vec![view_id.as_str().to_owned()];
        if let Some(state) = view
            .worktrees()
            .iter()
            .find(|state| state.worktree_id() == worktree)
        {
            objects.extend(state.base_step_id().map(|id| id.as_str().to_owned()));
            objects.extend(
                state
                    .materialized_tree_id()
                    .map(|id| id.as_str().to_owned()),
            );
        }
        roots.push(MovedWorktree {
            worktree: worktree.as_str().to_owned(),
            operation: operation.as_str().to_owned(),
            roots: objects,
        });
    }
    Ok(roots)
}

/// The GC roots that follow mutable state: current Views and pins rebuilt
/// from SQL (their number follows the current state), Operation heads and
/// Worktrees replaced when the batch moved them (their roots follow
/// Operations and Views, which never change). `fsck` checks the result
/// against the full projection.
fn update_mutable_roots(c: &Connection, moved: &MovedRoots) -> Result<()> {
    c.execute_batch(
        "DELETE FROM gc_roots WHERE root_kind IN ('current_view','pin');
         INSERT OR IGNORE INTO gc_roots(root_kind,root_id,object_id,created_at_ms)
           SELECT 'current_view',space_id,repository_view_id,CAST(unixepoch('subsec')*1000 AS INTEGER) FROM current_repository_views;
         INSERT OR IGNORE INTO gc_roots(root_kind,root_id,object_id,created_at_ms)
           SELECT 'pin',pin_id,object_id,CAST(unixepoch('subsec')*1000 AS INTEGER) FROM object_pins;",
    )
    .map_err(sql_backend)?;
    for (retired, heads) in &moved.heads {
        for operation in retired {
            run(
                c,
                "DELETE FROM gc_roots WHERE root_kind='operation_head' AND root_id=?1",
                [operation],
            )?;
        }
        for (operation, view) in heads {
            insert_root(c, "operation_head", operation, view)?;
        }
    }
    for worktree in &moved.worktrees {
        // A Worktree record carried again does not replace the stored one:
        // its roots are those of the Operation it is now on.
        let active: Option<String> = c
            .prepare_cached("SELECT active_operation_id FROM worktrees WHERE worktree_id=?1")
            .and_then(|mut statement| {
                statement
                    .query_row(params![worktree.worktree], |row| row.get(0))
                    .optional()
            })
            .map_err(sql_backend)?;
        if active.as_deref() != Some(worktree.operation.as_str()) {
            continue;
        }
        run(
            c,
            "DELETE FROM gc_roots WHERE root_kind='worktree' AND root_id=?1",
            [&worktree.worktree],
        )?;
        for object in &worktree.roots {
            insert_root(c, "worktree", &worktree.worktree, object)?;
        }
    }
    Ok(())
}

/// Roots of the batch's immutable records and of the Products it admits.
/// Those of Operations and StepObservations are derived when fsck or GC
/// runs.
fn insert_immutable_roots(c: &Connection, batch: &WriteBatch) -> Result<()> {
    for record in batch.entity_records() {
        match record {
            EntityRecord::Marker(value) => insert_root(
                c,
                "marker",
                value.id().as_str(),
                value.target_step_id().as_str(),
            )?,
            EntityRecord::Release(value) => insert_root(
                c,
                "release",
                value.id().as_str(),
                value.target_step_id().as_str(),
            )?,
            _ => {}
        }
    }
    for admission in batch.admissions() {
        if let StoreObjectId::Product(id) = admission.object_id() {
            insert_root(c, "product", id.as_str(), id.as_str())?;
        }
    }
    Ok(())
}

fn insert_root(c: &Connection, kind: &str, id: &str, object: &str) -> Result<()> {
    run(
        c,
        "INSERT OR IGNORE INTO gc_roots(root_kind,root_id,object_id,created_at_ms) VALUES(?1,?2,?3,CAST(unixepoch('subsec')*1000 AS INTEGER))",
        params![kind, id, object],
    )?;
    Ok(())
}

pub(super) fn json<T: Serialize>(v: &T) -> Result<String> {
    String::from_utf8(canonical_json(v).map_err(|e| StoreError::Serialization {
        message: e.to_string(),
    })?)
    .map_err(|e| StoreError::Serialization {
        message: e.to_string(),
    })
}
pub(super) fn enum_name<T: Serialize>(v: T) -> Result<String> {
    serde_json::to_value(v)
        .map_err(|e| StoreError::Serialization {
            message: e.to_string(),
        })?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| StoreError::Serialization {
            message: "enum did not serialize as string".into(),
        })
}
fn native_backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend {
        message: e.to_string(),
    }
}
pub(super) fn open_read_retry(root: &Path) -> Result<super::NativeStoreOpen> {
    acquire("short repository read", SHORT_WAIT, || open(root)).map_err(native_backend)
}

pub(super) fn open_exclusive_retry(root: &Path) -> Result<super::NativeStoreExclusive> {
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
fn schema_backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Corruption {
        message: e.to_string(),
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

/// The id a history record's canonical `body` (kind `code`) names, `None`
/// when it does not decode: its key keeps 16 bytes of a derivation, so
/// another id's record may be filed under the same key.
fn history_body_id(code: u8, body: &[u8]) -> Option<String> {
    if code == super::cas::OPERATION_KIND {
        serde_json::from_slice::<Operation>(body)
            .ok()
            .map(|value| value.id().as_str().to_owned())
    } else {
        serde_json::from_slice::<StepObservation>(body)
            .ok()
            .map(|value| value.id().as_str().to_owned())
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
