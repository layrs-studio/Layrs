//! Recoverable checkout writes. Originals are moved without replacement into a
//! durable backup; failures leave the journal pending and block further captures.
use super::repository::{open_exclusive_retry as open_exclusive, open_read_retry as open};
use super::{
    checkout::{CheckoutProjectionContent, CheckoutProjectionEntry, CheckoutReader},
    layout::REPAIR_BACKUPS_DIR_NAME as BACKUPS,
    recovery::LEASE_MS,
    *,
};
use crate::secure_fs::{PinnedDirectory, PinnedFile, PinnedLeaf};
use layrs_core::scm::WorktreeId;
use layrs_store::scm::{ApplyBatchOutcome, ScmReader, StoreMutation, WriteBatch};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};
mod direct;
mod fresh;
mod lease;
mod recover;
mod sources;
mod store;

/// A projection's contents by path, searched in place: its paths, sorted
/// and unique, beside their contents (a map of every path cost a transition
/// of 99,000 files two tree builds and a sort of both key sets).
#[derive(Default)]
struct ByPath<'a> {
    paths: Vec<&'a str>,
    contents: Vec<&'a CheckoutProjectionContent>,
}

impl<'a> ByPath<'a> {
    /// `entries` by path (a projection is sorted already; else sorted
    /// here). A path given twice is refused.
    fn new(entries: &'a [CheckoutProjectionEntry]) -> io::Result<Self> {
        Self::from_pairs(
            entries
                .iter()
                .map(|entry| (entry.path.as_str(), &entry.content)),
        )
    }

    fn from_pairs(
        pairs: impl IntoIterator<Item = (&'a str, &'a CheckoutProjectionContent)>,
    ) -> io::Result<Self> {
        let mut pairs: Vec<_> = pairs.into_iter().collect();
        if !pairs.windows(2).all(|pair| pair[0].0 < pair[1].0) {
            pairs.sort_by(|left, right| left.0.cmp(right.0));
            if pairs.windows(2).any(|pair| pair[0].0 == pair[1].0) {
                return Err(error("a checkout projection holds a path twice"));
            }
        }
        let (paths, contents) = pairs.into_iter().unzip();
        Ok(Self { paths, contents })
    }

    fn get(&self, path: &str) -> Option<&&'a CheckoutProjectionContent> {
        self.paths
            .binary_search(&path)
            .ok()
            .map(|index| &self.contents[index])
    }

    fn contains_key(&self, path: &str) -> bool {
        self.paths.binary_search(&path).is_ok()
    }

    fn keys(&self) -> std::slice::Iter<'_, &'a str> {
        self.paths.iter()
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The entries from `from` on, in path order (a map's `range(from..)`).
    fn range_from(
        &self,
        from: &str,
    ) -> impl Iterator<Item = (&&'a str, &&'a CheckoutProjectionContent)> + '_ {
        let start = self.paths.partition_point(|path| *path < from);
        self.paths[start..].iter().zip(&self.contents[start..])
    }

    /// Every path whose content differs between `self` and `other` (absent
    /// on one side included), sorted: one merge of both.
    fn changed_paths(&self, other: &Self) -> Vec<&'a str> {
        let mut changed = Vec::new();
        let (mut left, mut right) = (0, 0);
        while left < self.paths.len() || right < other.paths.len() {
            let order = match (self.paths.get(left), other.paths.get(right)) {
                (Some(old), Some(new)) => old.cmp(new),
                (Some(_), None) => std::cmp::Ordering::Less,
                _ => std::cmp::Ordering::Greater,
            };
            match order {
                std::cmp::Ordering::Less => {
                    changed.push(self.paths[left]);
                    left += 1;
                }
                std::cmp::Ordering::Greater => {
                    changed.push(other.paths[right]);
                    right += 1;
                }
                std::cmp::Ordering::Equal => {
                    if self.contents[left] != other.contents[right] {
                        changed.push(self.paths[left]);
                    }
                    left += 1;
                    right += 1;
                }
            }
        }
        changed
    }
}
use lease::LeaseKeeper;
pub use recover::recover_checkout_bound_metadata;
pub use sources::{CheckoutSources, SharedSource, StageContent, WriteContent};
use store::BoundStore;

pub trait MaterializationFaults {
    fn check(&self, point: MaterializationPoint) -> io::Result<()>;
    /// Deterministic clock seam for lease-expiry recipes; production callers
    /// use wall time. A supplied time cannot bypass owner/generation fencing.
    fn lease_time_ms(&self) -> io::Result<i64> {
        now_ms()
    }
    /// Whether a small materialization may hold the exclusive Store capability
    /// from its journal to its metadata commit. Recipes that renew leases over
    /// virtual time, or let another process take the Store between phases,
    /// answer false.
    fn held_session(&self) -> bool {
        true
    }
    /// Whether this materialization keeps a recovery journal (resumable
    /// after a crash). A fast-forward answers false: git's contract (user
    /// decision, 2026-11-17), written directly (`direct`).
    fn journaled(&self) -> bool {
        true
    }
    /// The Step whose projection the transition writes, when the caller knows
    /// it: the change index and its status view are then bound to it, not only
    /// to its projection's Tree.
    fn target_step(&self) -> Option<&layrs_core::scm::StepId> {
        None
    }
}

