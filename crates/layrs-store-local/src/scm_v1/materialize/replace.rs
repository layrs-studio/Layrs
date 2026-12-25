//! A write that replaces files of an existing checkout and that a crash at any
//! point leaves undoable. The new files are staged first; the journal then
//! names every path with what recovery recognises there; every original moves
//! into the attempt folder before anything is removed or installed; the new
//! metadata and the end of the journal commit last, together. A failure leaves
//! the journal pending: recovery puts the originals back, and no capture runs
//! before it.
use super::attempt::AttemptFolder;
use super::indexing::{PreparedIndex, Proven};
use super::staging::Staged;
use super::*;

pub(super) fn apply(
    write: &CheckoutWrite<'_>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    let checkout = write.open_checkout()?;
    write.store.verify()?;
    let ordered = renames_are_ordered(write, &checkout);
    write.faults.check(MaterializationPoint::BeforeStaging)?;
    let attempt = AttemptFolder::create(write)?;
    let staged = match stage(write, &attempt, ordered, sources) {
        Ok(staged) => staged,
        Err(failure) => {
            attempt.discard();
            return Err(failure);
        }
    };
    write.faults.check(MaterializationPoint::AfterStaging)?;
    // A small write holds the exclusive Store that its journal takes until its
    // metadata commits: one session, one validation, and no lease to renew,
    // since nobody else can take the Store meanwhile.
    let held = write.faults.held_session() && write.change.fits_held_session();
    let (lease, session) = match journal::create_and_claim(write, &staged, held, sources) {
        Ok(journaled) => journaled,
        // Without a journal nothing refers to the staged files.
        Err(failure) => {
            drop(staged);
            attempt.discard();
            return Err(failure);
        }
    };
    let session = if held {
        crate::perf::count("materialize.held_session", 1);
        Some(journal::hold(session)?)
    } else {
        journal::finish(session)?;
        None
    };
    write.faults.check(MaterializationPoint::AfterJournal)?;
    let mut replacing = Replacing {
        write,
        checkout,
        attempt,
        lease: LeaseKeeper::new(&write.store, lease, write.faults).holding_store(held),
        ordered,
    };
    let proven = replacing.files(&staged)?;
    // They close while the metadata commits.
    let closing = staging::close_in_background(staged);
    write.faults.check(MaterializationPoint::BeforeMetadata)?;
    let Replacing {
        attempt, mut lease, ..
    } = replacing;
    // The commit itself checks the lease: renewed only when that is due.
    lease.tick()?;
    let (store_root, worktree, change) = (write.store.root, write.worktree.id(), &write.change);
    let outcome = write.commit(&lease.lease, session, sources, || {
        if let Some(index) = PreparedIndex::load(store_root, worktree, change) {
            index.record(proven, None);
        }
    })?;
    write.faults.check(MaterializationPoint::AfterMetadata)?;
    drop(closing);
    let _purge = crate::perf::span("materialize.purge_backup");
    attempt.purge(true);
    Ok(outcome)
}

/// Whether the checkout and the Store are on one NTFS volume, whose own journal
/// orders directory updates: none needs its own flush, and one barrier before
/// the metadata commit makes every earlier one durable.
#[cfg(windows)]
fn renames_are_ordered(write: &CheckoutWrite<'_>, checkout: &PinnedDirectory) -> bool {
    checkout.same_volume(&write.store.directory) && super::super::volume::local_ntfs(write.root())
}
#[cfg(not(windows))]
fn renames_are_ordered(_: &CheckoutWrite<'_>, _: &PinnedDirectory) -> bool {
    false
}

/// The new files, in an attempt folder that is durable, as recovery needs it
/// once the journal names it. A failure has touched no checkout path.
fn stage<'a>(
    write: &CheckoutWrite<'a>,
    attempt: &AttemptFolder,
    ordered: bool,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<Staged<'a>> {
    let staged = staging::stage_all(&attempt.folder, &write.change, sources);
    sources.end_staging();
    let staged = staged?;
    let own = [&attempt.folder, &attempt.backups];
    let parents = [&write.store.metadata, &write.store.directory];
    let folders: Vec<_> = own
        .into_iter()
        .chain(parents.into_iter().filter(|_| !ordered))
        .collect();
    crate::in_parallel(&folders, 1, |folder| folder.sync())?;
    Ok(staged)
}

/// Folders pinned at once, by path, before their changes are made durable and
/// their handles close.
const PINNED_FOLDERS: usize = 64;

struct Replacing<'w> {
    write: &'w CheckoutWrite<'w>,
    checkout: PinnedDirectory,
    attempt: AttemptFolder,
    lease: LeaseKeeper<'w>,
    ordered: bool,
}

