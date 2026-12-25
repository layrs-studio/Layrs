//! Fresh checkout. A Worktree's first materialization into a folder that holds
//! nothing but its `.layrs` control directory writes every file in place. Each
//! file is created exclusively relative to its pinned parent, and its bytes are
//! proven against the FileId while written. Nothing is staged in the Store and
//! then renamed into place.
//!
//! There is no original to protect, so the journal names no path. Recovery of an uncommitted fresh
//! checkout quarantines every entry but `.layrs` by renaming it into a sibling
//! folder on the same volume, and never deletes. A committed one is kept: its
//! files are then the Worktree's working copy, and any difference shows as a
//! change. Recovery decides by the Worktree's active Operation, so the
//! metadata commit and the journal completion need not share one transaction:
//! a committed fresh checkout is never quarantined.
use super::*;
use std::collections::BTreeSet;

/// Upper bound on entries listed when proving a folder fresh.
const PROBE: usize = 1;

/// Names in `root` other than the control directory, listed between two
/// bindings of the pinned handle to its path (one path check per directory,
/// like the checkout scan). At most `limit + 1` names are returned.
pub(super) fn foreign_entries(
    checkout: &PinnedDirectory,
    root: &Path,
    limit: usize,
) -> io::Result<Vec<String>> {
    checkout.verify_path_identity()?;
    let mut names = Vec::new();
    for entry in fs::read_dir(root)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| error("checkout filename is not UTF-8"))?;
        if name != ".layrs" {
            names.push(name);
            if names.len() > limit {
                break;
            }
        }
    }
    checkout.verify_path_identity()?;
    names.sort();
    Ok(names)
}

/// Whether the pinned checkout is a fresh folder: only `.layrs` inside.
pub(super) fn is_fresh(checkout: &PinnedDirectory, root: &Path) -> io::Result<bool> {
    Ok(foreign_entries(checkout, root, PROBE)?.is_empty())
}

/// What the journal of an attempt already fixed, shared by every phase.
pub(super) struct FreshCheckout<'a> {
    pub store: &'a BoundStore<'a>,
    pub worktree_id: &'a WorktreeId,
    pub checkout_root: &'a str,
    pub identity: &'a str,
    pub recovery_id: &'a RecoveryId,
    pub owner: &'a str,
    pub batch: &'a WriteBatch,
    pub faults: &'a dyn MaterializationFaults,
}

/// Every directory a fresh checkout created, still open, and the metadata of
/// every file it wrote, taken through the writing handle.
struct Written<'a> {
    directories: BTreeMap<String, PinnedDirectory>,
    files: BTreeMap<&'a str, super::super::change_index::StatKey>,
    /// Exact children of each directory ("" is the root), `.layrs` included.
    children: BTreeMap<String, BTreeSet<String>>,
    /// The volume refused the date of some file: no proof precedes a write.
    undated: bool,
}