/// Paths a held session may cover.
const HELD_MAX_PATHS: usize = 64;
/// Bytes (originals and new files together) a held session may cover.
const HELD_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Whether a materialization is small enough to hold the exclusive Store
/// capability through its phases: at most `HELD_MAX_PATHS` paths, regular files
/// only, no file replaced by a directory or the reverse, and at most
/// `HELD_MAX_BYTES` of originals and new files.
fn held_scope(paths: &[&str], prior: &ByPath<'_>, next: &ByPath<'_>) -> bool {
    if paths.is_empty() || paths.len() > HELD_MAX_PATHS {
        return false;
    }
    let mut bytes = 0u64;
    for path in paths {
        for content in [prior.get(path), next.get(path)].into_iter().flatten() {
            match content {
                CheckoutProjectionContent::File { byte_length, .. } => {
                    bytes = bytes.saturating_add(*byte_length);
                }
                _ => return false,
            }
        }
        let topology = path.match_indices('/').any(|(at, _)| {
            let ancestor = &path[..at];
            prior.contains_key(ancestor) || next.contains_key(ancestor)
        });
        if topology {
            return false;
        }
    }
    bytes <= HELD_MAX_BYTES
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

/// A fast-forward's materialization under git's contract (user decision,
/// 2026-11-17): written directly, without a recovery journal (`direct`).
/// `step` is the Step whose projection it writes: the change index and its
/// status view are bound to it.
pub struct FastForwardContract {
    pub step: layrs_core::scm::StepId,
}
impl MaterializationFaults for FastForwardContract {
    fn check(&self, _: MaterializationPoint) -> io::Result<()> {
        Ok(())
    }
    fn journaled(&self) -> bool {
        false
    }
    fn target_step(&self) -> Option<&layrs_core::scm::StepId> {
        Some(&self.step)
    }
}

/// Whether a checkout write of `worktree` was interrupted and not recovered.
pub fn recovery_pending(store: &NativeStoreOpen, worktree: &WorktreeId) -> io::Result<bool> {
    let connection = store.connection().map_err(error)?;
    super::recovery::is_unfinished(&connection, worktree).map_err(error)
}

#[allow(clippy::too_many_arguments)]
pub fn apply_checkout_with_sources_bound_metadata(
    store_root: &Path,
    store_identity: &str,
    metadata_identity: &str,
    worktree_id: &WorktreeId,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
    batch: &WriteBatch,
    faults: &dyn MaterializationFaults,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    let bound = BoundStore::pin(store_root, store_identity, metadata_identity)?;
    // One shared session takes the checkout lock, reads the Worktree and
    // counts this batch's earlier attempts: a rolled-back attempt keeps its
    // journal and backups, so a retry of the same immutable batch needs
    // fresh physical paths. The checkout lock serializes attempts; the
    // journal session counts again.
    let session_span = crate::perf::span("materialize.session");
    let handed = sources
        .session
        .and_then(|slot| slot.lock().ok().and_then(|mut slot| slot.take()));
    let (_checkout_lock, worktree, attempt, journaled_folders, pending, session) = {
        let store = match handed {
            Some(store) => bound.bind(store)?,
            None => bound.open()?,
        };
        let lock = lock_checkout_in(&store, worktree_id)?;
        let worktree = super::NativeScmReader::new(&store)
            .map_err(error)?
            .get_worktree(worktree_id)
            .map_err(error)?
            .ok_or_else(|| error("missing Worktree"))?;
        let connection = store.connection().map_err(error)?;
        let attempt = attempts_of(&connection, worktree_id, batch)?
            .checked_add(1)
            .ok_or_else(|| error("materialization attempt overflow"))?;
        let journaled_folders = journaled_attempt_folders(&connection, worktree_id)?;
        drop(connection);
        let pending = recovery_pending(&store, worktree_id)?;
        (lock, worktree, attempt, journaled_folders, pending, store)
    };
    // Held through the precheck; never past it unless the direct path hands
    // it to the staging (`CheckoutSources::session`).
    let mut session = Some(session);
    drop(session_span);
    let paths_span = crate::perf::span("materialize.paths");
    super::checkout::projection_tree_id(before)?;
    let projection = super::checkout::projection_tree_id(after)?;
    super::repository::streaming_preflight(batch, sources.chunks).map_err(error)?;
    let claimed_projection = batch.canonical_objects().iter().find_map(|o| match o {
        layrs_store::scm::CanonicalObject::RepositoryView(view) => view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == worktree_id)
            .and_then(|w| w.materialized_tree_id()),
        _ => None,
    });
    if claimed_projection != Some(&projection) {
        return Err(error(
            "checkout projection does not match prepared RepositoryView",
        ));
    }
    let prior = ByPath::new(before)?;
    let next = ByPath::new(after)?;
    let paths = prior.changed_paths(&next);
    drop(paths_span);
    let checkout = CheckoutReader::open(
        worktree.checkout_root(),
        Some(worktree.filesystem_identity()),
    )?;
    // Only the paths this transition touches are checked, like a git
    // checkout: every original it will move must still hold its exact `before`
    // content (and phase one rechecks each one right before moving it), and
    // every new leaf must be free. Untouched paths are never written, so a
    // concurrent edit there stays a working change. A conflict refuses here,
    // before any journal.
    let precheck = crate::perf::span("materialize.precheck");
    let pinned_checkout = PinnedDirectory::open(checkout.root())?;
    if pinned_checkout.identity_token() != worktree.filesystem_identity() {
        return Err(error("checkout identity changed"));
    }
    // A first materialization into a folder holding only `.layrs` writes in
    // place: emptiness, proven again under the journal, replaces the per-path
    // precheck, as every path is new.
    let fresh =
        prior.is_empty() && !next.is_empty() && fresh::is_fresh(&pinned_checkout, checkout.root())?;
    if fresh {
        super::checkout_paths::validate_paths(paths.iter().copied(), cfg!(windows))?;
    } else if !touched_paths_match(&pinned_checkout, checkout.root(), &paths, &prior)? {
        return Err(error(
            "local changes to paths this operation writes would be overwritten: capture or discard them first",
        ));
    }
    drop(pinned_checkout);
    drop(precheck);
    crate::perf::count("materialize.changed_paths", paths.len() as u64);
    if paths.is_empty() {
        drop(session.take());
        return bound
            .bind_repository(NativeScmRepository::new(store_root).with_short_acquisition())
            .apply_batch_with_chunks(batch, sources.chunks, &mut sources.read_chunk)
            .map_err(io::Error::other);
    }
    for path in &paths {
        let parsed = layrs_core::scm::RepoPath::parse(*path).map_err(error)?;
        if parsed.as_str() != *path
            || path
                .split('/')
                .any(|p| p.eq_ignore_ascii_case(".layrs") || p.eq_ignore_ascii_case(".git"))
        {
            return Err(error("invalid materialization path"));
        }
        #[cfg(not(target_os = "linux"))]
        if [prior.get(path), next.get(path)]
            .into_iter()
            .flatten()
            .any(|c| matches!(c, CheckoutProjectionContent::Symlink { .. }))
        {
            return Err(error(
                "symlink materialization requires Linux pinned-link primitives",
            ));
        }
        if [prior.get(path), next.get(path)].into_iter().flatten().any(|content|matches!(content,CheckoutProjectionContent::Symlink{target} if target.is_empty()||target.len()>4095||target.contains('\0'))){return Err(error("symlink target cannot be materialized exactly"));}
        if fresh {
            // Nothing can collide in a fresh folder: it is proven empty again
            // under the journal and every entry is created exclusively.
        } else if let Ok(meta) = fs::symlink_metadata(checkout.root().join(path)) {
            if !(meta.is_file()
                || meta.is_dir()
                || cfg!(target_os = "linux") && meta.file_type().is_symlink())
            {
                return Err(error(
                    "materialization collides with an unsupported entry or link",
                ));
            }
        }
        #[cfg(windows)]
        if next.get(path).is_some_and(|c| {
            matches!(
                c,
                CheckoutProjectionContent::File {
                    executable: true,
                    ..
                }
            )
        }) {
            return Err(error(
                "executable bit cannot be materialized on this platform",
            ));
        }
    }
    // Git's contract for a fast-forward (user decision, 2026-11-17): no
    // journal, no backups, no syncs. A first materialization keeps its own
    // path (it writes in place, journaled).
    if !fresh && !faults.journaled() {
        // The staging reads through this session (its `end_staging`
        // releases it before the batch takes the Store exclusively).
        if let (Some(slot), Some(store)) = (sources.session, session.take()) {
            if let Ok(mut slot) = slot.lock() {
                *slot = Some(store);
            }
        }
        let attempt_name = format!(
            "{}-{}-attempt-{attempt}",
            attempt_prefix(worktree_id),
            batch.request_digest().to_string().replace(':', "-")
        );
        return direct::apply(
            &direct::DirectCheckout {
                store: &bound,
                worktree_id,
                checkout_root: worktree.checkout_root(),
                identity: worktree.filesystem_identity(),
                attempt_name: &attempt_name,
                journaled_folders: &journaled_folders,
                recovery_pending: pending,
                target_step: faults.target_step(),
                projection: &projection,
                before,
                after,
                batch,
            },
            &paths,
            &prior,
            &next,
            sources,
        );
    }
    drop(session.take());
    let recovery_id = RecoveryId::parse(format!(
        "recovery:{}:attempt:{attempt}",
        batch.request_digest()
    ))
    .map_err(error)?;
    let owner = format!("materializer:{}:{attempt}", batch.transaction_id().as_str());
    let attempt_name = format!(
        "{}-{}-attempt-{attempt}",
        attempt_prefix(worktree_id),
        batch.request_digest().to_string().replace(':', "-")
    );
    let checkout = PinnedDirectory::open(Path::new(worktree.checkout_root()))?;
    if checkout.identity_token() != worktree.filesystem_identity() {
        return Err(error("checkout identity changed"));
    }
    bound.verify()?;
    // On one NTFS volume (checkout and Store), directory updates are ordered
    // by the NTFS journal: none needs its own flush; one barrier before the
    // metadata commit makes every earlier one durable (as the CAS batches,
    // and git's batch mode, do). Elsewhere each directory is synced as before.
    #[cfg(windows)]
    let ordered = checkout.same_volume(&bound.directory)
        && super::change_index::local_ntfs(Path::new(worktree.checkout_root()));
    #[cfg(not(windows))]
    let ordered = false;
    let sync = |directory: &PinnedDirectory| {
        if ordered { Ok(()) } else { directory.sync() }
    };
    // An existing checkout's files are staged BEFORE its journal, so the
    // journal is written directly applying with the evidence of every staged
    // file, in the session that validates the batch. Checkout files are a
    // projection of content that is already durable in the CAS (or, for a
    // received graph, installed durably before the commit). Git-like contract
    // (decided 2026-11-04): staged files are NOT flushed one by one. Each
    // staged file's identity is journaled, so after a crash a file of ours
    // whose bytes did not reach the disk is recognised: before the commit it is
    // quarantined like any installed leaf, after the commit it is kept and
    // shows as a working change. Originals moved in phase one keep their
    // per-move syncs, except on one NTFS volume where the journal orders them
    // and one barrier precedes the metadata commit (`ordered`). A staging
    // failure (missing or corrupt source, disk full) touched no checkout path
    // and wrote no journal: its attempt folder is removed.
    let (mut prestaged, mut evidence) = if fresh {
        (None, None)
    } else {
        faults.check(MaterializationPoint::BeforeStaging)?;
        let backups = bound.ensure_backups()?;
        sweep_unjournaled_attempts(&backups, worktree_id, &journaled_folders);
        let backup = empty_attempt_folder(&backups, attempt_name.as_ref())?;
        let stage = crate::perf::span("materialize.stage");
        let staging = stage_all(&backup, &paths, &prior, &next, sources);
        if let Some(end_staging) = sources.end_staging.as_mut() {
            end_staging();
        }
        match staging.and_then(|staged| {
            // The attempt's own folder is always durable (its entry too) before
            // the journal is applying: recovery of an applying journal needs
            // it.
            let folders = [&backup, &backups, &bound.metadata, &bound.directory];
            let folders = &folders[..if ordered { 2 } else { 4 }];
            crate::in_parallel(folders, 1, |folder| folder.sync())?;
            Ok(staged)
        }) {
            Ok((staged, evidence, written)) => {
                drop(stage);
                (Some((backups, backup, staged, written)), Some(evidence))
            }
            Err(failure) => {
                drop(backup);
                discard_attempt(&backups, attempt_name.as_ref());
                return Err(failure);
            }
        }
    };
    if !fresh {
        faults.check(MaterializationPoint::AfterStaging)?;
    }
    let (staged_root, staged_identity) = (
        worktree.checkout_root().to_owned(),
        worktree.filesystem_identity().to_owned(),
    );
    let journal_committed = std::cell::Cell::new(false);
    // A small materialization of an existing checkout holds the exclusive Store
    // capability its journal takes until its metadata commits: one session, one
    // validation, no lease renewal (nobody else can take the Store meanwhile).
    // Staging, which reads the Store, ended above. Everything else keeps the
    // lease path.
    let held = !fresh && faults.held_session() && held_scope(&paths, &prior, &next);
    if held {
        crate::perf::count("materialize.held_session", 1);
    }
    let journaled = (|| -> io::Result<_> {
        let _session = crate::perf::span("materialize.session_journal");
        let store = bound.open_exclusive()?;
        // On the lease clock: the leases claimed below are checked against
        // it at the metadata commit.
        let locked_at_ms = faults.lease_time_ms()?;
        // The journal is created on this writer, which ends with a checked
        // checkpoint (`journal.finish()`) before any checkout path moves; a
        // held session commits it with the WAL flushed instead and goes on.
        let connection = store.begin_session_writer().map_err(error)?;
        connection.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
        let connection = std::sync::Mutex::new(connection);
        let cas = NativeCas::open_exclusive(&store).map_err(error)?;
        // A writer's reads: positive evidence only.
        let reader = NativeTransactionalScmReader::new(&connection, &cas)
            .map_err(error)?
            .with_positive_evidence();
        let worktree = reader
            .get_worktree(worktree_id)
            .map_err(error)?
            .ok_or_else(|| error("missing Worktree"))?;
        let change = batch
            .mutations()
            .iter()
            .find_map(|m| match m {
                StoreMutation::WorktreeActiveOperation(c) if c.worktree_id() == worktree_id => {
                    Some(c)
                }
                _ => None,
            })
            .ok_or_else(|| error("materialization requires Worktree CAS"))?;
        if worktree.active_operation_id() != change.expected_operation_id() {
            return Err(error("stale materialization base"));
        }
        // Preserve the typed CAS failure if another Worktree advanced the heads.
        // A stale prepared batch is never retried or admitted against new heads.
        super::repository::precheck_mutations(&connection, batch).map_err(io::Error::other)?;
        let descriptors: BTreeMap<_, _> = sources.chunks.iter().cloned().collect();
        let whole = super::repository::whole_external_chunks(
            batch,
            sources.chunks,
            cas.catalog().map_err(io::Error::other)?,
        );
        let source = std::cell::RefCell::new(&mut sources.read_chunk);
        let resolve = |id: &layrs_core::scm::ChunkId| {
            let Some(length) = descriptors.get(id) else {
                return Ok(None);
            };
            let bytes = source.borrow_mut()(id)?;
            if bytes.len() as u64 != *length {
                return Err(layrs_store::scm::StoreError::Corruption {
                    message: "prepared chunk length changed".into(),
                });
            }
            layrs_core::scm::Chunk::verified(id, bytes, whole.contains(id))
                .map(Some)
                .map_err(|e| layrs_store::scm::StoreError::Corruption {
                    message: e.to_string(),
                })
        };
        let scope = super::admission::memo_scope_of(store.store_id(), store.layout().root());
        CompositeAdmissionResolver::bounded(&reader, batch)
            .and_then(|r| {
                r.with_chunk_source(&resolve)
                    .with_memo_scope(scope)
                    .validate_batch()
            })
            .map_err(error)?;
        // The attempt counted under the checkout lock still holds.
        if attempts_of(&*connection.lock().map_err(error)?, worktree_id, batch)? + 1 != attempt {
            return Err(error("concurrent materialization attempt"));
        }
        let plan = RecoveryPlan {
            id: recovery_id.clone(),
            worktree_id: worktree_id.clone(),
            batch_digest: batch.request_digest().to_string(),
            old_operation: worktree.active_operation_id().clone(),
            new_operation: change.new_operation_id().clone(),
            checkout_root: worktree.checkout_root().to_owned(),
            filesystem_identity: worktree.filesystem_identity().to_owned(),
            attempt_folder: (!fresh).then(|| attempt_name.clone()),
            paths: evidence.take().unwrap_or_default(),
        };
        let root = worktree.checkout_root().to_owned();
        let identity = worktree.filesystem_identity().to_owned();
        if !fresh && (root != staged_root || identity != staged_identity) {
            return Err(error("checkout changed between staging and journal"));
        }
        drop(reader);
        drop(cas);
        // An interrupted write must be recovered first.
        if super::recovery::is_unfinished(&*connection.lock().map_err(error)?, worktree_id)
            .map_err(error)?
        {
            return Err(error("worktree_needs_repair: pending checkout journal"));
        }
        let connection = connection.into_inner().map_err(error)?;
        connection.execute_batch("ROLLBACK").map_err(error)?;
        if held {
            // Each commit flushes the WAL: the journal is durable at its
            // commit, before any checkout path moves.
            connection
                .pragma_update(None, "synchronous", "FULL")
                .map_err(error)?;
        }
        // The journal is created on the same writer.
        let mut journal = NativeRecovery::with_writer(&store, connection);
        let now_ms = faults.lease_time_ms()?;
        let lease = if fresh {
            journal.create(&plan, now_ms).map_err(error)?;
            None
        } else {
            Some(
                journal
                    .create_and_claim(&plan, &owner, now_ms)
                    .map_err(error)?,
            )
        };
        journal_committed.set(true);
        if held {
            // Durable at its commit; the session goes on to the metadata
            // commit, whose checked checkpoint ends it.
            let writer = journal.into_writer();
            writer
                .pragma_update(None, "synchronous", "NORMAL")
                .map_err(error)?;
            // Writer first: on an early return it closes (checkpointing its
            // WAL) before the Store lock is released.
            return Ok((root, identity, lease, Some((writer, store, locked_at_ms))));
        }
        // Durable before any checkout path moves.
        journal.finish().map_err(error)?;
        Ok((root, identity, lease, None))
    })();
    let (checkout_root, identity, lease, held_session) = match journaled {
        Ok(journaled) => journaled,
        Err(failure) => {
            // Without a journal nothing refers to the staged files.
            if let Some((backups, backup, staged, written)) =
                prestaged.take().filter(|_| !journal_committed.get())
            {
                drop((backup, staged, written));
                discard_attempt(&backups, attempt_name.as_ref());
            }
            return Err(failure);
        }
    };
    faults.check(MaterializationPoint::AfterJournal)?;
    if fresh {
        return fresh::write(
            &fresh::FreshCheckout {
                store: &bound,
                worktree_id,
                checkout_root: &checkout_root,
                identity: &identity,
                recovery_id: &recovery_id,
                owner: &owner,
                batch,
                faults,
            },
            &paths,
            &next,
            sources,
        );
    }
    let (backups, backup, staged, written) =
        prestaged.ok_or_else(|| error("existing checkout was not staged"))?;
    let lease = lease.ok_or_else(|| error("staged journal holds no lease"))?;
    debug_assert_eq!(
        (&checkout_root, &identity),
        (&staged_root, &staged_identity)
    );
    let mut lease = LeaseKeeper::new(&bound, lease, faults).holding_store(held_session.is_some());
    let phases = crate::perf::span("materialize.phases");
    // What each moved original looked like once proven equal to its tracked
    // content: the completed attempt deletes only backups still exactly so.
    let mut sealed: Vec<(String, BackupSeal)> = Vec::new();
    // Phase one moves every changed original out of the way before any new
    // directory/file is created. A prefix may change from file to directory.
    // The moves are made durable together, before anything is removed or
    // installed: recovery finds each original at its path or in the backup,
    // whichever moves a crash kept. The backup first: an original's new name
    // is durable before the loss of the old one is.
    let moved_durable = |parents: &mut BTreeMap<&str, PinnedDirectory>| -> io::Result<()> {
        if !ordered && !parents.is_empty() {
            backup.sync()?;
            let parents: Vec<_> = parents.values().collect();
            crate::in_parallel(&parents, 1, |parent| parent.sync())?;
        }
        parents.clear();
        Ok(())
    };
    let mut moved_from: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
    for (index, path) in paths.iter().enumerate() {
        lease.tick()?;
        checkout.verify_path_identity()?;
        if let Some(content) = prior.get(path).copied() {
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            if !moved_from.contains_key(directory) {
                // Bounded open handles.
                if moved_from.len() >= 64 {
                    moved_durable(&mut moved_from)?;
                }
                let (parent, _) = checkout.existing_parent(Path::new(path))?;
                moved_from.insert(directory, parent);
            }
            let parent = &moved_from[directory];
            parent.verify_path_identity()?;
            let original = parent.open_leaf(name.as_ref())?;
            if !matches_content(Some(&original), Some(content), &mut || lease.tick())? {
                return Err(error(
                    "checkout leaf changed before replacement; original retained",
                ));
            }
            if original.rename_to(&backup, format!("old-{index}").as_ref())? {
                return Err(error("backup already exists"));
            }
            let protected = backup.open_leaf(format!("old-{index}").as_ref())?;
            if !matches_content(Some(&protected), Some(content), &mut || lease.tick())? {
                return Err(error(
                    "checkout leaf changed during backup; moved entry retained",
                ));
            }
            if let Some(seal) = BackupSeal::of(&protected) {
                sealed.push((format!("old-{index}"), seal));
            }
            faults.check(MaterializationPoint::AfterBackup)?;
        }
    }
    moved_durable(&mut moved_from)?;
    // Only remove empty directories that obstruct a desired leaf. Unexpected
    // children make the native nonrecursive removal fail with backups retained.
    // Only changed paths can be obstructed: an unchanged desired leaf is
    // already that exact leaf (precheck), and a directory replaced by a leaf
    // only held changed paths. Recovery passes its changed paths the same way.
    let changed = |path: &&str| paths.binary_search(path).is_ok();
    clear_obstructing_directories(
        &checkout,
        prior.keys().copied().filter(changed),
        next.keys().copied().filter(changed),
        &mut || lease.tick(),
    )?;
    faults.check(MaterializationPoint::AfterDirectoryRemoval)?;
    // Installs are made durable together, before the postcheck and the
    // metadata commit. Recovery decides each path independently (staged leaf
    // still in the backup, or installed leaf at its path, both fingerprinted),
    // so it never relies on one install being durable before the next; the
    // commit is what needs every install durable: each directory is synced
    // below, or (`ordered`, one NTFS volume) the one barrier after the last
    // install makes every earlier rename durable. Staged bytes are not
    // flushed (git-like contract above).
    let installs_durable = |installed: &mut BTreeMap<&str, PinnedDirectory>| -> io::Result<()> {
        let folders: Vec<_> = installed.values().collect();
        crate::in_parallel(&folders, 1, |folder| sync(folder))?;
        installed.clear();
        Ok(())
    };
    let mut installed_into: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
    let mut installed_any = false;
    for path in &paths {
        let _install = crate::perf::span("phases.install");
        lease.tick()?;
        checkout.verify_path_identity()?;
        if let Some(file) = staged.get(path) {
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            // One ensured parent per directory; its path binding is still
            // verified before every install into it. It and its ancestors
            // (one may be new) are synced below, or made durable by the
            // barrier on one NTFS volume.
            if !installed_into.contains_key(directory) {
                // Bound open handles: make the installs so far durable early.
                if installed_into.len() >= 64 {
                    installs_durable(&mut installed_into)?;
                }
                ensure_directory(&checkout, directory, &mut installed_into)?;
            }
            let parent = &installed_into[directory];
            parent.verify_path_identity()?;
            if file.rename_to(parent, std::ffi::OsStr::new(name))? {
                return Err(error(
                    "checkout path appeared during materialization; original backup retained",
                ));
            }
            installed_any = true;
        }
        faults.check(MaterializationPoint::AfterPath)?;
    }
    lease.tick()?;
    installs_durable(&mut installed_into)?;
    if installed_any {
        sync(&backup)?;
    }
    if ordered {
        // The one barrier: flushing a new file on the volume persists the
        // NTFS journal through every rename above, and the device cache.
        let _span = crate::perf::span("materialize.ntfs_barrier");
        let name = format!("barrier-{}", std::process::id());
        let mut marker = backup.create_file(name.as_ref())?;
        use std::io::Write as _;
        let flushed = marker
            .file_mut()
            .write_all(b"layrs materialization barrier\n")
            .and_then(|()| marker.file().sync_all());
        // A marker that cannot be removed (held open by a scanner) stays in
        // the attempt folder like any unpurged backup: only the flush counts.
        let _ = marker.unlink();
        flushed?;
    }
    drop(installed_into);
    drop(phases);
    let postcheck = crate::perf::span("materialize.postcheck");
    // A change index (ADR 0025) learns each file proven below, with the
    // handle's metadata, as of no later than this instant.
    let indexed = super::change_index::ChangeIndex::is_enabled(store_root, worktree_id);
    let proven_at = super::change_index::now();
    let mut proven: Vec<(String, super::change_index::IndexEntry)> = Vec::new();
    // A file this materialization installed is vouched for through the very
    // handle that wrote its proven bytes: still that file at exactly that
    // path, same length and modification time as right after the write.
    // Reopening and rehashing it by path is what made fresh checkouts slow
    // (the antivirus scans every new file on its first open). Untouched
    // paths, listings and identities are rechecked as before.
    let mut trust = |path: &str, full: &Path| -> Option<super::checkout::TrustedFile> {
        let file = staged.get(path)?.regular_file()?;
        let CheckoutProjectionContent::File {
            file_id,
            byte_length,
            executable,
        } = next.get(path).copied()?
        else {
            return None;
        };
        let stamp = written.get(path)?;
        let metadata = file.file().metadata().ok()?;
        let now = StagedStamp {
            length: metadata.len(),
            modified: metadata.modified().ok(),
        };
        let trusted = stamp.modified.is_some()
            && *stamp == now
            && now.length == *byte_length
            && file.is_at(full);
        if trusted && indexed {
            if let Some(stat) = super::change_index::StatKey::of(&metadata) {
                proven.push((
                    path.to_owned(),
                    super::change_index::IndexEntry {
                        file_id: file_id.clone(),
                        length: *byte_length,
                        executable: *executable,
                        stat,
                        verified_at: proven_at,
                        native: None,
                    },
                ));
            }
        }
        trusted.then(|| super::checkout::TrustedFile {
            file_id: file_id.clone(),
            length: *byte_length,
            executable: *executable,
        })
    };
    if !touched_paths_installed(
        &checkout,
        Path::new(&checkout_root),
        &paths,
        &next,
        &mut trust,
        &mut || lease.tick(),
    )? {
        return Err(error(
            "checkout changed during materialization; backup retained",
        ));
    }
    drop(postcheck);
    // Closing a freshly written file is where the antivirus scans it: close
    // the staged handles on a few threads while the metadata commits. They
    // are joined before this function returns.
    let closer = close_in_background(staged.into_values().collect());
    faults.check(MaterializationPoint::BeforeMetadata)?;
    let metadata = crate::perf::span("materialize.metadata_and_complete");
    // The metadata transaction itself checks the permit, the `applying` state,
    // the batch digest and that no lease expired or was released, which is
    // stronger than a heartbeat: renew only when one is due.
    lease.tick()?;
    // The metadata and the completed journal commit in one transaction: a crash
    // leaves the old state with an unfinished journal, or the new state.
    let clock = || {
        faults
            .lease_time_ms()
            .map_err(|failure| layrs_store::scm::StoreError::Backend {
                message: format!("lease clock: {failure}"),
            })
    };
    let mut repository = bound.bind_repository(NativeScmRepository::for_materialization(
        store_root,
        lease.lease.clone(),
    ));
    let (outcome, mut held_store) = std::thread::scope(|scope| {
        if indexed {
            // While the batch commits, as a fast-forward does (`direct`): an
            // index bound to a transition whose commit then fails is only a
            // miss for the next command.
            scope.spawn(|| {
                let _span = crate::perf::span("materialize.change_index");
                let index = super::change_index::ChangeIndex::load(store_root, worktree_id);
                if let Some(mut index) = index {
                    // Entries written against the prior projection are resolved
                    // by it, then the index is bound to the new one.
                    index.resolve(before);
                    let digest = super::change_index::projection_digest(after);
                    record_index(index, store_root, &paths, proven, |index| {
                        index.bind_digested(&projection, after, &digest);
                    });
                }
            });
        }
        match held_session {
            Some((writer, store, locked_at_ms)) => repository
                .apply_batch_completing_held(
                    &store,
                    writer,
                    locked_at_ms,
                    batch,
                    sources.chunks,
                    &mut sources.read_chunk,
                    &clock,
                )
                .map(|outcome| (outcome, Some(store))),
            None => repository
                .apply_batch_completing(batch, sources.chunks, &mut sources.read_chunk, &clock)
                .map(|outcome| (outcome, None)),
        }
    })
    .map_err(io::Error::other)?;
    faults.check(MaterializationPoint::AfterMetadata)?;
    if matches!(outcome, ApplyBatchOutcome::AlreadyApplied { .. }) {
        // A replayed batch wrote nothing: its journal is completed alone.
        drop(held_store.take());
        lease.tick()?;
        recover::complete(&bound, &lease.lease, faults)?;
    }
    // Closing the staged handles and purging backups need no Store lock: a
    // held session ends here.
    drop(held_store);
    drop(metadata);
    {
        let _close = crate::perf::span("materialize.close_staged");
        drop(closer);
    }
    {
        // The completed journal no longer needs its originals: each was proven
        // equal to tracked content (durable in the CAS) before it moved, so
        // keeping them only doubled the disk use of every replaced file.
        // Best effort: a leftover backup is harmless and never read again.
        let _purge = crate::perf::span("materialize.purge_backup");
        purge_completed_backup(&backups, backup, attempt_name.as_ref(), &sealed, true);
    }
    Ok(outcome)
}

