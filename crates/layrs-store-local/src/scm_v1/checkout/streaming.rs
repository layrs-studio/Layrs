use super::*;
use layrs_core::scm::{Chunk, FileManifest, FileManifestBuilder};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Vouches for a regular file from its listing metadata alone (a change
/// index, ADR 0025). Shared by the threads that walk subtrees in parallel.
pub type Trust<'t> = dyn Fn(&str, &fs::Metadata) -> Option<TrustedFile> + Sync + 't;

/// Threads hashing one walk's files. Measured on NTFS (2026-11-04): warm
/// files scale to ~2 threads and contend beyond; freshly written files
/// (antivirus scan on first open) keep scaling. Four balances both.
const HASH_THREADS: usize = 4;

/// At most `HASH_THREADS` files hashed at once across the parallel subtrees
/// of one walk (council s5 r1).
struct HashSlots {
    free: std::sync::Mutex<usize>,
    released: std::sync::Condvar,
}

impl HashSlots {
    fn new(count: usize) -> Self {
        Self {
            free: std::sync::Mutex::new(count.max(1)),
            released: std::sync::Condvar::new(),
        }
    }

    fn acquire(&self) -> HashSlot<'_> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = self.released.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        HashSlot(self)
    }

    /// A slot that nothing waits for, or none.
    fn try_acquire(&self) -> Option<HashSlot<'_>> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        *free = free.checked_sub(1)?;
        Some(HashSlot(self))
    }
}

/// One file being hashed; frees its slot when dropped.
struct HashSlot<'a>(&'a HashSlots);

impl Drop for HashSlot<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.released.notify_one();
    }
}

/// Subtrees walked at once: up to eight, and never more than the process's
/// open-file limit allows. A walk keeps at most its chain of directories
/// (one per level, `max_depth` at most), a batch of completed directories
/// and a few files open; all walks together stay within half the limit
/// (council s5 r2). Windows handles have no such low limit.
fn subtree_threads(subtrees: usize, max_depth: usize) -> usize {
    walkers_within(crate::parallelism(), subtrees, max_depth, open_file_limit())
}

/// `subtree_threads` for `available` threads and an open-file `limit`
/// (`None`: no such low limit).
fn walkers_within(
    available: usize,
    subtrees: usize,
    max_depth: usize,
    limit: Option<usize>,
) -> usize {
    let wanted = available.clamp(1, 8).min(subtrees);
    let Some(limit) = limit else {
        return wanted;
    };
    let per_walk = max_depth.min(128) + 1 + FLUSH_DIRECTORIES + HASH_THREADS + 4;
    wanted.min((limit / 2 / per_walk).max(1))
}

/// The soft limit on open files of this process (`getrlimit`); `None` on
/// Windows, whose handles have no such low limit, or when unlimited.
fn open_file_limit() -> Option<usize> {
    #[cfg(unix)]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit writes one rlimit through a valid pointer.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return Some(256);
        }
        if limit.rlim_cur == libc::RLIM_INFINITY {
            return None;
        }
        Some(usize::try_from(limit.rlim_cur).unwrap_or(usize::MAX))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// The error of a walk stopped because another part of it failed (or its
/// observer did): never the error the walk reports when another exists.
#[derive(Debug)]
struct WalkStopped;

impl std::fmt::Display for WalkStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("checkout walk stopped")
    }
}

impl std::error::Error for WalkStopped {}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, WalkStopped)
}

fn is_stopped(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<WalkStopped>())
}

/// A root subdirectory walked on its own: its name, its path on disk and in
/// the checkout, and its listing metadata. It is opened (relative to the
/// pinned root) only when its walk starts, so open handles stay bounded by
/// the walks in progress, not by the width of the root (council s5 r1).
type Subtree = (String, std::path::PathBuf, String, fs::Metadata);

