//! A first checkout. A Worktree's folder that holds nothing but its `.layrs`
//! control directory gets every file in place: each is created exclusively
//! relative to its pinned parent, and its bytes are proven against its FileId
//! while they are written.
//!
//! There is no original to protect, so the journal names no path. Until the
//! metadata and the end of that journal commit, recovery moves every entry but
//! `.layrs` into a sibling folder on the same volume, and never deletes.
use super::change_index::{ChangeIndex, IndexEntry, StatKey};
use super::indexing::Proven;
use super::quarantine::{quarantine, quarantine_tag};
use super::sources::{FileJob, file_jobs, write_files};
use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

mod settling;
use settling::SettlingClose;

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

/// Whether the checkout is a fresh folder: only `.layrs` inside.
pub(super) fn is_fresh(checkout: &PinnedDirectory, root: &Path) -> io::Result<bool> {
    Ok(foreign_entries(checkout, root, 0)?.is_empty())
}

/// Writes the checkout in place, then commits the metadata with the end of the
/// journal. When the writing fails, what was created is quarantined and the
/// journal closed; any later failure leaves the journal for recovery.
pub(super) fn apply(
    write: &CheckoutWrite<'_>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    journal::create(write, sources)?;
    write.faults.check(MaterializationPoint::AfterJournal)?;
    let checkout = write.open_checkout()?;
    write.store.verify()?;
    // An entry that appeared before the journal is someone else's: it is left
    // where it is.
    if !is_fresh(&checkout, write.root())? {
        close(write)?;
        return Err(error(
            "the new Worktree folder is no longer empty; nothing was written",
        ));
    }
    let mut dating = Dating::new(write);
    let created = create_all(&checkout, &write.change, &dating, sources);
    sources.end_staging();
    let created = match created {
        Ok(created) => created,
        Err(failure) => return Err(abandon(write, dating, failure)),
    };
    write.faults.check(MaterializationPoint::AfterPath)?;
    let proven = std::thread::scope(|scope| {
        // Every created directory is durable before the metadata commits (the
        // bytes of files are not: see `staging`). The check below reads nothing
        // that the syncs change.
        let syncing = scope.spawn(|| {
            let _span = crate::perf::span("fresh.sync");
            let directories: Vec<_> = created.directories.values().chain([&checkout]).collect();
            crate::in_parallel(&directories, 1, |directory| directory.sync())
        });
        let proven_at = dating.settle();
        let proven = check_created(&checkout, &created, &write.change, proven_at);
        let synced = syncing.join();
        let synced = synced.map_err(|_| error("checkout worker panicked"));
        synced.and_then(|synced| synced).and(proven)
    })?;
    drop(created);
    let mut lease = LeaseKeeper::new(&write.store, claim(write)?, write.faults);
    write.faults.check(MaterializationPoint::BeforeMetadata)?;
    lease.tick()?;
    let (store_root, worktree) = (write.store.root, write.worktree.id());
    let outcome = write.commit(&lease.lease, None, sources, || {
        indexing::record_first(store_root, worktree, proven);
    })?;
    write.faults.check(MaterializationPoint::AfterMetadata)?;
    Ok(outcome)
}

/// Claims the journal, held by nobody while the files are written.
fn claim(write: &CheckoutWrite<'_>) -> io::Result<RecoveryLease> {
    let mut session = write.store.open_exclusive()?;
    let (id, owner) = (journal::recovery_id(write)?, journal::owner(write));
    let now_ms = write.faults.lease_time_ms()?;
    NativeRecovery::new(&mut session)
        .and_then(|mut journal| journal.claim(&id, &owner, now_ms))
        .map_err(error)
}

/// Ends the journal of a checkout that wrote nothing, or whose files are
/// quarantined.
fn close(write: &CheckoutWrite<'_>) -> io::Result<()> {
    recover::complete(&write.store, &claim(write)?, write.faults)
}

/// After a failed write: every writer has stopped, so what was created is ours
/// and moves aside.
fn abandon(write: &CheckoutWrite<'_>, dating: Dating, failure: io::Error) -> io::Error {
    drop(dating);
    let quarantined = journal::recovery_id(write).and_then(|id| {
        quarantine(
            write.worktree.checkout_root(),
            write.worktree.filesystem_identity(),
            &quarantine_tag(&write.batch.request_digest().to_string(), &id),
            &mut || Ok(()),
        )
    });
    match quarantined.and_then(|()| close(write)) {
        Ok(()) => failure,
        Err(kept) => error(format!(
            "{failure}; the partial checkout was retained for recovery: {kept}"
        )),
    }
}

/// How the files of a new checkout become proven for its change index, so that
/// the first capture reads none of them. An entry verified within the volume's
/// timestamp margin of its last write is "racy", and read again.
///
/// - On Unix each file is dated before the margin, then read back: any write
///   since stamps another date, so the bytes read back are those of the
///   metadata taken before.
/// - On Windows, where a handle keeps other writers out, each file stays open
///   until the margin has passed since its last write. A coarse margin would
///   cost seconds: its entries stay racy.
struct Dating {
    started: i64,
    dated: Option<std::time::SystemTime>,
    /// The volume refused the date of some file: none is proven.
    refused: AtomicBool,
    settling: Option<SettlingClose>,
}