/// Records in the change index, resolved against the prior projection, what a
/// transition proved of the `paths` it wrote; `bind` binds it to the new one.
/// A cache: failing to record it only makes the next capture read more.
fn record_index(
    mut index: super::change_index::ChangeIndex,
    store_root: &Path,
    paths: &[&str],
    proven: Vec<(String, super::change_index::IndexEntry)>,
    bind: impl FnOnce(&mut super::change_index::ChangeIndex),
) {
    for path in paths {
        index.remove_path(path);
    }
    for (path, entry) in proven {
        index.insert(path, entry);
    }
    bind(&mut index);
    if index.save(store_root).is_err() {
        crate::perf::count("materialize.change_index_unsaved", 1);
    }
}

/// Journals of `batch` already recorded for `worktree` (its attempts).
fn attempts_of(
    connection: &rusqlite::Connection,
    worktree: &WorktreeId,
    batch: &WriteBatch,
) -> io::Result<u64> {
    connection
        .query_row(
            "SELECT count(*) FROM recovery_journals WHERE worktree_id=?1 AND batch_digest=?2",
            rusqlite::params![worktree.as_str(), batch.request_digest().to_string()],
            |row| row.get(0),
        )
        .map_err(error)
}

/// The file whose exclusive lock serializes a Worktree's checkout writes.
fn checkout_lock_name(worktree: &WorktreeId) -> String {
    format!(
        "checkout-{}.lock",
        blake3::hash(worktree.as_str().as_bytes()).to_hex()
    )
}