impl CheckoutReader {
    /// Optimistic two-pass capture, bounded to one chunk at a time per worker
    /// (`fixed_chunk_bytes`: 1 MiB, up to 16 MiB for files above 1 GiB).
    /// The observer may receive duplicates or chunks from an unstable attempt;
    /// it must retain them only in a bounded private preparation, never publish.
    pub fn capture_streaming(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<(Vec<CheckoutProjectionEntry>, Vec<FileManifest>)> {
        self.capture_streaming_expecting(limits, tracked, None, observe, progress)
    }

    /// As `capture_streaming`, given the projection the checkout is expected
    /// to hold (e.g. its base Step). Two equal passes are what make a capture
    /// with no expectation meaningful; here every file read is itself checked
    /// stable (same inode, metadata and listing before/after), so a first pass
    /// exactly equal to `expected` proves the match and is accepted alone. Any
    /// other result needs two equal passes as before.
    pub fn capture_streaming_expecting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<(Vec<CheckoutProjectionEntry>, Vec<FileManifest>)> {
        let _span = crate::perf::span("checkout.capture_streaming");
        let mut previous = None;
        for attempt in 0..3 {
            progress()?;
            // A pass equal to the previous one was validated with it.
            let validated = previous
                .as_ref()
                .map(|(entries, _): &(Vec<CheckoutProjectionEntry>, _)| entries.as_slice())
                .or(expected);
            match self.scan_streaming(limits, tracked, observe, None, validated, progress) {
                Ok(current) => {
                    if previous.as_ref() == Some(&current)
                        || (attempt == 0 && expected == Some(current.0.as_slice()))
                    {
                        return Ok(current);
                    }
                    previous = Some(current);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => previous = None,
                Err(e) => return Err(e),
            }
        }
        Err(unstable())
    }

    /// As `capture_streaming_expecting`, where `trust` may vouch for a regular
    /// file from its listing metadata alone (a change index, ADR 0025): such a
    /// file is not opened. Every other file, listing and identity is checked
    /// as before. Returns the listing metadata of each file actually hashed,
    /// observed before it was read, so the caller can record what it proved.
    pub fn capture_streaming_trusting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<TrustedCapture> {
        self.capture_trusting_passes(
            limits,
            tracked,
            expected,
            trust,
            observe,
            progress,
            Passes {
                single: false,
                relist: true,
            },
        )
    }

    /// As `capture_streaming_trusting`, accepting the first complete pass
    /// (council r5, D4): for a capture that only records content, as git
    /// add does. Every hashed file is still one stable observation, every
    /// pinned directory's identity is checked again, an unstable pass is
    /// retried, and every Tree is built and checked; but directories are not
    /// listed a second time (council s13 Q3, git's trade-off): an entry
    /// created or removed in a directory while it is read may be recorded or
    /// not, and the next capture sees it. Every capture that records content
    /// uses it (`step`, `room step`, `init`, and the captures before a Layer
    /// switch, an Operation, publication or reception). Nothing is deleted or
    /// replaced on the strength of such a capture: a later materialization
    /// checks every path it touches against its expected content and refuses
    /// untracked entries in its way (council s14 r1). Never use it for the
    /// verification preceding a deletion or replacement, which relists and
    /// asks for two equal passes.
    pub fn capture_streaming_trusting_single_pass(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<TrustedCapture> {
        self.capture_trusting_passes(
            limits,
            tracked,
            expected,
            trust,
            observe,
            progress,
            Passes {
                single: true,
                relist: false,
            },
        )
    }

    /// A read-only observation of the folder for `status`, as git status
    /// makes it: one pass, each hashed file still one stable read, but the
    /// directories are not listed a second time to prove the pass atomic.
    /// Only per-file facts may be recorded from it (a file's own stable read
    /// against its own listing, as `status` refreshes racy index entries);
    /// never a result about the whole folder: never use it for a capture, or
    /// before deleting or replacing anything.
    pub fn observe_streaming_trusting(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
    ) -> io::Result<TrustedCapture> {
        self.capture_trusting_passes(
            limits,
            tracked,
            expected,
            trust,
            &mut |_| Ok(()),
            &mut || Ok(()),
            Passes {
                single: true,
                relist: false,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_trusting_passes(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        expected: Option<&[CheckoutProjectionEntry]>,
        trust: &Trust<'_>,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        progress: &mut dyn FnMut() -> io::Result<()>,
        passes: Passes,
    ) -> io::Result<TrustedCapture> {
        let Passes {
            single: single_pass,
            relist,
        } = passes;
        let _span = crate::perf::span("checkout.capture_trusting");
        // The caller's projection only: a pass is compared with the previous
        // one, whose new content no Store holds.
        let stored = expected
            .filter(|_| self.expected_stored)
            .and_then(SortedPaths::new);
        let mut previous: Option<TrustedCapture> = None;
        for attempt in 0..3 {
            progress()?;
            // A pass equal to the previous one was validated with it.
            let validated = previous
                .as_ref()
                .map(|previous| previous.entries.as_slice())
                .or(expected);
            match self.scan_streaming_listed(
                limits,
                tracked,
                observe,
                Some(trust),
                validated,
                progress,
                relist,
                stored,
                self.listings.as_ref().filter(|_| attempt == 0 && !relist),
            ) {
                Ok(current) => {
                    let same = previous.as_ref().is_some_and(|previous| {
                        previous.entries == current.entries
                            && previous.manifests == current.manifests
                    });
                    if single_pass
                        || same
                        || (attempt == 0 && expected == Some(current.entries.as_slice()))
                    {
                        return Ok(current);
                    }
                    previous = Some(current);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => previous = None,
                Err(e) => return Err(e),
            }
        }
        Err(unstable())
    }

    #[allow(clippy::type_complexity)]
    fn scan_streaming(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        trust: Option<&Trust<'_>>,
        expected: Option<&[CheckoutProjectionEntry]>,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<(Vec<CheckoutProjectionEntry>, Vec<FileManifest>)> {
        let scanned = self.scan_streaming_listed(
            limits, tracked, observe, trust, expected, progress, true, None, None,
        )?;
        Ok((scanned.entries, scanned.manifests))
    }

    #[allow(clippy::type_complexity, clippy::too_many_arguments)]
    fn scan_streaming_listed(
        &self,
        limits: CheckoutLimits,
        tracked: &dyn Tracked,
        observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
        trust: Option<&Trust<'_>>,
        expected: Option<&[CheckoutProjectionEntry]>,
        progress: &mut dyn FnMut() -> io::Result<()>,
        relist: bool,
        stored: Option<SortedPaths<'_>>,
        listings: Option<&Listings>,
    ) -> io::Result<TrustedCapture> {
        let _span = crate::perf::span("checkout.scan_pass");
        self.directory.verify_path_identity()?;
        let ignored = super::super::checkout_ignore::IgnoreRules::load(&self.directory)?;
        let (visited, bytes, observer_failed) = (
            AtomicUsize::new(0),
            AtomicU64::new(0),
            AtomicBool::new(false),
        );
        let mut scan = StreamScan {
            limits,
            whole_files: self.whole_files,
            stored,
            listings,
            tracked,
            observe,
            trust,
            progress,
            ignored: &ignored,
            entries: Vec::new(),
            manifests: Vec::new(),
            visited: &visited,
            bytes: &bytes,
            observer_failed: &observer_failed,
            directories: Vec::new(),
            completed: 0,
            files: Vec::new(),
            hashed: Vec::new(),
            trusted: 0,
            relist,
            deferred: Some(Vec::new()),
            forward: None,
            hash_threads: HASH_THREADS,
            hash_slots: None,
        };
        // The root is walked first, its subdirectories then, in parallel when
        // there are several; the root is checked again after all of them.
        scan.walk(self.directory.try_clone()?, self.root.clone(), "", 0)?;
        let subtrees = scan.deferred.take().unwrap_or_default();
        scan.walk_subtrees(subtrees)?;
        scan.complete_root();
        scan.flush()?;
        let sort_span = crate::perf::span("scan.sort");
        scan.entries.sort_by(|a, b| a.path.cmp(&b.path));
        scan.manifests.sort_by(|a, b| a.id().cmp(b.id()));
        scan.manifests.dedup_by(|a, b| a.id() == b.id());
        drop(sort_span);
        let _validate_span = crate::perf::span("scan.validate");
        // A pass equal to the expected projection (read from an admitted Step,
        // where it was validated) is representable; any other is validated:
        // its paths, lengths and symlink targets here, only what it adds to
        // the expected one when there is one. No Tree is built: a capture
        // that records (`init`, a step) builds and checks every Tree itself
        // (its snapshot) before recording anything, so building them here
        // too cost a second whole-checkout pass (council s20).
        match expected {
            Some(expected) if expected == scan.entries.as_slice() => {}
            Some(expected) => {
                super::projection::validate_observed_projection_beside(&scan.entries, expected)?
            }
            None => super::validate_observed_projection(&scan.entries)?,
        }
        self.directory.verify_path_identity()?;
        Ok(TrustedCapture {
            entries: scan.entries,
            manifests: scan.manifests,
            hashed: scan.hashed,
            trusted: scan.trusted,
        })
    }
}

/// How a trusting capture reads the folder.
#[derive(Clone, Copy)]
struct Passes {
    /// The first complete pass is accepted (council r5, D4).
    single: bool,
    /// Every completed directory is listed again and must be unchanged
    /// (kept wherever a deletion or replacement depends on the result:
    /// council s13 Q3).
    relist: bool,
}

/// Result of `capture_streaming_trusting`.
pub struct TrustedCapture {
    pub entries: Vec<CheckoutProjectionEntry>,
    pub manifests: Vec<FileManifest>,
    /// Listing metadata of every file hashed by the returned pass.
    pub hashed: Vec<(String, fs::Metadata)>,
    /// Regular files vouched for by the trust hook (not opened).
    pub trusted: usize,
}

/// One pass walks and classifies every entry in order, reading links and
/// recording regular files. In bounded batches it then hashes the recorded
/// files on a few worker threads (each file read is checked stable exactly as
/// before) and rechecks the identity and listing of every directory whose
/// subtree is complete, children before parents, closing its handle. Each
/// directory's listing is thus compared over a window covering all reads
/// below it, as in a sequential walk, and only the current directory chain
/// plus a bounded batch of directories stay open.
///
/// The root's subdirectories are walked as separate subtrees, in parallel
/// when there are several (`walk_subtrees`), each exactly as above; their
/// chunks reach the observer on the calling thread. The entry and byte
/// limits are shared by all of them.
#[allow(clippy::type_complexity)]
struct StreamScan<'a> {
    limits: CheckoutLimits,
    tracked: &'a dyn Tracked,
    observe: &'a mut dyn FnMut(&Chunk) -> io::Result<()>,
    trust: Option<&'a Trust<'a>>,
    progress: &'a mut dyn FnMut() -> io::Result<()>,
    ignored: &'a super::super::checkout_ignore::IgnoreRules,
    entries: Vec<CheckoutProjectionEntry>,
    manifests: Vec<FileManifest>,
    /// Entries visited and bytes charged by the whole walk.
    visited: &'a AtomicUsize,
    bytes: &'a AtomicU64,
    /// Set when the observer failed: every hashing worker stops.
    observer_failed: &'a AtomicBool,
    /// Walked directories in walk order; `None` once rechecked and closed.
    directories: Vec<Option<ScannedDirectory>>,
    /// Directories whose subtree is walked but not yet rechecked.
    completed: usize,
    /// Regular files to hash, in walk order.
    files: Vec<FileTask>,
    /// Listing metadata of hashed files, in walk order.
    hashed: Vec<(String, fs::Metadata)>,
    trusted: usize,
    /// Whether each completed directory is listed again (captures).
    relist: bool,
    /// At the root: its subdirectories, walked after it (`walk_subtrees`)
    /// instead of recursively.
    deferred: Option<Vec<Subtree>>,
    /// A subtree's chunks go to the walk's observer through this channel.
    forward: Option<std::sync::mpsc::SyncSender<Vec<Chunk>>>,
    hash_threads: usize,
    /// Shared by the parallel subtrees of one walk.
    hash_slots: Option<&'a HashSlots>,
    /// Small files are hashed as one `whole` chunk (Store format 7).
    whole_files: bool,
    /// The expected projection, when the Store holds its content
    /// (`CheckoutReader::with_expected_stored`).
    stored: Option<SortedPaths<'a>>,
    /// Folders already listed (`CheckoutReader::with_listings`).
    listings: Option<&'a Listings>,
}

struct ScannedDirectory {
    handle: PinnedDirectory,
    disk: std::path::PathBuf,
    before: Vec<String>,
    complete: bool,
}

/// Batch bounds: pending files to hash, and walked directories kept open.
const FLUSH_FILES: usize = 2_048;
const FLUSH_DIRECTORIES: usize = 32;

/// A regular file the caller vouches for (`Trust`).
pub struct TrustedFile {
    pub file_id: layrs_core::scm::FileId,
    pub length: u64,
    pub executable: bool,
}

struct FileTask {
    directory: usize,
    name: String,
    full: std::path::PathBuf,
    path: String,
    listed: fs::Metadata,
}

struct HashedFile {
    file_id: layrs_core::scm::FileId,
    /// `None` for a file holding its expected content (`StreamScan::stored`).
    manifest: Option<FileManifest>,
    length: u64,
    executable: bool,
}

impl StreamScan<'_> {
    fn walk(
        &mut self,
        directory: PinnedDirectory,
        disk: std::path::PathBuf,
        relative: &str,
        depth: usize,
    ) -> io::Result<()> {
        if depth > self.limits.max_depth.min(128) {
            return Err(invalid("checkout depth limit exceeded"));
        }
        directory.verify_path_identity()?;
        let list_span = crate::perf::span("scan.list");
        let kept = self
            .listings
            .and_then(|listings| listings.take(relative, &directory));
        let listed = match kept {
            Some(listed) => listed,
            None => list_with_metadata(
                &disk,
                self.limits
                    .max_entries
                    .min(layrs_core::scm::MAX_CHECKOUT_ENTRIES),
            )?,
        };
        drop(list_span);
        let _entries_span = crate::perf::span("scan.entries");
        let index = self.directories.len();
        self.directories.push(Some(ScannedDirectory {
            handle: directory,
            disk: disk.clone(),
            // Kept only to list the directory again (captures).
            before: if self.relist {
                listed.iter().map(|(name, _)| name.clone()).collect()
            } else {
                Vec::new()
            },
            complete: false,
        }));
        for (name, metadata) in listed {
            if self.observer_failed.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            (self.progress)()?;
            if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
                continue;
            }
            let visited = self.visited.fetch_add(1, Ordering::Relaxed) + 1;
            if visited
                > self
                    .limits
                    .max_entries
                    .min(layrs_core::scm::MAX_CHECKOUT_ENTRIES)
            {
                return Err(invalid("checkout entry limit exceeded"));
            }
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            // A tracked path is a path of the validated base projection, so
            // already canonical; any other is validated here.
            let exact = self.tracked.contains(path.as_str());
            if !exact {
                let canonical =
                    layrs_core::scm::RepoPath::parse(&path).map_err(|e| invalid(&e.to_string()))?;
                if canonical.as_str() != path {
                    return Err(invalid("checkout path is not canonical NFC"));
                }
            }
            // Only a directory can hold tracked descendants.
            let tracked =
                exact || (metadata.is_dir() && self.tracked.holds_below(&format!("{path}/")));
            if !tracked
                && self.ignored.ignores(&path, metadata.is_dir())
                && !(metadata.is_dir() && self.ignored.has_exceptions)
            {
                continue;
            }
            if metadata.file_type().is_symlink() {
                let full = disk.join(&name);
                // Entry metadata only classifies; a link is re-read freshly.
                let metadata = &fs::symlink_metadata(&full)?;
                if !metadata.file_type().is_symlink() {
                    return Err(unstable());
                }
                let target = fs::read_link(&full)?;
                let target = target
                    .to_str()
                    .ok_or_else(|| invalid("symlink target is not UTF-8"))?
                    .to_owned();
                self.add_bytes(target.len() as u64)?;
                if !same_metadata(metadata, &fs::symlink_metadata(&full)?)
                    || fs::read_link(&full)?.to_str() != Some(&target)
                {
                    return Err(unstable());
                }
                self.entries.push(CheckoutProjectionEntry {
                    path,
                    content: CheckoutProjectionContent::Symlink { target },
                });
            } else if metadata.is_dir() {
                let full = disk.join(&name);
                if let Some(deferred) = self.deferred.as_mut().filter(|_| depth == 0) {
                    deferred.push((name, full, path, metadata));
                    continue;
                }
                let child = self.directories[index]
                    .as_ref()
                    .ok_or_else(|| io::Error::other("walked directory closed early"))?
                    .handle
                    .open_child_for_traversal(name.as_ref())
                    .map_err(|e| retype_error(e, &full, &metadata))?;
                self.walk(child, full, &path, depth + 1)?;
            } else if metadata.is_file() {
                if let Some(trusted) = self
                    .trust
                    .as_mut()
                    .and_then(|trust| trust(&path, &metadata))
                {
                    self.trusted += 1;
                    self.add_bytes(trusted.length)?;
                    self.entries.push(CheckoutProjectionEntry {
                        path,
                        content: CheckoutProjectionContent::File {
                            file_id: trusted.file_id,
                            byte_length: trusted.length,
                            executable: trusted.executable,
                        },
                    });
                    continue;
                }
                self.files.push(FileTask {
                    directory: index,
                    full: disk.join(&name),
                    name,
                    path,
                    listed: metadata,
                });
            } else {
                return Err(invalid("unsupported checkout filesystem entry"));
            }
        }
        if depth == 0 && self.deferred.is_some() {
            // Complete once its subtrees are (`complete_root`).
            return Ok(());
        }
        if let Some(directory) = self.directories[index].as_mut() {
            directory.complete = true;
        }
        self.completed += 1;
        if self.files.len() >= FLUSH_FILES || self.completed >= FLUSH_DIRECTORIES {
            self.flush()?;
        }
        Ok(())
    }

    /// The root, walked with its subdirectories deferred, is complete.
    fn complete_root(&mut self) {
        if let Some(Some(root)) = self.directories.first_mut() {
            root.complete = true;
        }
        self.completed += 1;
    }

    /// Walks each deferred root subdirectory as its own subtree, on up to
    /// eight threads when there are several. Each subtree is walked, hashed
    /// and checked again exactly as a recursive walk would; this thread
    /// forwards their chunks to the observer and reports progress. The first
    /// failing subtree, in name order, decides the error.
    fn walk_subtrees(&mut self, subtrees: Vec<Subtree>) -> io::Result<()> {
        if subtrees.len() < 2 {
            for (name, disk, path, listed) in subtrees {
                let child = self
                    .directories
                    .first()
                    .and_then(Option::as_ref)
                    .ok_or_else(|| io::Error::other("walked root closed early"))?
                    .handle
                    .open_child_for_traversal(name.as_ref())
                    .map_err(|e| retype_error(e, &disk, &listed))?;
                self.walk(child, disk, &path, 1)?;
            }
            return Ok(());
        }
        let _span = crate::perf::span("scan.subtrees");
        let threads = subtree_threads(subtrees.len(), self.limits.max_depth);
        let slots = HashSlots::new(HASH_THREADS);
        let slots = &slots;
        let jobs: Vec<std::sync::Mutex<Option<Subtree>>> = subtrees
            .into_iter()
            .map(|subtree| std::sync::Mutex::new(Some(subtree)))
            .collect();
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let (limits, tracked, trust, ignored) =
            (self.limits, self.tracked, self.trust, self.ignored);
        let (whole_files, stored, listings) = (self.whole_files, self.stored, self.listings);
        let (visited, bytes, observer_failed, relist) =
            (self.visited, self.bytes, self.observer_failed, self.relist);
        let root = &self
            .directories
            .first()
            .and_then(Option::as_ref)
            .ok_or_else(|| io::Error::other("walked root closed early"))?
            .handle;
        let observe = &mut self.observe;
        let progress = &mut self.progress;
        // Only hashers send, four at once.
        let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<Chunk>>(HASH_THREADS * 2);
        type Walked = (
            Vec<CheckoutProjectionEntry>,
            Vec<FileManifest>,
            Vec<(String, fs::Metadata)>,
            usize,
        );
        let (mut results, failure) = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let sender = sender.clone();
                    let (jobs, next, stop) = (&jobs, &next, &stop);
                    scope.spawn(move || {
                        let mut done: Vec<(usize, io::Result<Walked>)> = Vec::new();
                        while !stop.load(Ordering::Relaxed) {
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            let Some(job) = jobs.get(index) else { break };
                            let Some((name, disk, path, listed)) =
                                job.lock().ok().and_then(|mut job| job.take())
                            else {
                                break;
                            };
                            // Chunks are forwarded (`forward`); progress is
                            // reported by the calling thread.
                            let mut unused = |_: &Chunk| Ok(());
                            let mut quiet = || Ok(());
                            let mut scan = StreamScan {
                                limits,
                                whole_files,
                                stored,
                                listings,
                                tracked,
                                observe: &mut unused,
                                trust,
                                progress: &mut quiet,
                                ignored,
                                entries: Vec::new(),
                                manifests: Vec::new(),
                                visited,
                                bytes,
                                observer_failed,
                                directories: Vec::new(),
                                completed: 0,
                                files: Vec::new(),
                                hashed: Vec::new(),
                                trusted: 0,
                                relist,
                                deferred: None,
                                forward: Some(sender.clone()),
                                // Four hash at once across the walk
                                // (`slots`); a large subtree left alone
                                // still uses all four.
                                hash_threads: HASH_THREADS,
                                hash_slots: Some(slots),
                            };
                            let result = root
                                .open_child_for_traversal(name.as_ref())
                                .map_err(|e| retype_error(e, &disk, &listed))
                                .and_then(|handle| scan.walk(handle, disk, &path, 1))
                                .and_then(|()| scan.flush())
                                .map(|()| {
                                    (
                                        std::mem::take(&mut scan.entries),
                                        std::mem::take(&mut scan.manifests),
                                        std::mem::take(&mut scan.hashed),
                                        scan.trusted,
                                    )
                                });
                            if result.is_err() {
                                // The other walkers stop too.
                                stop.store(true, Ordering::Relaxed);
                                observer_failed.store(true, Ordering::Relaxed);
                            }
                            done.push((index, result));
                        }
                        done
                    })
                })
                .collect();
            drop(sender);
            let mut failure = None;
            loop {
                match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(chunks) => {
                        if failure.is_none() {
                            failure = chunks.iter().find_map(|chunk| observe(chunk).err());
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if failure.is_none() {
                    if let Err(e) = progress() {
                        failure = Some(e);
                    }
                }
                if failure.is_some() {
                    stop.store(true, Ordering::Relaxed);
                    observer_failed.store(true, Ordering::Relaxed);
                }
            }
            let mut results = Vec::with_capacity(jobs.len());
            for worker in workers {
                match worker.join() {
                    Ok(done) => results.extend(done),
                    Err(_) => {
                        failure.get_or_insert_with(|| {
                            io::Error::other("checkout walk worker panicked")
                        });
                    }
                }
            }
            (results, failure)
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        results.sort_by_key(|(index, _)| *index);
        // The first real failure in name order; walks it stopped report it.
        let mut first_stop = None;
        for (_, result) in results {
            match result {
                Ok((entries, manifests, hashed, trusted)) => {
                    self.entries.extend(entries);
                    self.manifests.extend(manifests);
                    self.hashed.extend(hashed);
                    self.trusted += trusted;
                }
                Err(error) if is_stopped(&error) => {
                    first_stop.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        first_stop.map_or(Ok(()), Err)
    }

    /// Hashes every pending file, then rechecks and closes every directory
    /// whose subtree is complete (children before parents).
    fn flush(&mut self) -> io::Result<()> {
        self.hash_files()?;
        let limit = self
            .limits
            .max_entries
            .min(layrs_core::scm::MAX_CHECKOUT_ENTRIES);
        for slot in self.directories.iter_mut().rev() {
            let Some(directory) = slot.as_ref().filter(|d| d.complete) else {
                continue;
            };
            (self.progress)()?;
            directory.handle.verify_path_identity()?;
            if self.relist {
                let _relist = crate::perf::span("scan.relist");
                if list(&directory.disk, limit)? != directory.before {
                    return Err(unstable());
                }
            }
            *slot = None;
        }
        self.completed = 0;
        Ok(())
    }

    /// Hashes recorded files concurrently. Chunks are forwarded to the
    /// observer on this thread; results are applied in walk order and the
    /// first failing file in walk order is reported, as a sequential pass
    /// would (files are claimed in order and every claimed file completes).
    fn hash_files(&mut self) -> io::Result<()> {
        let _span = crate::perf::span("checkout.hash_files");
        let tasks = std::mem::take(&mut self.files);
        if tasks.is_empty() {
            return Ok(());
        }
        let at_once = crate::parallelism().clamp(1, self.hash_threads.max(1));
        let threads = at_once.min(tasks.len());
        let own_slots = HashSlots::new(at_once);
        let slots = self.hash_slots.unwrap_or(&own_slots);
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let observer_failed = self.observer_failed;
        let (limits, whole_files, stored) = (self.limits, self.whole_files, self.stored);
        // Files are claimed in runs of up to a mebibyte: a slot, a claim and
        // a message per small file cost more than hashing it.
        let mut runs: Vec<std::ops::Range<usize>> = Vec::new();
        let mut length = 0_u64;
        for (index, task) in tasks.iter().enumerate() {
            length = length.saturating_add(task.listed.len());
            match runs.last_mut() {
                Some(run) if run.len() < RUN_FILES && length <= RUN_BYTES => run.end = index + 1,
                _ => {
                    runs.push(index..index + 1);
                    length = task.listed.len();
                }
            }
        }
        // Running total charged by each worker before it reads a file.
        let total = self.bytes;
        let directories = &self.directories;
        let observe = &mut self.observe;
        let progress = &mut self.progress;
        // A subtree's chunks go straight to the walk's observer.
        let (sender, receiver) = match &self.forward {
            Some(forward) => (forward.clone(), None),
            None => {
                let (sender, receiver) = std::sync::mpsc::sync_channel::<Vec<Chunk>>(threads * 2);
                (sender, Some(receiver))
            }
        };
        let (mut results, failure) = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let sender = sender.clone();
                    let (tasks, runs, next, stop) = (&tasks, &runs, &next, &stop);
                    scope.spawn(move || {
                        let mut done = Vec::new();
                        while !stop.load(Ordering::Relaxed) {
                            let run = next.fetch_add(1, Ordering::Relaxed);
                            let Some(run) = runs.get(run) else { break };
                            let _slot = slots.acquire();
                            let mut sink = ChunkSink {
                                sender: &sender,
                                chunks: Vec::new(),
                                bytes: 0,
                            };
                            // A claimed run completes, or stops at its own
                            // failure.
                            for index in run.clone() {
                                let task = &tasks[index];
                                let result = match &directories[task.directory] {
                                    Some(directory) => hash_file(
                                        &directory.handle,
                                        task,
                                        limits,
                                        whole_files,
                                        stored.and_then(|stored| stored.file_id(&task.path)),
                                        total,
                                        &mut sink,
                                        observer_failed,
                                        slots,
                                    ),
                                    None => Err(io::Error::other("walked directory closed early")),
                                }
                                .and_then(|hashed| {
                                    if index + 1 == run.end {
                                        sink.send()?;
                                    }
                                    Ok(hashed)
                                });
                                let failed = result.is_err();
                                done.push((index, result));
                                if failed {
                                    stop.store(true, Ordering::Relaxed);
                                    break;
                                }
                            }
                        }
                        done
                    })
                })
                .collect();
            drop(sender);
            let mut failure = None;
            while let Some(receiver) = &receiver {
                match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
                    Ok(chunks) => {
                        if failure.is_none() {
                            failure = chunks.iter().find_map(|chunk| observe(chunk).err());
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                if failure.is_none() {
                    if let Err(e) = progress() {
                        failure = Some(e);
                    }
                }
                if failure.is_some() {
                    stop.store(true, Ordering::Relaxed);
                    observer_failed.store(true, Ordering::Relaxed);
                }
            }
            let mut results = Vec::with_capacity(tasks.len());
            for worker in workers {
                match worker.join() {
                    Ok(done) => results.extend(done),
                    Err(_) => {
                        failure.get_or_insert_with(|| {
                            io::Error::other("checkout hash worker panicked")
                        });
                    }
                }
            }
            (results, failure)
        });
        if let Some(failure) = failure {
            return Err(failure);
        }
        results.sort_by_key(|(index, _)| *index);
        for (index, result) in results {
            let hashed = result?;
            self.hashed
                .push((tasks[index].path.clone(), tasks[index].listed.clone()));
            self.entries.push(CheckoutProjectionEntry {
                path: tasks[index].path.clone(),
                content: CheckoutProjectionContent::File {
                    file_id: hashed.file_id,
                    byte_length: hashed.length,
                    executable: hashed.executable,
                },
            });
            self.manifests.extend(hashed.manifest);
        }
        Ok(())
    }

    fn add_bytes(&mut self, count: u64) -> io::Result<()> {
        let total = self
            .bytes
            .fetch_add(count, Ordering::Relaxed)
            .checked_add(count)
            .ok_or_else(|| invalid("checkout size overflow"))?;
        if count > self.limits.max_file_bytes as u64 || total > self.limits.max_total_bytes as u64 {
            return Err(invalid("streaming checkout byte limit exceeded"));
        }
        Ok(())
    }
}

/// A file from this length on is hashed on a second thread when a slot is free:
/// a capture of one file gains nothing at 1 MiB, a quarter at 4 and a third at 16
/// (`FileManifestBuilder::hash_beside`).
const HASH_BESIDE_BYTES: u64 = 4 * 1024 * 1024;

/// Bounds of a run of files hashed under one slot.
const RUN_FILES: usize = 64;
const RUN_BYTES: u64 = 1024 * 1024;

/// The chunks of one run on their way to the observer, sent once they reach
/// a run's bytes (a larger chunk is sent alone) and at its end.
struct ChunkSink<'a> {
    sender: &'a std::sync::mpsc::SyncSender<Vec<Chunk>>,
    chunks: Vec<Chunk>,
    bytes: u64,
}

impl ChunkSink<'_> {
    fn push(&mut self, chunk: Chunk) -> io::Result<()> {
        self.bytes += chunk.bytes().len() as u64;
        self.chunks.push(chunk);
        if self.bytes >= RUN_BYTES {
            self.send()?;
        }
        Ok(())
    }

    fn send(&mut self) -> io::Result<()> {
        self.bytes = 0;
        if self.chunks.is_empty() {
            return Ok(());
        }
        self.sender
            .send(std::mem::take(&mut self.chunks))
            .map_err(|_| io::Error::other("checkout scan stopped"))
    }
}

/// Reads one regular file as one stable observation: same file reopened by
/// name, unchanged metadata, exact length, end of file. Chunks go to `sink`,
/// except the only chunk of a file whose content is `stored`.
#[allow(clippy::too_many_arguments)]
fn hash_file(
    directory: &PinnedDirectory,
    task: &FileTask,
    limits: CheckoutLimits,
    whole_files: bool,
    stored: Option<&layrs_core::scm::FileId>,
    total: &AtomicU64,
    sink: &mut ChunkSink<'_>,
    observer_failed: &AtomicBool,
    slots: &HashSlots,
) -> io::Result<HashedFile> {
    let (mut file, identity, first) = directory
        .open_to_read(task.name.as_ref())
        .map_err(|e| retype_error(e, &task.full, &task.listed))?;
    // Both bounds are charged before any byte of this file is read.
    let charged = total
        .fetch_add(first.len(), std::sync::atomic::Ordering::Relaxed)
        .saturating_add(first.len());
    if first.len() > limits.max_file_bytes as u64 || charged > limits.max_total_bytes as u64 {
        return Err(invalid("streaming checkout byte limit exceeded"));
    }
    let chunk_bytes = layrs_core::scm::fixed_chunk_bytes(first.len());
    let chunks = usize::try_from(first.len().div_ceil(chunk_bytes))
        .map_err(|_| invalid("file chunk count exceeds this platform"))?;
    // A small file of a format 7 Store is one chunk named by its FileId
    // (council s13 Q5): one digest, computed once.
    let chunking = layrs_core::scm::capture_chunking(first.len(), whole_files);
    let whole = chunking.is_whole();
    // Declared before the builder, which joins its thread when dropped.
    let _beside;
    let mut builder = FileManifestBuilder::new(chunking, first.len(), chunks)
        .map_err(|e| invalid(&e.to_string()))?;
    if first.len() >= HASH_BESIDE_BYTES {
        _beside = slots.try_acquire();
        if _beside.is_some() {
            builder.hash_beside();
        }
    }
    let mut remaining = first.len();
    let mut only = None;
    while remaining != 0 {
        if observer_failed.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(stopped());
        }
        let count = remaining.min(chunk_bytes) as usize;
        let mut bytes = vec![0; count];
        file.read_exact(&mut bytes).map_err(|e| {
            if e.kind() == io::ErrorKind::UnexpectedEof {
                unstable()
            } else {
                e
            }
        })?;
        let chunk = if whole {
            Chunk::whole(bytes)
        } else {
            Chunk::new(bytes)
        }
        .map_err(|e| invalid(&e.to_string()))?;
        builder
            .push_chunk(&chunk)
            .map_err(|e| invalid(&e.to_string()))?;
        if chunks == 1 {
            only = Some(chunk);
        } else {
            sink.push(chunk)?;
        }
        remaining -= count as u64;
    }
    if file.read(&mut [0u8; 1])? != 0 {
        return Err(unstable());
    }
    let (_reopened, reopened_identity, reopened) = directory.open_to_read(task.name.as_ref())?;
    if identity != reopened_identity
        || !same_metadata(&first, &file.metadata()?)
        || !same_metadata(&first, &reopened)
    {
        return Err(unstable());
    }
    let manifest = builder.finish().map_err(|e| invalid(&e.to_string()))?;
    let file_id = manifest.file_id().clone();
    let manifest = if stored == Some(&file_id) {
        None
    } else {
        only.map_or(Ok(()), |chunk| sink.push(chunk))?;
        Some(manifest)
    };
    Ok(HashedFile {
        file_id,
        manifest,
        length: first.len(),
        executable: executable(&first),
    })
}

/// The listing's entry metadata classifies each name without another path
/// stat. If opening by that class fails because the entry changed kind since
/// the listing, the pass is unstable (retried), as a fresh stat would have
/// classified it differently; any other failure is reported unchanged.
///
/// An entry gone since the listing (a folder deleted while the walk ran)
/// is the same kind of change: the pass is retried (council s5 r2).
fn retype_error(error: io::Error, full: &Path, listed: &fs::Metadata) -> io::Error {
    match fs::symlink_metadata(full) {
        Ok(fresh) if fresh.file_type() != listed.file_type() => unstable(),
        Err(gone) if gone.kind() == io::ErrorKind::NotFound => unstable(),
        _ => error,
    }
}

#[cfg(test)]
mod walker_tests {
    use super::*;

    #[test]
    fn walkers_stay_within_half_the_open_file_limit() {
        // No low limit: up to eight, never more than the subtrees.
        assert_eq!(walkers_within(16, 10, 128, None), 8);
        assert_eq!(walkers_within(16, 3, 128, None), 3);
        // 1,024 files, depth 128: three walks of at most 169 handles each.
        assert_eq!(walkers_within(8, 10, 128, Some(1024)), 3);
        // A shallow limit allows all eight.
        assert_eq!(walkers_within(8, 10, 8, Some(1024)), 8);
        // A tiny limit still walks, one subtree at a time.
        assert_eq!(walkers_within(8, 10, 128, Some(256)), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_listing_that_no_longer_fits_is_not_kept() {
        let disk = Path::new(env!("CARGO_MANIFEST_DIR"));
        let entries = list_with_metadata(disk, 100).unwrap().len();
        let listings = Listings {
            room: (2 * entries - 1).into(),
            ..Listings::default()
        };
        let identity = listings.identify(disk).unwrap();
        for folder in ["first", "second"] {
            assert!(!listings.is_full());
            let listed = list_with_metadata(disk, 100).unwrap();
            listings.keep(folder, (identity, listed));
        }
        assert!(listings.is_full() && listings.identify(disk).is_none());
        let pinned = PinnedDirectory::open(disk).unwrap();
        assert_eq!(listings.take("first", &pinned).unwrap().len(), entries);
        assert!(listings.take("second", &pinned).is_none());
    }

    #[test]
    fn a_stopped_walk_is_recognised() {
        assert!(is_stopped(&stopped()));
        assert!(!is_stopped(&unstable()));
        assert!(!is_stopped(&io::Error::new(
            io::ErrorKind::Interrupted,
            "other"
        )));
    }
}
