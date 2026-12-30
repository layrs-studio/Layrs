//! Recovery of an interrupted checkout write, from its journal. The new
//! metadata and the end of the journal commit together: an unfinished journal
//! means that the Worktree never moved, and its folder gets the old content
//! back. What the write had installed is moved aside, never deleted. An edit
//! made to it since refuses; one made to an original that never moved stays.
use super::*;
use leaves::{current, has_mode};

/// Recovers the unfinished journal of the Worktree, if there is one; returns how
/// many were recovered.
pub fn recover_checkout(
    target: &CheckoutTarget<'_>,
    faults: &dyn MaterializationFaults,
) -> io::Result<usize> {
    let store = BoundStore::pin(target)?;
    let _checkout_lock = lock_checkout(&store.open()?, target.worktree_id)?;
    let _ = attempt::discard_staged(&store, target.worktree_id);
    let Some((plan, lease)) = claim(&store, target.worktree_id, faults)? else {
        return Ok(0);
    };
    let mut lease = LeaseKeeper::new(&store, lease, faults);
    if let Some(folder) = &plan.attempt_folder {
        store.verify()?;
        let backups = store.metadata.open_child_for_traversal(BACKUPS.as_ref())?;
        Replaced {
            paths: &plan.paths,
            respelled: respelled(&plan.paths),
            checkout: open_checkout(&plan.checkout_root, &plan.filesystem_identity)?,
            backup: backups.open_child(folder.as_ref())?,
            lease: &mut lease,
            faults,
        }
        .put_back()?;
    } else {
        quarantine::quarantine(
            &plan.checkout_root,
            &plan.filesystem_identity,
            &quarantine::quarantine_tag(&plan.batch_digest, &plan.id),
            &mut || lease.tick(),
        )?;
        faults.check(MaterializationPoint::AfterBackup)?;
    }
    lease.force()?;
    complete(&store, &lease.lease, faults)?;
    Ok(1)
}

/// Reads and claims the Worktree's unfinished journal in one session.
fn claim(
    store: &BoundStore<'_>,
    worktree_id: &WorktreeId,
    faults: &dyn MaterializationFaults,
) -> io::Result<Option<(RecoveryPlan, RecoveryLease)>> {
    let worktree = store
        .repository()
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
    if plan.old_operation != *worktree.active_operation_id() {
        return Err(error("Worktree moved beyond pending recovery"));
    }
    // The checkout lock is ours: the process that held the lease is gone, and
    // recovery goes on in its name.
    let owner = owner.unwrap_or_else(|| format!("recovery-owner:{}", plan.id));
    let lease = journal
        .claim(&plan.id, &owner, faults.lease_time_ms()?)
        .map_err(error)?;
    Ok(Some((plan, lease)))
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
    /// The two names of each file renamed only by its case, each by the other.
    respelled: BTreeMap<&'a str, &'a RecoveryPath>,
    checkout: PinnedDirectory,
    backup: PinnedDirectory,
    lease: &'a mut LeaseKeeper<'k>,
    faults: &'a dyn MaterializationFaults,
}

fn respelled(paths: &[RecoveryPath]) -> BTreeMap<&str, &RecoveryPath> {
    let side = |old: bool| {
        paths.iter().filter(move |path| {
            let evidence = &path.evidence;
            evidence.before.is_some() == old && evidence.after.is_none() == old
        })
    };
    let names = |old| side(old).map(|path| path.path.as_str());
    let by_name: BTreeMap<&str, &RecoveryPath> = side(true)
        .chain(side(false))
        .map(|path| (path.path.as_str(), path))
        .collect();
    paths::respelled(names(true), names(false))
        .into_iter()
        .flat_map(|(new, old)| [(new, by_name[old]), (old, by_name[new])])
        .collect()
}