/// Pins `directory` (a checkout path, `""` at the root) and its ancestors
/// in `pinned`, creating those that do not exist, without syncing any.
fn ensure_directory<'p>(
    checkout: &PinnedDirectory,
    directory: &'p str,
    pinned: &mut BTreeMap<&'p str, PinnedDirectory>,
) -> io::Result<()> {
    if pinned.contains_key(directory) {
        return Ok(());
    }
    let folder = if directory.is_empty() {
        checkout.try_clone()?
    } else {
        let (parent, name) = directory.rsplit_once('/').unwrap_or(("", directory));
        ensure_directory(checkout, parent, pinned)?;
        pinned[parent].ensure_child_unsynced(name.as_ref())?
    };
    pinned.insert(directory, folder);
    Ok(())
}

/// The name prefix of this Worktree's attempt folders: only a holder of
/// its checkout lock creates or sweeps them.
fn attempt_prefix(worktree: &WorktreeId) -> String {
    let digest = blake3::hash(worktree.as_str().as_bytes()).to_hex();
    format!("w{}", &digest.as_str()[..16])
}

/// The attempt folders the journals of `worktree` name.
fn journaled_attempt_folders(
    connection: &rusqlite::Connection,
    worktree: &WorktreeId,
) -> io::Result<std::collections::BTreeSet<String>> {
    connection
        .prepare(
            "SELECT attempt_folder FROM recovery_journals
             WHERE worktree_id=?1 AND attempt_folder IS NOT NULL",
        )
        .and_then(|mut statement| {
            statement
                .query_map([worktree.as_str()], |row| row.get(0))?
                .collect()
        })
        .map_err(error)
}

