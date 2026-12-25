//! Recovery of an interrupted checkout write, from its journal. The Worktree's
//! active Operation decides: with the new metadata committed the folder keeps
//! its new content, else it gets the old one back. What the write had installed
//! is moved aside, never deleted, and an edit made since the interruption
//! refuses.
use super::*;

/// Recovers the unfinished journal of `worktree_id`, if there is one; returns
/// how many were recovered.
pub fn recover_checkout_bound_metadata(
    store_root: &Path,
    store_identity: &str,
    metadata_identity: &str,
    worktree_id: &WorktreeId,
    faults: &dyn MaterializationFaults,
) -> io::Result<usize> {
    let store = BoundStore::pin(store_root, store_identity, metadata_identity)?;
    let _checkout_lock = lock_checkout_in(&store.open()?, worktree_id)?;
    sweep_after_recovery(&store, worktree_id);
    let Some((record, lease)) = claim(&store, worktree_id, faults)? else {
        return Ok(0);
    };
    let plan = &record.plan;
    let committed = record.committed;
    let mut lease = LeaseKeeper::new(&store, lease, faults);
    match &plan.attempt_folder {
        Some(folder) => {
            let checkout =
                CheckoutReader::open(&plan.checkout_root, Some(&plan.filesystem_identity))?;
            store.verify()?;
            let mut replaced = Replaced {
                paths: &plan.paths,
                checkout: PinnedDirectory::open(checkout.root())?,
                backup: store
                    .metadata
                    .open_child_for_traversal(BACKUPS.as_ref())?
                    .open_child(folder.as_ref())?,
                lease: &mut lease,
                faults,
            };
            if committed {
                replaced.check_installed()?;
            } else {
                replaced.put_back()?;
            }
        }
        None if committed => {}
        None => {
            fresh::quarantine(
                &plan.checkout_root,
                &plan.filesystem_identity,
                &fresh::quarantine_tag(&plan.batch_digest, &plan.id),
                &mut || lease.tick(),
            )?;
            faults.check(MaterializationPoint::AfterBackup)?;
        }
    }
    lease.force()?;
    complete(&store, &lease.lease, faults)?;
    Ok(1)
}

struct Interrupted {
    plan: RecoveryPlan,
    committed: bool,
}

/// Reads and claims the Worktree's unfinished journal in one session.
fn claim(
    store: &BoundStore<'_>,
    worktree_id: &WorktreeId,
    faults: &dyn MaterializationFaults,
) -> io::Result<Option<(Interrupted, RecoveryLease)>> {
    let worktree = store
        .bind_repository(NativeScmRepository::new(store.root))
        .get_worktree(worktree_id)
        .map_err(error)?
        .ok_or_else(|| error("missing Worktree"))?;
    let mut session = store.open_exclusive()?;
    let mut journal = NativeRecovery::new(&mut session).map_err(error)?;
    let Some(RecoveryRecord { plan, owner }) = journal.unfinished(worktree_id).map_err(error)?
    else {
        return Ok(None);
    };
    if plan.checkout_root != worktree.checkout_root()
        || plan.filesystem_identity != worktree.filesystem_identity()
    {
        return Err(error("recovery checkout identity differs from Worktree"));
    }
    let committed = plan.new_operation == *worktree.active_operation_id();
    if !committed && plan.old_operation != *worktree.active_operation_id() {
        return Err(error("Worktree moved beyond pending recovery"));
    }
    // The checkout lock is ours: the process that held the lease is gone, and
    // recovery goes on in its name.
    let owner = owner.unwrap_or_else(|| format!("recovery-owner:{}", plan.id));
    let lease = journal
        .claim(&plan.id, &owner, faults.lease_time_ms()?)
        .map_err(error)?;
    Ok(Some((Interrupted { plan, committed }, lease)))
}

pub(super) fn complete(
    store: &BoundStore<'_>,
    lease: &RecoveryLease,
    faults: &dyn MaterializationFaults,
) -> io::Result<()> {
    let mut session = store.open_exclusive()?;
    let now_ms = faults.lease_time_ms()?;
    NativeRecovery::new(&mut session)
        .and_then(|mut journal| journal.complete(lease, now_ms))
        .map_err(error)
}

/// The paths an interrupted write was replacing: originals in the attempt
/// folder as `old-N`, new files installed or still staged there.
struct Replaced<'a, 'k> {
    paths: &'a [RecoveryPath],
    checkout: PinnedDirectory,
    backup: PinnedDirectory,
    lease: &'a mut LeaseKeeper<'k>,
    faults: &'a dyn MaterializationFaults,
}

