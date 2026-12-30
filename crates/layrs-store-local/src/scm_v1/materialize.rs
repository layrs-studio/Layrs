//! Checkout writes: a Worktree's folder goes from one projection to another,
//! together with the batch that records it. The Worktree's checkout lock
//! serializes its writes. There are three ways, by what the folder holds and
//! what a crash may cost:
//!
//! - `fresh`: a first checkout writes an empty folder in place;
//! - `direct`: a fast-forward replaces files as git does, without a journal;
//! - `replace`: any other write moves the originals into a durable backup, and
//!   keeps a journal from which `recover` puts them back.
use super::repository::{self, BatchSession, JournalPermit};
use super::{
    checkout::{CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader},
    layout::REPAIR_BACKUPS_DIR_NAME as BACKUPS,
    recovery::LEASE_MS,
    *,
};
use crate::secure_fs::{PinnedDirectory, PinnedFile, PinnedLeaf};
use layrs_core::scm::{Chunk, ChunkId, FileId, FileIdHasher, StepId, TreeId, Worktree, WorktreeId};
use layrs_store::scm::{
    ApplyBatchOutcome, CanonicalObject, ScmReader, StoreError, StoreMutation, WriteBatch,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    time::{Duration, Instant},
};

mod attempt;
mod direct;
mod fresh;
mod indexing;
mod journal;
mod lease;
mod leaves;
mod paths;
mod quarantine;
mod recover;
mod replace;
mod sources;
mod staging;
mod store;

use attempt::Attempt;
pub use attempt::{sweep_retired_attempts, undo_stopped_moves};
use lease::LeaseKeeper;
use leaves::{matches_content, set_executable, split};
use paths::{ByPath, Change, left_folders};
pub use recover::recover_checkout;
pub use sources::{CheckoutSources, FileSource, SharedSource, StageContent, WriteContent};
pub use store::is_interrupted;
use store::{BoundStore, await_checkout, checkout_lock_name, lock_checkout};

/// The Worktree whose checkout is written, in the very Store directories the
/// caller saw.
#[derive(Clone, Copy)]
pub struct CheckoutTarget<'a> {
    pub store_root: &'a Path,
    pub store_identity: &'a str,
    pub metadata_identity: &'a str,
    pub worktree_id: &'a WorktreeId,
}

/// Where a test stops a checkout write, and the clock it runs on.
pub trait MaterializationFaults {
    fn check(&self, point: MaterializationPoint) -> io::Result<()>;
    /// The clock of the journal's lease: wall time, except in tests of its
    /// expiry. A supplied time cannot bypass the lease's owner and generation.
    fn lease_time_ms(&self) -> io::Result<i64> {
        now_ms()
    }
    /// Whether a small write may hold the exclusive Store from its journal to
    /// its metadata commit. Tests that renew leases over virtual time, or let
    /// another process take the Store between phases, answer false.
    fn held_session(&self) -> bool {
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaterializationPoint {
    /// An existing checkout, before its files are staged (no journal yet).
    BeforeStaging,
    /// An existing checkout, its files staged, before its journal: a stop
    /// here leaves an attempt folder no journal names (swept later).
    AfterStaging,
    AfterJournal,
    AfterBackup,
    AfterDirectoryRemoval,
    AfterPath,
    BeforeMetadata,
    AfterMetadata,
}

pub struct NoMaterializationFaults;
impl MaterializationFaults for NoMaterializationFaults {
    fn check(&self, _: MaterializationPoint) -> io::Result<()> {
        Ok(())
    }
}

/// The way out of a refusal to write over local changes.
const KEEP_THEM: &str = "Keep them with `layrs step` first";

/// Whether a checkout write of `worktree` was interrupted and not recovered.
pub fn recovery_pending(store: &NativeStoreOpen, worktree: &WorktreeId) -> io::Result<bool> {
    let connection = store.connection().map_err(error)?;
    recovery::is_unfinished(&connection, worktree).map_err(error)
}

/// Writes the folder of `target` from the projection `before`, which it must
/// still hold at every path that changes, to `after`, and applies `batch`,
/// which moves the Worktree there. A `fast_forward`, to that Step, is written
/// directly, without a journal (see `direct`).
pub fn apply_checkout(
    target: &CheckoutTarget<'_>,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
    batch: &WriteBatch,
    fast_forward: Option<&StepId>,
    faults: &dyn MaterializationFaults,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    let store = BoundStore::pin(target)?;
    let session_span = crate::perf::span("materialize.session");
    let session = match sources.take_session() {
        Some(session) => store.bind(session)?,
        None => store.open()?,
    };
    let _checkout_lock = lock_checkout(&store.metadata, target.worktree_id)?;
    if recovery_pending(&session, target.worktree_id)? {
        return Err(error(
            "an interrupted checkout write must be recovered first",
        ));
    }
    let reader = NativeScmReader::new(&session).map_err(error)?;
    // What another command wrote since the batch was prepared is no local change.
    rebase::left_operation(batch, &reader).map_err(io::Error::other)?;
    let worktree = reader
        .get_worktree(target.worktree_id)
        .map_err(error)?
        .ok_or_else(|| error("missing Worktree"))?;
    let attempt = Attempt::next(&store, &session, target.worktree_id, batch)?;
    drop(session_span);

    let change = {
        let _span = crate::perf::span("materialize.paths");
        Change::new(before, after)?
    };
    crate::perf::count("materialize.changed_paths", change.paths.len() as u64);
    repository::streaming_preflight(batch, sources.chunks).map_err(error)?;
    if !moves_to(batch, target.worktree_id, &change.projection) {
        return Err(error(
            "checkout projection does not match prepared RepositoryView",
        ));
    }
    let mut write = CheckoutWrite {
        store,
        worktree,
        attempt,
        change,
        batch,
        faults,
    };
    if write.change.paths.is_empty() {
        drop(session);
        let mut repository = write.store.repository();
        let outcome = repository.apply_after_others(batch, |repository, batch| {
            repository.apply_batch_with_chunks(batch, sources.chunks, &mut sources.read_chunk)
        });
        return outcome.map_err(io::Error::other);
    }
    if write.check_folder(fast_forward.is_some())? {
        drop(session);
        fresh::apply(&write, sources)
    } else if let Some(step) = fast_forward {
        // The staging reads through this session, and releases it before the
        // batch takes the Store exclusively.
        sources.hand_back(session);
        direct::apply(&write, step, sources)
    } else {
        drop(session);
        replace::apply(&write, sources)
    }
}

/// Whether `batch` moves `worktree`, to a view that shows `projection`.
fn moves_to(batch: &WriteBatch, worktree: &WorktreeId, projection: &TreeId) -> bool {
    let moves = batch.mutations().iter().any(|mutation| {
        matches!(mutation, StoreMutation::WorktreeActiveOperation(change)
            if change.worktree_id() == worktree)
    });
    let view = batch
        .canonical_objects()
        .iter()
        .find_map(|object| match object {
            CanonicalObject::RepositoryView(view) => view.worktree(worktree),
            _ => None,
        });
    moves && view.and_then(|state| state.materialized_tree_id()) == Some(projection)
}

/// One checkout write, its checkout lock held.
struct CheckoutWrite<'a> {
    store: BoundStore<'a>,
    /// As it was when the write began.
    worktree: Worktree,
    attempt: Attempt,
    change: Change<'a>,
    batch: &'a WriteBatch,
    faults: &'a dyn MaterializationFaults,
}

impl CheckoutWrite<'_> {
    fn root(&self) -> &Path {
        Path::new(self.worktree.checkout_root())
    }