/// Best effort, for a retired Worktree (`room drop`): its attempt folders that
/// no journal names, staged by a process stopped before writing its journal.
/// Skipped while another process holds the Worktree's checkout lock.
pub fn sweep_retired_attempts(
    store_root: &Path,
    store_identity: &str,
    metadata_identity: &str,
    worktree_id: &WorktreeId,
) -> io::Result<()> {
    // Staging only ever runs under this lock: a Worktree that never took it
    // has no attempt folder, and its lock file is not created now.
    if !store_root
        .join("metadata")
        .join(checkout_lock_name(worktree_id))
        .is_file()
    {
        return Ok(());
    }
    let store = BoundStore::pin(store_root, store_identity, metadata_identity)?;
    let _checkout_lock = lock_checkout_in(&store.open()?, worktree_id)?;
    sweep_after_recovery(&store, worktree_id);
    Ok(())
}

/// Best effort, during a recovery (under the checkout lock): this
/// Worktree's attempt folders that no journal names, as a materialization
/// does before staging. A Worktree never materialized again is still
/// cleaned when it is recovered.
fn sweep_after_recovery(store: &BoundStore<'_>, worktree: &WorktreeId) {
    let journaled = open(store.root)
        .ok()
        .and_then(|store| journaled_attempt_folders(&*store.connection().ok()?, worktree).ok());
    let Some(journaled) = journaled else {
        return;
    };
    if store.verify().is_err() {
        return;
    }
    if let Ok(backups) = store.metadata.open_child(BACKUPS.as_ref()) {
        sweep_unjournaled_attempts(&backups, worktree, &journaled);
    }
}