impl Replaced<'_, '_> {
    /// Every new leaf is installed. One of ours whose unflushed bytes did not
    /// survive a crash (the checkout's durability contract) is kept: it shows as
    /// a working change, and its content is durable in the Store. Anything else
    /// that differs is someone's edit.
    fn check_installed(&mut self) -> io::Result<()> {
        for RecoveryPath { path, evidence } in self.paths {
            self.tick()?;
            let current = current_file(&self.checkout, path)?;
            if !self.holds(current.as_ref(), evidence.after.as_ref())?
                && !staged_by_us(current.as_ref(), evidence, false)
            {
                return Err(error(
                    "committed checkout was edited; recovery needs manual inspection",
                ));
            }
        }
        Ok(())
    }

    /// Every path gets its original content back. All new leaves go aside before
    /// any original returns: a path may have changed between file and folder.
    fn put_back(&mut self) -> io::Result<()> {
        for (index, path) in self.paths.iter().enumerate() {
            self.set_aside(index, path)?;
        }
        let holding = |content: fn(&PathEvidence) -> bool| {
            self.paths
                .iter()
                .filter(move |path| content(&path.evidence))
                .map(|path| path.path.as_str())
        };
        clear_obstructing_directories(
            &self.checkout,
            holding(|evidence| evidence.after.is_some()),
            holding(|evidence| evidence.before.is_some()),
            &mut || self.lease.tick(),
        )?;
        self.faults
            .check(MaterializationPoint::AfterDirectoryRemoval)?;
        for (index, path) in self.paths.iter().enumerate() {
            self.restore(index, &path.path)?;
        }
        for RecoveryPath { path, evidence } in self.paths {
            self.lease.tick()?;
            let current = current_file(&self.checkout, path)?;
            if !self.holds(current.as_ref(), evidence.before.as_ref())? {
                return Err(error(
                    "recovered checkout differs from original; backup retained",
                ));
            }
        }
        Ok(())
    }

    /// Moves what the write installed at a path into the attempt folder.
    fn set_aside(&mut self, index: usize, path: &RecoveryPath) -> io::Result<()> {
        self.tick()?;
        let RecoveryPath { path, evidence } = path;
        let current = current_file(&self.checkout, path)?;
        let original = self.original(index)?;
        if original.is_some() {
            if !self.holds(original.as_ref(), evidence.before.as_ref())? {
                return Err(error("original backup changed; manual inspection required"));
            }
        } else if evidence.before.is_some() {
            // Never moved, or put back already by an interrupted recovery.
            if !self.holds(current.as_ref(), evidence.before.as_ref())? {
                return Err(error(
                    "original checkout changed during recovery; manual inspection required",
                ));
            }
            return Ok(());
        }
        let Some(current) = current else {
            return Ok(());
        };
        // Our own file whose unflushed bytes did not survive goes aside too,
        // unless something wrote to it after us: its identity says where it
        // comes from, not that an edit made since may be moved.
        if !self.holds(Some(&current), evidence.after.as_ref())?
            && !staged_by_us(Some(&current), evidence, true)
        {
            return Err(error(
                "checkout edited after interruption; both current and backup preserved",
            ));
        }
        if current.rename_to(&self.backup, format!("aborted-new-{index}").as_ref())? {
            return Err(error("recovery quarantine already occupied"));
        }
        current.sync_parent()?;
        self.backup.sync()?;
        self.faults.check(MaterializationPoint::AfterBackup)
    }

    fn restore(&mut self, index: usize, path: &str) -> io::Result<()> {
        self.tick()?;
        let Some(original) = self.original(index)? else {
            return Ok(());
        };
        let (parent, name) = self.checkout.components_to_parent(Path::new(path))?;
        if original.rename_to(&parent, &name)? {
            return Err(error("checkout path appeared during recovery"));
        }
        parent.sync()?;
        self.backup.sync()?;
        self.faults.check(MaterializationPoint::AfterPath)
    }

    fn original(&self, index: usize) -> io::Result<Option<PinnedLeaf>> {
        match self.backup.open_leaf(format!("old-{index}").as_ref()) {
            Ok(file) => Ok(Some(file)),
            Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(failure) => Err(failure),
        }
    }

    fn holds(
        &mut self,
        leaf: Option<&PinnedLeaf>,
        content: Option<&CheckoutProjectionContent>,
    ) -> io::Result<bool> {
        matches_content(leaf, content, &mut || self.lease.tick())
    }

    fn tick(&mut self) -> io::Result<()> {
        self.lease.tick()?;
        self.checkout.verify_path_identity()
    }
}