impl Replacing<'_> {
    /// Replaces the files, durably, and returns what the new ones prove.
    fn files(&mut self, staged: &Staged<'_>) -> io::Result<Proven> {
        let write = self.write;
        {
            let _phases = crate::perf::span("materialize.phases");
            self.move_originals()?;
            leaves::clear_obstructing_directories(
                &self.checkout,
                write.change.old_leaves(),
                write.change.new_leaves(),
                &mut || self.lease.tick(),
            )?;
            let change = &write.change;
            let respelled =
                respelled_folders(change.removed_leaves(), &change.next, change.new_leaves());
            leaves::remove_empty_folders(&self.checkout, respelled);
            write
                .faults
                .check(MaterializationPoint::AfterDirectoryRemoval)?;
            self.install(staged)?;
        }
        let (checkout, root) = (&self.checkout, write.root());
        staging::check_installed(&write.change, staged, checkout, root, &mut || {
            self.lease.tick()
        })?
        .ok_or_else(|| error("checkout changed during materialization; backup retained"))
    }

    /// Moves every original into the attempt folder, before any new folder or
    /// file is created: a path may change from file to folder. The moves are
    /// made durable together: recovery finds each original at its path or in
    /// the attempt folder, whichever moves a crash kept.
    fn move_originals(&mut self) -> io::Result<()> {
        let change = &self.write.change;
        let mut parents: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
        for (index, path) in change.paths.iter().enumerate() {
            self.lease.tick()?;
            self.checkout.verify_path_identity()?;
            let Some(content) = change.prior.get(path) else {
                continue;
            };
            let (directory, name) = split(path);
            if !parents.contains_key(directory) {
                if parents.len() >= PINNED_FOLDERS {
                    self.moves_durable(&mut parents)?;
                }
                let (parent, _) = self.checkout.existing_parent(Path::new(path))?;
                parents.insert(directory, parent);
            }
            self.move_original(&parents[directory], name, index, content)?;
            self.write.faults.check(MaterializationPoint::AfterBackup)?;
        }
        self.moves_durable(&mut parents)
    }

    fn move_original(
        &mut self,
        parent: &PinnedDirectory,
        name: &str,
        index: usize,
        content: &CheckoutProjectionContent,
    ) -> io::Result<()> {
        parent.verify_path_identity()?;
        let original = parent.open_leaf(name.as_ref())?;
        let mut tick = || self.lease.tick();
        if !matches_content(Some(&original), Some(content), &mut tick)? {
            return Err(error(
                "checkout leaf changed before replacement; original retained",
            ));
        }
        let backup = format!("old-{index}");
        if original.rename_to(&self.attempt.folder, backup.as_ref())? {
            return Err(error("backup already exists"));
        }
        if !self.attempt.seal(backup, content, &mut tick)? {
            return Err(error(
                "checkout leaf changed during backup; moved entry retained",
            ));
        }
        Ok(())
    }

    /// The attempt folder first: an original's new name is durable before the
    /// loss of the old one is.
    fn moves_durable(&self, parents: &mut BTreeMap<&str, PinnedDirectory>) -> io::Result<()> {
        if !self.ordered && !parents.is_empty() {
            self.attempt.folder.sync()?;
            sync_all(parents)?;
        }
        parents.clear();
        Ok(())
    }

    /// Moves every new leaf to its path. The installs are made durable
    /// together, before the metadata commit, which is what needs them: recovery
    /// decides each path by itself.
    fn install(&mut self, staged: &Staged<'_>) -> io::Result<()> {
        let mut folders: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
        for path in &self.write.change.paths {
            self.lease.tick()?;
            self.checkout.verify_path_identity()?;
            if let Some(new) = staged.get(path) {
                let (directory, name) = split(path);
                if !folders.contains_key(directory) {
                    if folders.len() >= PINNED_FOLDERS {
                        self.installs_durable(&mut folders)?;
                    }
                    leaves::ensure_directory(&self.checkout, directory, &mut folders)?;
                }
                let folder = &folders[directory];
                folder.verify_path_identity()?;
                if new.leaf.rename_to(folder, name.as_ref())? {
                    return Err(error(
                        "checkout path appeared during materialization; original backup retained",
                    ));
                }
            }
            self.write.faults.check(MaterializationPoint::AfterPath)?;
        }
        self.lease.tick()?;
        self.installs_durable(&mut folders)?;
        if self.ordered {
            return self.barrier();
        }
        if !staged.is_empty() {
            self.attempt.folder.sync()?;
        }
        Ok(())
    }

    fn installs_durable(&self, folders: &mut BTreeMap<&str, PinnedDirectory>) -> io::Result<()> {
        if !self.ordered {
            sync_all(folders)?;
        }
        folders.clear();
        Ok(())
    }

    /// Flushing a new file on the volume persists the NTFS journal through
    /// every rename before it, and the device cache.
    fn barrier(&self) -> io::Result<()> {
        let _span = crate::perf::span("materialize.ntfs_barrier");
        let mut marker = self.attempt.folder.create_file("barrier".as_ref())?;
        let flushed = marker
            .file_mut()
            .write_all(b"layrs materialization barrier\n")
            .and_then(|()| marker.file().sync_all());
        // A marker that a scanner holds open stays in the attempt folder: only
        // the flush counts.
        let _ = marker.unlink();
        flushed
    }
}

fn sync_all(folders: &BTreeMap<&str, PinnedDirectory>) -> io::Result<()> {
    let folders: Vec<_> = folders.values().collect();
    crate::in_parallel(&folders, 1, |folder| folder.sync()).map(drop)
}