/// Writes the checkout in place, then commits the metadata and completes the
/// journal. On a write failure the entries created so far are quarantined and
/// the journal is closed as rolled back; any later failure leaves the journal
/// for recovery, which decides by the Worktree's active Operation.
pub(super) fn write(
    fresh: &FreshCheckout<'_>,
    paths: &[&str],
    next: &ByPath<'_>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    let root = Path::new(fresh.checkout_root);
    let checkout = PinnedDirectory::open(root)?;
    if checkout.identity_token() != fresh.identity {
        return Err(error("checkout identity changed"));
    }
    fresh.store.verify()?;
    // Under the journal, the folder must still be fresh: an entry that
    // appeared since is someone else's and is left exactly where it is.
    if !is_fresh(&checkout, root)? {
        close(fresh)?;
        return Err(error(
            "the new Worktree folder is no longer empty; nothing was written",
        ));
    }
    // With a change index on Windows and a volume with a fine timestamp margin
    // (NTFS, ReFS: 100 ms), each written file keeps its handle, which shares no
    // write access, until that margin has passed since its last write: no other
    // process can change it meanwhile, and any later write stamps another
    // modification time. Its proof is then not "racy", so the first capture
    // reads none of the files just written, while every rewrite stays visible
    // to the stat comparison. Waiting for a coarse margin would cost seconds,
    // and on Unix no handle keeps other writers out: there each file is dated
    // before the margin, then read back. Any write since that date stamps
    // another one, so the bytes read back are proven as those of the metadata
    // taken before reading them. A volume that refuses the date leaves every
    // entry racy.
    let indexed =
        super::super::change_index::ChangeIndex::is_enabled(fresh.store.root, fresh.worktree_id);
    let margin = super::super::change_index::margin_nanos(root);
    let settling = (cfg!(windows) && indexed && (0..=250_000_000).contains(&margin)).then(|| {
        SettlingClose::new(std::time::Duration::from_nanos(
            u64::try_from(margin).unwrap_or(0),
        ))
    });
    let started = super::super::change_index::now();
    #[cfg(unix)]
    let dated = indexed
        .then(|| u64::try_from(started.saturating_sub(margin.saturating_mul(2))).ok())
        .flatten()
        .map(|nanos| std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos));
    #[cfg(not(unix))]
    let dated = None;
    let span = crate::perf::span("fresh.write");
    let written = write_tree(&checkout, paths, next, sources, settling.as_ref(), dated);
    if let Some(end_staging) = sources.end_staging.as_mut() {
        end_staging();
    }
    let written = match written {
        Ok(written) => written,
        Err(failure) => {
            // Every writer has stopped and every handle is closed (held ones
            // now, without waiting): what was created is ours, moved aside,
            // never deleted.
            if let Some(settling) = settling {
                settling.end(false);
            }
            let rolled_back = quarantine(
                fresh.checkout_root,
                fresh.identity,
                &quarantine_tag(&fresh.batch.request_digest().to_string(), fresh.recovery_id),
                &mut || Ok(()),
            )
            .and_then(|()| close(fresh));
            return Err(match rolled_back {
                Ok(()) => failure,
                Err(rollback) => error(format!(
                    "{failure}; the partial checkout was retained for recovery: {rollback}"
                )),
            });
        }
    };
    drop(span);
    fresh.faults.check(MaterializationPoint::AfterPath)?;
    let (proven, synced) = std::thread::scope(|scope| {
        // Every created directory is durable before the journal is applying
        // (file bytes follow the checkout durability contract of
        // `materialize`). Its proof below reads what the syncs do not change.
        let syncing = scope.spawn(|| {
            let _span = crate::perf::span("fresh.sync");
            let directories: Vec<_> = written
                .directories
                .values()
                .chain(std::iter::once(&checkout))
                .collect();
            crate::in_parallel(&directories, 1, |directory| directory.sync())
        });
        // Every handle held until its margin passed (monotonic waits, at most
        // the margin after the last write): the proof is dated after it.
        // Otherwise (a coarse margin on Windows, or a handle that could not be
        // held) each entry is dated by its own write: it stays racy and the
        // first capture reads the file again.
        let settled = settling.is_some_and(|settling| {
            let _span = crate::perf::span("fresh.settle");
            settling.end(true)
        });
        let proven_at = if dated.is_some() && !written.undated {
            Some(started)
        } else {
            settled.then(super::super::change_index::now)
        };
        let proven = {
            let _span = crate::perf::span("fresh.verify");
            verify(&checkout, root, &written, next, proven_at)
        };
        (proven, syncing.join())
    });
    synced.map_err(|_| error("checkout worker panicked"))??;
    let proven = proven?;
    drop(written);
    let mut lease = LeaseKeeper::new(fresh.store, claim(fresh)?, fresh.faults);
    fresh.faults.check(MaterializationPoint::BeforeMetadata)?;
    let metadata = crate::perf::span("materialize.metadata_and_complete");
    lease.tick()?;
    let outcome = std::thread::scope(|scope| {
        if indexed {
            scope.spawn(|| {
                let _span = crate::perf::span("materialize.change_index");
                let index = super::super::change_index::ChangeIndex::load(
                    fresh.store.root,
                    fresh.worktree_id,
                );
                if let Some(index) = index {
                    record_index(index, fresh.store.root, paths, proven, |_| ());
                }
            });
        }
        fresh
            .store
            .bind_repository(NativeScmRepository::for_materialization(
                fresh.store.root,
                lease.lease.clone(),
            ))
            .apply_batch_with_chunks(fresh.batch, sources.chunks, &mut sources.read_chunk)
    })
    .map_err(io::Error::other)?;
    fresh.faults.check(MaterializationPoint::AfterMetadata)?;
    lease.tick()?;
    recover::complete(fresh.store, &lease.lease, fresh.faults)?;
    drop(metadata);
    Ok(outcome)
}