impl Dating {
    /// The coarsest margin worth waiting for (NTFS, ReFS: 100 ms).
    const LONGEST_SETTLING_NANOS: i64 = 250_000_000;

    fn new(write: &CheckoutWrite<'_>) -> Self {
        let indexed = ChangeIndex::is_enabled(write.store.root, write.worktree.id());
        let margin = change_index::margin_nanos(write.root());
        let started = change_index::now();
        let before_margin = u64::try_from(started.saturating_sub(margin.saturating_mul(2)));
        let settles = (0..=Self::LONGEST_SETTLING_NANOS).contains(&margin);
        let nanos = std::time::Duration::from_nanos;
        Self {
            started,
            dated: before_margin
                .ok()
                .filter(|_| cfg!(unix) && indexed)
                .map(|before| std::time::UNIX_EPOCH + nanos(before)),
            refused: AtomicBool::new(false),
            settling: (cfg!(windows) && indexed && settles)
                .then(|| SettlingClose::new(nanos(margin.unsigned_abs()))),
        }
    }

    /// Takes the stamp of a file whose bytes were just proven, through its
    /// writing handle, then closes it here, on its writer thread: the scan an
    /// antivirus runs at close overlaps the other writes.
    fn finish(&self, job: &FileJob<'_>, file: fs::File) -> io::Result<StatKey> {
        let stamp = self
            .stamp(job, &file)?
            .ok_or_else(|| error("fresh checkout file has no usable metadata"))?;
        if let Some(settling) = &self.settling {
            settling.close_later(file);
        }
        Ok(stamp)
    }

    #[cfg(not(windows))]
    fn stamp(&self, job: &FileJob<'_>, file: &fs::File) -> io::Result<Option<StatKey>> {
        let dated = self.dated.is_some_and(|dated| self.date(file, dated));
        let metadata = file.metadata()?;
        if metadata.len() != job.length {
            return Err(error("fresh checkout file length changed"));
        }
        if dated {
            read_back(file, job)?;
        }
        Ok(StatKey::of(&metadata))
    }

    /// The verified writer proved exactly `job.length` bytes through this
    /// handle, which shares no write access: one basic query completes the
    /// stamp.
    #[cfg(windows)]
    fn stamp(&self, job: &FileJob<'_>, file: &fs::File) -> io::Result<Option<StatKey>> {
        let (created, written, attributes) = crate::secure_fs::basic_times(file)?;
        Ok(StatKey::from_listing(
            job.length, written, created, attributes,
        ))
    }

    /// Whether `file` took the date. One refused leaves the file its own: the
    /// checkout is as sound without the proof.
    #[cfg(not(windows))]
    fn date(&self, file: &fs::File, dated: std::time::SystemTime) -> bool {
        let taken = file.set_modified(dated).is_ok();
        if !taken {
            self.refused.store(true, Ordering::Relaxed);
        }
        taken
    }

    /// Waits for what still settles. Returns when every file was proven; none
    /// when each is only as sure as the date of its own write.
    fn settle(&mut self) -> Option<i64> {
        if self.dated.is_some() && !self.refused.load(Ordering::Relaxed) {
            return Some(self.started);
        }
        let _span = crate::perf::span("fresh.settle");
        let settled = self.settling.take().is_some_and(|open| open.end(true));
        settled.then(change_index::now)
    }
}

/// Proves again, from the file, the bytes its writer proved.
#[cfg(not(windows))]
fn read_back(file: &fs::File, job: &FileJob<'_>) -> io::Result<()> {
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

/// Everything a first checkout created.
struct Created<'a> {
    /// Still open; the root is not among them.
    directories: BTreeMap<&'a str, PinnedDirectory>,
    /// The stamp of every file, taken through its writing handle.
    files: BTreeMap<&'a str, StatKey>,
    /// Exactly what each directory holds (`""` is the root), `.layrs` included.
    children: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

/// The names in every directory of a checkout that holds `paths`.
fn children<'a>(paths: &[&'a str]) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
    let mut children: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    children.entry("").or_default().insert(".layrs");
    for path in paths {
        let mut path = *path;
        loop {
            let (directory, name) = split(path);
            let known = !children.entry(directory).or_default().insert(name);
            if known || directory.is_empty() {
                break;
            }
            path = directory;
        }
    }
    children
}