/// Best effort, under the checkout lock: removes this Worktree's attempt
/// folders that no journal names (a process stopped between staging and
/// writing its journal) and that hold only staged files. Any other folder,
/// of another Worktree or with other content, is left alone.
fn sweep_unjournaled_attempts(
    backups: &PinnedDirectory,
    worktree: &WorktreeId,
    journaled: &std::collections::BTreeSet<String>,
) {
    let prefix = format!("{}-", attempt_prefix(worktree));
    let Ok(entries) = fs::read_dir(backups.display_path()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let unjournaled = name.to_str().is_some_and(|name| {
            name.starts_with(&prefix) && name.contains("-attempt-") && !journaled.contains(name)
        });
        if unjournaled {
            crate::perf::count("materialize.swept_attempt", 1);
            discard_attempt(backups, &name);
        }
    }
}

/// The attempt's folder, empty and created durably (a synced creation). A
/// folder of the same attempt left by a process that stopped before writing
/// its journal holds only staged files and barrier markers, which are
/// removed first. Anything else refuses: an original is only ever moved
/// into the folder of an attempt whose journal is applying.
fn empty_attempt_folder(
    backups: &PinnedDirectory,
    name: &std::ffi::OsStr,
) -> io::Result<PinnedDirectory> {
    match backups.open_child(name) {
        Ok(existing) => {
            clear_staged(&existing)?;
            drop(existing);
            backups.remove_empty_child(name)?;
        }
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => {}
        Err(failure) => return Err(failure),
    }
    // Synced by the caller before a journal refers to it; never under git's
    // contract for a fast-forward (a crash may lose it).
    let attempt = backups.create_new_child_unsynced(name)?;
    attempt.verify_path_identity()?;
    Ok(attempt)
}

/// Removes the staged files (`new-*`) and barrier markers of an attempt
/// folder that no journal refers to; refuses anything else.
fn clear_staged(folder: &PinnedDirectory) -> io::Result<()> {
    for entry in fs::read_dir(folder.display_path())? {
        let name = entry?.file_name();
        let staged = name
            .to_str()
            .is_some_and(|name| name.starts_with("new-") || name.starts_with("barrier-"));
        if !staged {
            return Err(error(
                "worktree_needs_repair: unexpected entry in an attempt folder without a journal",
            ));
        }
        folder.unlink_file(&name)?;
    }
    Ok(())
}

/// Best effort: the attempt folder of a materialization that wrote no
/// journal. Left in place on failure (the next attempt clears it).
fn discard_attempt(backups: &PinnedDirectory, name: &std::ffi::OsStr) {
    if let Ok(folder) = backups.open_child(name) {
        if clear_staged(&folder).is_ok() {
            drop(folder);
            let _ = backups.remove_empty_child(name);
        }
    }
}