/// Creates every directory in order, then every file concurrently, each
/// exclusively and relative to its pinned parent.
fn write_tree<'a>(
    checkout: &PinnedDirectory,
    paths: &[&'a str],
    next: &ByPath<'a>,
    sources: &mut CheckoutSources<'_>,
    settling: Option<&SettlingClose>,
    #[cfg_attr(windows, allow(unused_variables))] dated: Option<std::time::SystemTime>,
) -> io::Result<Written<'a>> {
    let mut children: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    children
        .entry(String::new())
        .or_default()
        .insert(".layrs".into());
    let mut folders = BTreeSet::new();
    for path in paths {
        let mut parent = String::new();
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            children
                .entry(parent.clone())
                .or_default()
                .insert(component.to_owned());
            if components.peek().is_some() {
                parent = if parent.is_empty() {
                    component.to_owned()
                } else {
                    format!("{parent}/{component}")
                };
                folders.insert(parent.clone());
            }
        }
    }
    let mut directories: BTreeMap<String, PinnedDirectory> = BTreeMap::new();
    {
        let _span = crate::perf::span("fresh.directories");
        // Sorted: every parent precedes its children.
        for folder in &folders {
            let (parent, name) = folder.rsplit_once('/').unwrap_or(("", folder));
            let created = match parent {
                "" => checkout.create_new_child_unsynced(name.as_ref())?,
                parent => directories[parent].create_new_child_unsynced(name.as_ref())?,
            };
            directories.insert(folder.clone(), created);
        }
    }
    let parent_of = |path: &str| -> (&PinnedDirectory, String) {
        match path.rsplit_once('/') {
            Some((parent, name)) => (&directories[parent], name.to_owned()),
            None => (checkout, path.to_owned()),
        }
    };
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
    let create = |job: &sources::StageJob<'_>| {
        let (parent, name) = parent_of(job.path);
        parent.create_file_held_lean(name.as_ref())
    };
    let undated = std::sync::atomic::AtomicBool::new(false);
    // Once its bytes are proven, each file's metadata is taken through the
    // writing handle, which is then closed on its writer thread: the scan an
    // antivirus runs at close overlaps the other writes. The final check
    // compares the listing to these stamps, as the change index does later.
    let finish = |job: &sources::StageJob<'_>, file: fs::File| {
        let executable = matches!(
            next.get(job.path).copied(),
            Some(CheckoutProjectionContent::File {
                executable: true,
                ..
            })
        );
        set_executable(&file, executable)?;
        // The verified writer proved exactly `job.length` bytes through this
        // handle, which shares no write access: one basic query completes the
        // stamp (the listing check later compares the actual length too).
        #[cfg(windows)]
        let stat = {
            let (created, written, attributes) = crate::secure_fs::basic_times(&file)?;
            super::super::change_index::stat_from_basic(job.length, created, written, attributes)
        };
        #[cfg(not(windows))]
        let stat = {
            let dated = dated.is_some_and(|dated| date(&file, dated, &undated));
            let metadata = file.metadata()?;
            if metadata.len() != job.length {
                return Err(error("fresh checkout file length changed"));
            }
            if dated {
                read_back(&file, job)?;
            }
            super::super::change_index::StatKey::of(&metadata)
        };
        let stat = stat.ok_or_else(|| error("fresh checkout file has no usable metadata"))?;
        // Closed now, or held until its timestamp margin has passed.
        match settling {
            Some(settling) => settling.close_later(file),
            None => drop(file),
        }
        Ok(stat)
    };
    let mut created = sources::write_files(&create, &finish, &jobs, sources)?;
    let mut files = BTreeMap::new();
    for (index, path) in paths.iter().enumerate() {
        match next.get(path).copied() {
            Some(CheckoutProjectionContent::File { .. }) => {
                let stat = created
                    .remove(&index)
                    .ok_or_else(|| error("fresh checkout file is missing"))?;
                files.insert(*path, stat);
            }
            Some(CheckoutProjectionContent::Symlink { target }) => {
                let (parent, name) = parent_of(path);
                // Created exclusively and its target read back.
                parent.create_symlink(name.as_ref(), target)?;
            }
            None => {}
        }
    }
    Ok(Written {
        directories,
        files,
        children,
        undated: undated.into_inner(),
    })
}