/// Creates every directory in order, then every file concurrently, then every
/// link, each exclusively and relative to its pinned parent.
fn create_all<'a>(
    checkout: &PinnedDirectory,
    change: &Change<'a>,
    dating: &Dating,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<Created<'a>> {
    let _span = crate::perf::span("fresh.write");
    // Each directory stays open until the last check.
    crate::secure_fs::raise_open_file_limit();
    let children = children(&change.paths);
    let mut directories: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
    // Sorted: every directory after the one that holds it.
    for directory in children.keys().filter(|path| !path.is_empty()) {
        let (parent, name) = split(directory);
        let parent = directories.get(parent).unwrap_or(checkout);
        let created = parent.create_new_child_unsynced(name.as_ref())?;
        directories.insert(directory, created);
    }
    let parent_of = |path: &str| directories.get(split(path).0).unwrap_or(checkout);
    let stamps = write_files(
        &|job| parent_of(job.path).create_file_held_lean(split(job.path).1.as_ref()),
        &|job, file| {
            leaves::set_executable(&file, job.executable)?;
            dating.finish(job, file)
        },
        &file_jobs(change),
        sources,
    )?;
    let files = stamps
        .into_iter()
        .map(|(index, stamp)| (change.paths[index], stamp))
        .collect();
    for path in &change.paths {
        if let Some(CheckoutProjectionContent::Symlink { target }) = change.next.get(path) {
            parent_of(path).create_symlink_unsynced(split(path).1.as_ref(), target)?;
        }
    }
    Ok(Created {
        directories,
        files,
        children,
    })
}

/// What was written at `path` changed since, or, for `why`, cannot be read again.
fn changed_meanwhile(path: &Path, why: Option<io::Error>) -> io::Error {
    let why = why.unwrap_or_else(|| error("changed while it was written"));
    let path = path.display();
    io::Error::new(
        why.kind(),
        format!("{path}: {why}; the new Worktree folder is kept for recovery"),
    )
}

/// The last check before the commit, by listing: every directory holds exactly
/// what was created in it, every link its target, and every file the stamp its
/// writing handle took once its bytes were proven, which is what the change index
/// trusts later.
/// Returns the index entries this vouches for, dated `proven_at` or, without it,
/// by each file's own write: racy until a capture reads the file again.
fn check_created(
    checkout: &PinnedDirectory,
    created: &Created<'_>,
    change: &Change<'_>,
    proven_at: Option<i64>,
) -> io::Result<Proven> {
    let _span = crate::perf::span("fresh.verify");
    let directories: Vec<_> = created.children.iter().collect();
    let check = |(directory, names): &(&&str, &BTreeSet<&str>)| {
        let handle = created.directories.get(**directory).unwrap_or(checkout);
        let mut proven = Proven::with_capacity(names.len());
        for (name, metadata) in list(handle, names)? {
            let path = match **directory {
                "" => name,
                directory => format!("{directory}/{name}"),
            };
            let whole = || handle.display_path().join(split(&path).1);
            match change.next.get(&path) {
                Some(CheckoutProjectionContent::File {
                    file_id,
                    byte_length,
                    executable,
                }) => {
                    let written = created.files.get(path.as_str());
                    let stat = StatKey::of(&metadata)
                        .filter(|stat| Some(stat) == written && stat.length == *byte_length)
                        .ok_or_else(|| changed_meanwhile(&whole(), None))?;
                    let entry = IndexEntry {
                        file_id: file_id.clone(),
                        length: *byte_length,
                        executable: *executable,
                        stat,
                        verified_at: proven_at.unwrap_or(stat.modified),
                        native: None,
                    };
                    proven.push((path, entry));
                }
                Some(CheckoutProjectionContent::Symlink { target }) => {
                    let read = handle.link_target(split(&path).1.as_ref());
                    if !read.as_ref().is_ok_and(|found| found == target) {
                        // `InvalidInput`: no longer a link.
                        let why = read.err();
                        let why = why.filter(|e| e.kind() != io::ErrorKind::InvalidInput);
                        return Err(changed_meanwhile(&whole(), why));
                    }
                }
                // A folder, or `.layrs`.
                None => {}
            }
        }
        Ok(proven)
    };
    let proven = crate::in_parallel(&directories, 1, check)?;
    Ok(proven.into_iter().flatten().collect())
}

/// The entries of a directory, which must be exactly `names`.
fn list(
    handle: &PinnedDirectory,
    names: &BTreeSet<&str>,
) -> io::Result<BTreeMap<String, fs::Metadata>> {
    handle.verify_path_identity()?;
    let mut listed = BTreeMap::new();
    for entry in fs::read_dir(handle.display_path())? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| error("checkout filename is not UTF-8"))?;
        // From the enumeration itself on Windows: no open per entry.
        listed.insert(name, entry.metadata()?);
        if listed.len() > names.len() {
            return Err(changed_meanwhile(handle.display_path(), None));
        }
    }
    handle.verify_path_identity()?;
    if !listed.keys().map(String::as_str).eq(names.iter().copied()) {
        return Err(changed_meanwhile(handle.display_path(), None));
    }
    Ok(listed)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// A volume that refuses the date (here, a handle that only names the
    /// file) leaves the file its own, and no entry of the Room proven.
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
        let mut dating = Dating {
            started: 7,
            dated: Some(std::time::UNIX_EPOCH),
            refused: AtomicBool::new(false),
            settling: None,
        };
        assert!(dating.date(&file, std::time::UNIX_EPOCH));
        assert_eq!(dating.settle(), Some(7));
        file.set_modified(own).unwrap();
        assert!(!dating.date(&named, std::time::UNIX_EPOCH));
        assert_eq!(named.metadata().unwrap().modified().unwrap(), own);
        assert_eq!(dating.settle(), None);
        fs::remove_file(&path).unwrap();
    }
}