/// Identity and metadata of a moved original, observed right after it was
/// proven equal to its tracked content.
#[derive(PartialEq, Eq)]
struct BackupSeal {
    identity: String,
    length: u64,
    modified: Option<std::time::SystemTime>,
}
impl BackupSeal {
    fn of(leaf: &PinnedLeaf) -> Option<Self> {
        let Some(file) = leaf.regular_file() else {
            // A symlink never changes in place: its identity and target length
            // seal it.
            return Some(Self {
                identity: leaf.any_identity_token(),
                length: leaf.link_target().ok()??.len() as u64,
                modified: None,
            });
        };
        let metadata = file.file().metadata().ok()?;
        Some(Self {
            identity: file.identity_token(),
            length: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }
}

/// Removes a completed attempt's backups: only the journal's own `old-N`
/// entries, through the pinned backup directory (never a path that could be
/// substituted), each reopened and still the very file proven equal to its
/// tracked content (same identity, length and modification time). Anything
/// else, an entry that cannot be checked or deleted included, is retained,
/// and so is the attempt's directory. A writer still holding the file makes
/// the check fail (Windows); one that wrote and closed changed its metadata.
/// The remaining window between check and deletion is the one git's
/// checkout also has.
fn purge_completed_backup(
    backups: &PinnedDirectory,
    backup: PinnedDirectory,
    name: &std::ffi::OsStr,
    sealed: &[(String, BackupSeal)],
    synced: bool,
) {
    let mut deleted = 0usize;
    for (name, seal) in sealed {
        // On Windows the check holds the file against writers: an open that
        // must refuse any existing write handle fails if another process
        // still holds one, and the backup is then retained.
        #[cfg(windows)]
        let checked = backup
            .open_immutable_file(name.as_ref())
            .map(PinnedLeaf::File);
        #[cfg(not(windows))]
        let checked = backup.open_leaf(name.as_ref());
        let unchanged = checked.is_ok_and(|leaf| {
            BackupSeal::of(&leaf).is_some_and(|now| {
                now.identity == seal.identity
                    && now.length == seal.length
                    && now.modified == seal.modified
            })
        });
        if unchanged && backup.unlink_file(name.as_ref()).is_ok() {
            deleted += 1;
        }
    }
    drop(backup);
    if deleted == sealed.len() {
        let _ = if synced {
            backups.remove_empty_child(name)
        } else {
            backups.remove_empty_child_unsynced(name)
        };
    }
}

/// Drops `leaves` on a few threads; the returned guard joins them on drop.
fn close_in_background(leaves: Vec<PinnedLeaf>) -> BackgroundClose {
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8);
    let per = leaves.len().div_ceil(threads).max(1);
    let mut leaves = leaves;
    let mut workers = Vec::new();
    while !leaves.is_empty() {
        let batch = leaves.split_off(leaves.len().saturating_sub(per));
        match std::thread::Builder::new().spawn(move || drop(batch)) {
            Ok(worker) => workers.push(worker),
            // Could not spawn: the batch was moved into the failed closure
            // and is dropped (closed) here, on this thread.
            Err(_) => {}
        }
    }
    BackgroundClose(workers)
}

struct BackgroundClose(Vec<std::thread::JoinHandle<()>>);

impl Drop for BackgroundClose {
    fn drop(&mut self) {
        for worker in self.0.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Length and modification time of a staged file right after its bytes were
/// written; the postcheck trusts an installed file only while both still
/// hold through the handle that wrote it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct StagedStamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
}

type Staged<'a> = (
    BTreeMap<&'a str, PinnedLeaf>,
    Vec<RecoveryPath>,
    BTreeMap<&'a str, StagedStamp>,
);

/// Writes every new leaf into the backup directory as `new-{index}` (file
/// bytes verified against their FileId while written) and builds the journal
/// evidence, including each staged file's identity.
fn stage_all<'a>(
    backup: &PinnedDirectory,
    paths: &[&'a str],
    prior: &ByPath<'a>,
    next: &ByPath<'a>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<Staged<'a>> {
    // Each staged file stays open until the commit.
    crate::secure_fs::raise_open_file_limit();
    let jobs: Vec<sources::StageJob<'_>> = paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| match next.get(path).copied() {
            Some(CheckoutProjectionContent::File {
                file_id,
                byte_length,
                ..
            }) => Some(sources::StageJob {
                index,
                path,
                file_id,
                length: *byte_length,
            }),
            _ => None,
        })
        .collect();
    let mut written = sources::stage_files(backup, &jobs, sources)?;
    let mut staged = BTreeMap::new();
    let mut evidence = Vec::with_capacity(paths.len());
    let mut stamps = BTreeMap::new();
    for (index, path) in paths.iter().enumerate() {
        let mut staged_file = None;
        match next.get(path).copied() {
            Some(CheckoutProjectionContent::File { executable, .. }) => {
                let file = written
                    .remove(&index)
                    .ok_or_else(|| error("staged file is missing"))?;
                set_executable(file.file(), *executable)?;
                let metadata = file.file().metadata()?;
                stamps.insert(
                    *path,
                    StagedStamp {
                        length: metadata.len(),
                        modified: metadata.modified().ok(),
                    },
                );
                staged_file = Some(StagedFile {
                    identity: file.identity_token(),
                    length: metadata.len(),
                    modified: modified_nanos(&metadata),
                });
                staged.insert(*path, PinnedLeaf::File(file));
            }
            Some(CheckoutProjectionContent::Symlink { target }) => {
                staged.insert(
                    *path,
                    backup.create_symlink(format!("new-{index}").as_ref(), target)?,
                );
            }
            None => {}
        }
        evidence.push(RecoveryPath {
            path: (*path).to_owned(),
            evidence: PathEvidence {
                before: prior.get(path).map(|content| (*content).clone()),
                after: next.get(path).map(|content| (*content).clone()),
                staged: staged_file,
            },
        });
    }
    Ok((staged, evidence, stamps))
}