/// Whether `file` took the date `dated`. One refused is noted in `undated`:
/// the file keeps its own, and the Room is as sound without the proof.
#[cfg(not(windows))]
fn date(
    file: &fs::File,
    dated: std::time::SystemTime,
    undated: &std::sync::atomic::AtomicBool,
) -> bool {
    let taken = file.set_modified(dated).is_ok();
    if !taken {
        undated.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    taken
}

/// Proves again, from the file, the bytes its writer proved.
#[cfg(not(windows))]
fn read_back(file: &fs::File, job: &sources::StageJob<'_>) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let _span = crate::perf::span("fresh.read_back");
    let mut sink = io::sink();
    let mut verified =
        crate::verified_writer::VerifiedWriter::new(&mut sink, job.file_id, job.length);
    let mut buffer = vec![0; job.length.min(256 * 1024) as usize];
    let mut offset = 0;
    while offset < job.length {
        let part = buffer.len().min((job.length - offset) as usize);
        file.read_exact_at(&mut buffer[..part], offset)?;
        verified.write_all(&buffer[..part])?;
        offset += part as u64;
    }
    verified.finish()
}

/// Final check before the commit, by enumeration: every directory holds
/// exactly what was created in it, and the listing shows every file with the
/// metadata its writing handle had right after its bytes were proven (the
/// trust the change index gives a stat later; `drop` still reads every
/// byte). Returns the change index entries those checks vouch for.
fn verify(
    checkout: &PinnedDirectory,
    root: &Path,
    written: &Written<'_>,
    next: &ByPath<'_>,
    proven_at: Option<i64>,
) -> io::Result<Vec<(String, super::super::change_index::IndexEntry)>> {
    let changed =
        || error("the new Worktree folder changed while it was written; it is kept for recovery");
    let verify_folder = |(folder, expected): &(&String, &BTreeSet<String>)| {
        let (handle, disk) = if folder.is_empty() {
            (checkout, root.to_path_buf())
        } else {
            (&written.directories[*folder], root.join(folder))
        };
        handle.verify_path_identity()?;
        let mut listed = BTreeMap::new();
        for entry in fs::read_dir(&disk)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| error("checkout filename is not UTF-8"))?;
            // From the enumeration itself on Windows: no open per entry.
            listed.insert(name, entry.metadata()?);
            if listed.len() > expected.len() {
                return Err(changed());
            }
        }
        handle.verify_path_identity()?;
        if !listed.keys().eq(expected.iter()) {
            return Err(changed());
        }
        let mut proven = Vec::with_capacity(listed.len());
        for (name, metadata) in &listed {
            let path = if folder.is_empty() {
                name.clone()
            } else {
                format!("{folder}/{name}")
            };
            let Some(stat) = written.files.get(path.as_str()) else {
                continue;
            };
            let Some(CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            }) = next.get(path.as_str()).copied()
            else {
                return Err(error("fresh checkout file is not a projected file"));
            };
            if super::super::change_index::StatKey::of(metadata).as_ref() != Some(stat)
                || stat.length != *byte_length
            {
                return Err(changed());
            }
            proven.push((
                path,
                super::super::change_index::IndexEntry {
                    file_id: file_id.clone(),
                    length: *byte_length,
                    executable: *executable,
                    stat: *stat,
                    // Without a settled proof, dated by the file's own
                    // write: racy until a capture reads it again.
                    verified_at: proven_at.unwrap_or(stat.modified),
                    native: None,
                },
            ));
        }
        Ok(proven)
    };
    let mut proven = Vec::with_capacity(written.files.len());
    let folders: Vec<_> = written.children.iter().collect();
    proven.extend(
        crate::in_parallel(&folders, 1, verify_folder)?
            .into_iter()
            .flatten(),
    );
    if proven.len() != written.files.len() {
        return Err(changed());
    }
    Ok(proven)
}

/// Claims the journal, held by nobody while the files are written.
fn claim(fresh: &FreshCheckout<'_>) -> io::Result<RecoveryLease> {
    let mut session = fresh.store.open_exclusive()?;
    let now_ms = fresh.faults.lease_time_ms()?;
    NativeRecovery::new(&mut session)
        .and_then(|mut journal| journal.claim(fresh.recovery_id, fresh.owner, now_ms))
        .map_err(error)
}