impl Replaced<'_, '_> {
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
        let before = ByPath::from_pairs(self.paths.iter().filter_map(|path| {
            let content = path.evidence.before.as_ref()?;
            Some((path.path.as_str(), content))
        }))?;
        let respelled = respelled_folders(
            holding(|evidence| evidence.before.is_none()),
            &before,
            holding(|evidence| evidence.before.is_some()),
        );
        leaves::remove_empty_folders(&self.checkout, respelled);
        leaves::clear_obstructing_directories(
            &self.checkout,
            holding(|evidence| evidence.after.is_some()),
            holding(|evidence| evidence.before.is_some()),
            &mut || self.lease.tick(),
        )?;
        self.faults
            .check(MaterializationPoint::AfterDirectoryRemoval)?;
        let mut restored = Vec::new();
        for (index, path) in self.paths.iter().enumerate() {
            if self.restore(index, &path.path)? || path.evidence.before.is_none() {
                restored.push(path);
            }
        }
        for path in restored {
            self.lease.tick()?;
            if self.opens_old_name(path)? {
                continue;
            }
            let current = current(&self.checkout, &path.path)?;
            if !self.holds(current.as_ref(), path.evidence.before.as_ref())? {
                return Err(error(format!(
                    "{} changed during its recovery: run `layrs recover` again",
                    path.path
                )));
            }
        }
        Ok(())
    }

    /// Whether a path that the write added opens the file of the old name that
    /// it changes only by its case: what is there is judged by that name.
    fn opens_old_name(&self, path: &RecoveryPath) -> io::Result<bool> {
        match self.respelled.get(path.path.as_str()) {
            Some(old) if path.evidence.before.is_none() => {
                leaves::same_file(&self.checkout, &path.path, &old.path)
            }
            _ => Ok(false),
        }
    }

    /// Moves what the write installed at a path into the attempt folder.
    fn set_aside(&mut self, index: usize, path: &RecoveryPath) -> io::Result<()> {
        self.tick()?;
        if self.opens_old_name(path)? {
            return Ok(());
        }
        let RecoveryPath { path, evidence } = path;
        let current = current(&self.checkout, path)?;
        let original = self.original(index)?;
        if original.is_some() {
            if !self.holds(original.as_ref(), evidence.before.as_ref())? {
                let folder = self.backup.display_path().display();
                return Err(error(format!(
                    "the original of {path} was edited, in {folder}/old-{index}: move it \
                     elsewhere, then run `layrs recover` again"
                )));
            }
        } else if evidence.before.is_some() {
            // Never moved, or put back already by an interrupted recovery: what
            // is there is the user's.
            return Ok(());
        }
        let Some(current) = current else {
            return Ok(());
        };
        // Our own file whose unflushed bytes did not survive goes aside too,
        // unless something wrote to it after us: its identity says where it
        // comes from, not that an edit made since may be moved.
        let new_name = self.respelled.get(path.as_str());
        let installed = match new_name {
            Some(new) if evidence.before.is_some() => &new.evidence,
            _ => evidence,
        };
        let ours = self.holds(Some(&current), installed.after.as_ref())?
            || written_by_us(&current, installed);
        // Never over what an interrupted recovery moved there from this path.
        let aside = format!("aborted-new-{index}");
        if !ours || current.rename_to(&self.backup, aside.as_ref())? {
            return Err(error(format!(
                "{path} was edited since the write was interrupted: move it out of the \
                 folder, then run `layrs recover` again"
            )));
        }
        current.sync_parent()?;
        self.backup.sync()?;
        self.faults.check(MaterializationPoint::AfterBackup)
    }

    /// Whether an original was in the attempt folder, and is back at its path.
    fn restore(&mut self, index: usize, path: &str) -> io::Result<bool> {
        self.tick()?;
        let Some(original) = self.original(index)? else {
            return Ok(false);
        };
        let (parent, name) = self.checkout.components_to_parent(Path::new(path))?;
        if original.rename_to(&parent, &name)? {
            return Err(error(format!(
                "{path} appeared during its recovery: run `layrs recover` again"
            )));
        }
        parent.sync()?;
        self.backup.sync()?;
        self.faults.check(MaterializationPoint::AfterPath)?;
        Ok(true)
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

/// Whether `leaf` is the very file the write staged for its path, untouched
/// since its bytes were written, whatever a crash kept of them.
fn written_by_us(leaf: &PinnedLeaf, evidence: &PathEvidence) -> bool {
    let (Some(staged), Some(CheckoutProjectionContent::File { executable, .. })) =
        (&evidence.staged, &evidence.after)
    else {
        return false;
    };
    // A mode change keeps the stamp.
    let keeps_mode = || {
        let metadata = leaf.regular_file()?.file().metadata().ok()?;
        Some(has_mode(&metadata, *executable))
    };
    LeafStamp::of(leaf).as_ref() == Some(staged) && keeps_mode() == Some(true)
}