/// Pre-journal check of exactly the touched paths (see the precheck).
fn touched_paths_match(
    checkout: &PinnedDirectory,
    root: &Path,
    paths: &[&str],
    prior: &ByPath<'_>,
) -> io::Result<bool> {
    // A fresh, empty checkout (worktree creation) has nothing to compare.
    if prior.is_empty() && fs::read_dir(root)?.next().is_none() {
        return Ok(true);
    }
    for path in paths {
        let current = current_file(checkout, path)?;
        if !matches_content(current.as_ref(), prior.get(path).copied(), &mut || Ok(()))? {
            return Ok(false);
        }
        if prior.contains_key(path) {
            continue;
        }
        // A new leaf may only take the place of a directory that is empty or
        // whose tracked content this transition removes (the obstruction pass
        // then removes it), and every existing ancestor must be a directory
        // or a tracked file this transition removes.
        let tracked_below = |directory: &str| {
            let prefix = format!("{directory}/");
            prior
                .range_from(prefix.as_str())
                .next()
                .is_some_and(|(p, _)| p.starts_with(&prefix))
        };
        if let Ok(meta) = fs::symlink_metadata(root.join(path)) {
            if !meta.is_dir()
                || (!tracked_below(path) && fs::read_dir(root.join(path))?.next().is_some())
            {
                return Ok(false);
            }
            // Without a capture first, the directory may also hold untracked or
            // ignored entries: refused before any journal, as git refuses,
            // instead of failing to remove it after the originals moved.
            if tracked_below(path) {
                only_removed_tracked_below(root, path, paths, prior)?;
            }
        }
        for (end, _) in path.match_indices('/') {
            let ancestor = &path[..end];
            if let Ok(meta) = fs::symlink_metadata(root.join(ancestor)) {
                if !meta.is_dir() && !prior.contains_key(ancestor) {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

/// Every leaf under `directory` (which a new leaf replaces) is a tracked path
/// this transition removes, and every folder under it holds one: the
/// obstruction pass removes exactly the parents of removed tracked paths. Any
/// other entry, an empty untracked folder included, refuses before any journal.
fn only_removed_tracked_below(
    root: &Path,
    directory: &str,
    paths: &[&str],
    prior: &ByPath<'_>,
) -> io::Result<()> {
    let removed_below = |folder: &str| {
        let prefix = format!("{folder}/");
        prior
            .range_from(prefix.as_str())
            .take_while(|(path, _)| path.starts_with(&prefix))
            .any(|(path, _)| paths.binary_search(path).is_ok())
    };
    let mut pending = vec![directory.to_owned()];
    while let Some(folder) = pending.pop() {
        for entry in fs::read_dir(root.join(&folder))? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| error("checkout filename is not UTF-8"))?;
            let path = format!("{folder}/{name}");
            if entry.file_type()?.is_dir() {
                if !removed_below(&path) {
                    return Err(error(format!(
                        "untracked files in {directory} would be removed by this operation: move them first"
                    )));
                }
                pending.push(path);
            } else if !prior.contains_key(path.as_str())
                || paths.binary_search(&path.as_str()).is_err()
            {
                return Err(error(format!(
                    "untracked files in {directory} would be removed by this operation: move them first"
                )));
            }
        }
    }
    Ok(())
}

/// Post-install check of exactly the touched paths: each new leaf holds its
/// `after` content (vouched for by the handle that wrote it, else read and
/// fingerprinted) and each removed path is absent.
fn touched_paths_installed(
    checkout: &PinnedDirectory,
    root: &Path,
    paths: &[&str],
    next: &ByPath<'_>,
    trust: &mut dyn FnMut(&str, &Path) -> Option<super::checkout::TrustedFile>,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    checkout.verify_path_identity()?;
    for path in paths {
        progress()?;
        if matches!(next.get(path), Some(CheckoutProjectionContent::File { .. }))
            && trust(
                path,
                &path
                    .split('/')
                    .fold(root.to_path_buf(), |full, part| full.join(part)),
            )
            .is_some()
        {
            continue;
        }
        let current = current_file(checkout, path)?;
        if !matches_content(current.as_ref(), next.get(path).copied(), &mut *progress)? {
            return Ok(false);
        }
    }
    checkout.verify_path_identity()?;
    Ok(true)
}

/// Missing parent or a regular-file ancestor means this leaf is absent. An
/// actual directory at this leaf is also absence in the flattened file view.
fn current_file(checkout: &PinnedDirectory, path: &str) -> io::Result<Option<PinnedLeaf>> {
    let (parent, name) = match checkout.existing_parent(Path::new(path)) {
        Ok(value) => value,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    match parent.open_leaf(&name) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => match parent.open_child_for_traversal(&name) {
            Ok(_) => Ok(None),
            Err(_) => Err(e),
        },
    }
}

fn clear_obstructing_directories<'a>(
    checkout: &PinnedDirectory,
    old: impl Iterator<Item = &'a str>,
    desired: impl Iterator<Item = &'a str>,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let leaves = desired.collect::<std::collections::BTreeSet<_>>();
    let mut candidates = leaves
        .iter()
        .map(|s| (*s).to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    for path in old {
        progress()?;
        for (index, _) in path.match_indices('/') {
            let directory = &path[..index];
            if leaves.contains(directory)
                || directory
                    .match_indices('/')
                    .any(|(i, _)| leaves.contains(&directory[..i]))
            {
                candidates.insert(directory.to_owned());
            }
        }
    }
    let mut candidates = candidates.into_iter().collect::<Vec<_>>();
    candidates.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| b.cmp(a))
    });
    for path in candidates {
        progress()?;
        checkout.verify_path_identity()?;
        let (parent, name) = match checkout.existing_parent(Path::new(&path)) {
            Ok(value) => value,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        };
        match parent.open_child_for_traversal(&name) {
            Ok(directory) => {
                directory.verify_path_identity()?;
                drop(directory);
                parent.remove_empty_child(&name)?;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn now_ms() -> io::Result<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(error)?
        .as_millis()
        .try_into()
        .map_err(error)
}
fn error(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}
fn set_executable(file: &fs::File, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(if executable {
            0o755
        } else {
            0o644
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        if executable {
            Err(error(
                "executable bit cannot be materialized on this platform",
            ))
        } else {
            Ok(())
        }
    }
}

/// `lock_checkout` in an open, bound session.
fn lock_checkout_in(
    store: &super::NativeStoreOpen,
    worktree: &WorktreeId,
) -> io::Result<PinnedFile> {
    let metadata = PinnedDirectory::open(store.layout().metadata_dir())?;
    let name = checkout_lock_name(worktree);
    let file = match metadata.create_file(name.as_ref()) {
        Ok(file) => {
            file.file().sync_all()?;
            metadata.sync()?;
            file
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => metadata.open_file(name.as_ref())?,
        Err(e) => return Err(e),
    };
    fs2::FileExt::try_lock_exclusive(file.file())?;
    Ok(file)
}

/// Whether `current` is the very file this materialization staged for the
/// path (identity journaled with the evidence before any install) and, with
/// `unchanged`, still has the length and modification time journaled right
/// after our write (nothing wrote to it since).
fn staged_by_us(current: Option<&PinnedLeaf>, evidence: &PathEvidence, unchanged: bool) -> bool {
    let (Some(current), Some(staged)) = (current, &evidence.staged) else {
        return false;
    };
    if current.identity_token().as_deref() != Some(staged.identity.as_str()) {
        return false;
    }
    if !unchanged {
        return true;
    }
    let Some(metadata) = current
        .regular_file()
        .and_then(|file| file.file().metadata().ok())
    else {
        return false;
    };
    // A mode change keeps identity, length and modification time.
    let mode_kept = matches!(
        evidence.after,
        Some(CheckoutProjectionContent::File { executable, .. })
            if has_mode(&metadata, executable)
    );
    mode_kept
        && staged.modified.is_some()
        && staged.modified == modified_nanos(&metadata)
        && staged.length == metadata.len()
}

fn modified_nanos(metadata: &fs::Metadata) -> Option<u64> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// Whether the file is executable exactly as asked, where that can be told.
#[cfg(unix)]
fn has_mode(metadata: &fs::Metadata, executable: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;
    executable == (metadata.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
fn has_mode(_: &fs::Metadata, _: bool) -> bool {
    true
}

/// Whether `leaf` holds exactly `expected` (nothing, when none), read without
/// loading the file into memory.
fn matches_content(
    leaf: Option<&PinnedLeaf>,
    expected: Option<&CheckoutProjectionContent>,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    let (leaf, expected) = match (leaf, expected) {
        (Some(leaf), Some(expected)) => (leaf, expected),
        (leaf, expected) => return Ok(leaf.is_none() && expected.is_none()),
    };
    let link = leaf.link_target()?;
    let (file_id, byte_length, executable) = match expected {
        CheckoutProjectionContent::Symlink { target } => return Ok(link.as_ref() == Some(target)),
        CheckoutProjectionContent::File { .. } if link.is_some() => return Ok(false),
        CheckoutProjectionContent::File {
            file_id,
            byte_length,
            executable,
        } => (file_id, *byte_length, *executable),
    };
    let mut source = leaf
        .regular_file()
        .ok_or_else(|| error("unsupported checkout leaf"))?
        .file();
    let metadata = source.metadata()?;
    if metadata.len() != byte_length || !has_mode(&metadata, executable) {
        return Ok(false);
    }
    source.seek(SeekFrom::Start(0))?;
    let mut hash = blake3::Hasher::new();
    hash.update(b"layrs-file-v1\0");
    let mut buffer = [0u8; 64 * 1024];
    loop {
        progress()?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(file_id.as_str() == format!("blake3:{}", hash.finalize().to_hex()))
}

#[cfg(test)]
mod held_scope_tests {
    use super::*;
    use layrs_core::scm::FileId;

    fn file(length: u64) -> CheckoutProjectionContent {
        CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(&length.to_le_bytes()),
            byte_length: length,
            executable: false,
        }
    }

    /// The held session's bounds: past any of them, or on a file/directory
    /// switch, a materialization takes the lease path.
    #[test]
    fn held_scope_bounds() {
        let names: Vec<String> = (0..65).map(|n| format!("f{n:02}")).collect();
        let small = file(10);
        let paths = |count: usize| {
            names[..count]
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
        };
        let map = |count: usize, content: &'static CheckoutProjectionContent| {
            ByPath::from_pairs(names[..count].iter().map(|name| (name.as_str(), content))).unwrap()
        };
        let small: &'static CheckoutProjectionContent = Box::leak(Box::new(small));
        assert!(held_scope(&paths(64), &map(64, small), &map(64, small)));
        assert!(!held_scope(&paths(65), &map(65, small), &map(65, small)));
        assert!(!held_scope(&[], &ByPath::default(), &ByPath::default()));
        // 16 MiB together is in; one byte more is out.
        let half: &'static CheckoutProjectionContent = Box::leak(Box::new(file(8 * 1024 * 1024)));
        let over: &'static CheckoutProjectionContent =
            Box::leak(Box::new(file(8 * 1024 * 1024 + 1)));
        assert!(held_scope(&paths(1), &map(1, half), &map(1, half)));
        assert!(!held_scope(&paths(1), &map(1, half), &map(1, over)));
        // A file replaced by a directory (or the reverse) is out.
        let prior = ByPath::from_pairs([("d", small)]).unwrap();
        let next = ByPath::from_pairs([("d/a", small)]).unwrap();
        assert!(!held_scope(&["d", "d/a"], &prior, &next));
        // A symlink is out.
        let link: &'static CheckoutProjectionContent =
            Box::leak(Box::new(CheckoutProjectionContent::Symlink {
                target: "t".into(),
            }));
        assert!(!held_scope(
            &["l"],
            &ByPath::from_pairs([("l", link)]).unwrap(),
            &ByPath::default()
        ));
    }
}