/// Ends the journal of a checkout that wrote nothing, or whose files are
/// quarantined.
fn close(fresh: &FreshCheckout<'_>) -> io::Result<()> {
    recover::complete(fresh.store, &claim(fresh)?, fresh.faults)
}

/// A short, stable tag of the attempt for its quarantine folder name.
pub(super) fn quarantine_tag(batch_digest: &str, recovery_id: &RecoveryId) -> String {
    let digest: String = batch_digest
        .rsplit(':')
        .next()
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    let attempt = recovery_id.as_str().rsplit(':').next().unwrap_or("0");
    format!("{digest}-{attempt}")
}

/// Moves every entry of the checkout but `.layrs` into the sibling folder
/// `.<name>.layrs-abandoned-<tag>` on the same volume, never deleting.
/// Idempotent: a rerun moves what an interrupted run left.
pub(super) fn quarantine(
    checkout_root: &str,
    identity: &str,
    tag: &str,
    tick: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let root = Path::new(checkout_root);
    let checkout = PinnedDirectory::open(root)?;
    if checkout.identity_token() != identity {
        return Err(error("checkout identity changed"));
    }
    let names = foreign_entries(&checkout, root, usize::MAX - 1)?;
    if names.is_empty() {
        return Ok(());
    }
    let (Some(parent_path), Some(name)) = (root.parent(), root.file_name()) else {
        return Err(error(
            "the Worktree folder has no parent for its quarantine",
        ));
    };
    let name = name
        .to_str()
        .ok_or_else(|| error("checkout folder name is not UTF-8"))?;
    let folder = format!(".{name}.layrs-abandoned-{tag}");
    let parent = PinnedDirectory::open(parent_path)?;
    let destination = parent.ensure_child(folder.as_ref())?;
    if !destination.same_volume(&checkout) {
        return Err(error("quarantine folder is on another volume"));
    }
    for entry in &names {
        tick()?;
        checkout.verify_path_identity()?;
        let full = root.join(entry);
        let kind = fs::symlink_metadata(&full)?.file_type();
        let collided = if kind.is_dir() {
            let identity = checkout
                .open_child_for_traversal(entry.as_ref())?
                .identity_token();
            checkout.move_child_directory(
                entry.as_ref(),
                &identity,
                &destination,
                entry.as_ref(),
            )?
        } else {
            checkout
                .open_leaf(entry.as_ref())?
                .rename_to(&destination, entry.as_ref())?
        };
        if collided {
            return Err(error(format!(
                "quarantine folder {folder} already holds {entry}; both are kept"
            )));
        }
    }
    checkout.sync()?;
    destination.sync()?;
    if !is_fresh(&checkout, root)? {
        return Err(error(
            "the Worktree folder gained entries during its quarantine",
        ));
    }
    Ok(())
}

/// Closes written files once a timestamp margin has passed since their last
/// write. Each handle shares no write access, so until it is closed no other
/// process can change the file; a write after the close stamps a later
/// modification time. A few threads close them as they come due (closing is
/// where an antivirus scans a new file), overlapping the other writes.
struct SettlingClose {
    sender: std::sync::Mutex<Option<std::sync::mpsc::Sender<(std::time::Instant, fs::File)>>>,
    /// Set to close every remaining handle at once (a failed write).
    now: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Some handle was closed before its margin passed (no closing thread
    /// could take it): the proofs are not settled.
    unsettled: std::sync::atomic::AtomicBool,
    workers: Vec<std::thread::JoinHandle<()>>,
    margin: std::time::Duration,
}

impl SettlingClose {
    fn new(margin: std::time::Duration) -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(2, 8);
        Self::with_threads(margin, threads)
    }