    fn open_checkout(&self) -> io::Result<PinnedDirectory> {
        open_checkout(
            self.worktree.checkout_root(),
            self.worktree.filesystem_identity(),
        )
    }

    /// Refuses a write that this platform or the folder's content does not
    /// allow, before anything is written. Returns whether the folder is fresh.
    fn check_folder(&mut self, fast_forward: bool) -> io::Result<bool> {
        let _span = crate::perf::span("materialize.precheck");
        self.change.check_writable()?;
        let checkout = self.open_checkout()?;
        let root = Path::new(self.worktree.checkout_root());
        if self.change.prior.is_empty() && fresh::is_fresh(&checkout, root)? {
            return Ok(true);
        }
        attempt::put_stopped_originals_back(self, &checkout)?;
        self.change
            .check_applicable(&checkout, root, fast_forward)?;
        Ok(false)
    }

    /// Commits the metadata and the end of the journal in one transaction: a
    /// crash leaves the old state with an unfinished journal, or the new state.
    /// A batch that other Worktrees overtook is prepared again (see `rebase`).
    /// `record` runs beside it.
    fn commit(
        &self,
        lease: &RecoveryLease,
        mut session: Option<BatchSession>,
        sources: &mut CheckoutSources<'_>,
        record: impl FnOnce() + Send,
    ) -> io::Result<ApplyBatchOutcome> {
        let _span = crate::perf::span("materialize.metadata_and_complete");
        let clock = || {
            let time = self.faults.lease_time_ms();
            time.map_err(|failure| StoreError::Backend {
                message: format!("lease clock: {failure}"),
            })
        };
        let permit = JournalPermit {
            lease,
            batch: self.batch.request_digest(),
            clock: &clock,
        };
        let mut repository = self.store.repository();
        let outcome = std::thread::scope(|scope| {
            scope.spawn(record);
            repository.apply_after_others(self.batch, |repository, batch| {
                repository.apply_journaled_batch(
                    &permit,
                    session.take(),
                    batch,
                    sources.chunks,
                    &mut sources.read_chunk,
                )
            })
        })
        .map_err(|failure| match failure {
            // The files are written: not a refusal to start again from.
            StoreError::CasMismatch { target } => error(format!(
                "other commands kept changing the project ({target}): run `layrs recover`"
            )),
            failure => io::Error::other(failure),
        })?;
        match outcome {
            ApplyBatchOutcome::Applied { .. } => Ok(outcome),
            // The Worktree did not move: recovery puts the old content back.
            ApplyBatchOutcome::AlreadyApplied { .. } => Err(error(
                "this operation was already applied; recover the checkout",
            )),
        }
    }
}

/// The checkout folder `root`, if it is still the one of that identity.
fn open_checkout(root: &str, identity: &str) -> io::Result<PinnedDirectory> {
    CheckoutReader::open(root, Some(identity)).map(CheckoutReader::into_pinned)
}

fn now_ms() -> io::Result<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(error)?
        .as_millis()
        .try_into()
        .map_err(error)
}

fn error(failure: impl std::fmt::Display) -> io::Error {
    io::Error::other(failure.to_string())
}