    /// `threads` closing threads (tests start none: as if none could be
    /// spawned).
    fn with_threads(margin: std::time::Duration, threads: usize) -> Self {
        let (sender, receiver) = std::sync::mpsc::channel::<(std::time::Instant, fs::File)>();
        let receiver = std::sync::Arc::new(std::sync::Mutex::new(receiver));
        let now = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let workers: Vec<std::thread::JoinHandle<()>> = (0..threads)
            .filter_map(|_| {
                let receiver = std::sync::Arc::clone(&receiver);
                let now = std::sync::Arc::clone(&now);
                std::thread::Builder::new()
                    .spawn(move || {
                        loop {
                            let next = match receiver.lock() {
                                Ok(receiver) => receiver.recv(),
                                Err(_) => return,
                            };
                            let Ok((due, file)) = next else {
                                return;
                            };
                            let wait = due.saturating_duration_since(std::time::Instant::now());
                            if !wait.is_zero() && !now.load(std::sync::atomic::Ordering::Acquire) {
                                std::thread::sleep(wait);
                            }
                            drop(file);
                        }
                    })
                    .ok()
            })
            .collect();
        let unsettled = std::sync::atomic::AtomicBool::new(workers.is_empty());
        Self {
            sender: std::sync::Mutex::new(Some(sender)),
            now,
            unsettled,
            workers,
            margin,
        }
    }

    /// Holds `file` until the margin has passed from now (its last write
    /// was just before); closes it at once if no closer is running.
    fn close_later(&self, file: fs::File) {
        let due = std::time::Instant::now() + self.margin;
        let sent = self
            .sender
            .lock()
            .ok()
            .and_then(|sender| sender.as_ref().map(|sender| sender.send((due, file))));
        match sent {
            Some(Ok(())) => {}
            Some(Err(std::sync::mpsc::SendError((_, file)))) => {
                self.unsettled
                    .store(true, std::sync::atomic::Ordering::Release);
                drop(file);
            }
            None => self
                .unsettled
                .store(true, std::sync::atomic::Ordering::Release),
        }
    }

    /// Every handle closed: as each comes due (`wait`), or at once. Whether
    /// every one was held until its margin passed.
    fn end(mut self, wait: bool) -> bool {
        self.finish(wait);
        wait && !self.unsettled.load(std::sync::atomic::Ordering::Acquire)
    }

    fn finish(&mut self, wait: bool) {
        if !wait {
            self.now.store(true, std::sync::atomic::Ordering::Release);
        }
        if let Ok(mut sender) = self.sender.lock() {
            sender.take();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl Drop for SettlingClose {
    fn drop(&mut self) {
        // An early return: nothing waits on these proofs any more.
        self.finish(false);
    }
}

#[cfg(test)]
mod tests {
    /// Without a closing thread no handle is held through its margin: the
    /// proofs are reported unsettled, so entries stay racy.
    #[test]
    fn handles_not_held_through_their_margin_leave_proofs_unsettled() {
        let dir = std::env::temp_dir().join(format!("layrs-settle-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = || fs::File::create(dir.join("f")).unwrap();
        let none = SettlingClose::with_threads(std::time::Duration::from_millis(1), 0);
        none.close_later(file());
        assert!(!none.end(true));
        let held = SettlingClose::with_threads(std::time::Duration::from_millis(1), 2);
        held.close_later(file());
        assert!(held.end(true));
        let aborted = SettlingClose::with_threads(std::time::Duration::from_millis(1), 2);
        aborted.close_later(file());
        assert!(!aborted.end(false));
        let _ = fs::remove_dir_all(&dir);
    }

    use super::*;

    /// A volume that refuses the date (here, a handle that only names the
    /// file) leaves the file its own, and no entry of the Room proven.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_date_is_noted_and_fails_nothing() {
        use std::os::unix::fs::OpenOptionsExt;
        const O_PATH: i32 = 0o10_000_000;
        let path = std::env::temp_dir().join(format!("layrs-undated-{}", std::process::id()));
        let file = fs::File::create(&path).unwrap();
        let named = fs::OpenOptions::new()
            .read(true)
            .custom_flags(O_PATH)
            .open(&path)
            .unwrap();
        let own = file.metadata().unwrap().modified().unwrap();
        let undated = std::sync::atomic::AtomicBool::new(false);
        assert!(!date(&named, std::time::UNIX_EPOCH, &undated));
        assert!(undated.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(named.metadata().unwrap().modified().unwrap(), own);
        let undated = std::sync::atomic::AtomicBool::new(false);
        assert!(date(&file, std::time::UNIX_EPOCH, &undated));
        assert!(!undated.load(std::sync::atomic::Ordering::Relaxed));
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn quarantine_tag_is_short_and_names_the_attempt() {
        assert_eq!(
            quarantine_tag(
                "blake3:0123456789abcdef0123",
                &RecoveryId::parse("recovery:x:attempt:3").unwrap()
            ),
            "0123456789ab-3"
        );
    }
}
