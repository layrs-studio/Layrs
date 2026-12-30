//! One pass over the folder.
use super::hash::{FileTask, HashSlots};
use super::subtrees::Subtree;
use super::*;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    mpsc::{Receiver, RecvTimeoutError, SyncSender},
};

/// What a pass reads, and against what.
#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub limits: CheckoutLimits,
    pub tracked: &'a dyn Tracked,
    pub trust: Option<&'a Trust<'a>>,
    /// The expected projection, when the Store holds its content
    /// (`CheckoutReader::with_expected_stored`).
    pub stored: Option<SortedPaths<'a>>,
    /// Folders already listed (`CheckoutReader::with_listings`).
    pub listings: Option<&'a Listings>,
    /// Whether each completed directory is listed again (captures).
    pub relist: bool,
}

/// What the subtrees of one pass share.
#[derive(Clone, Copy)]
pub(super) struct Context<'a> {
    pub request: Request<'a>,
    pub ignored: &'a super::super::super::checkout_ignore::IgnoreRules,
    pub totals: &'a Totals,
}

#[derive(Default)]
pub(super) struct Totals {
    entries: AtomicUsize,
    bytes: AtomicU64,
    /// Set when a part of the pass failed: every other part stops.
    stopped: AtomicBool,
}

impl Totals {
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }
}

impl Context<'_> {
    fn max_entries(&self) -> usize {
        let limit = self.request.limits.max_entries;
        limit.min(layrs_core::scm::MAX_CHECKOUT_ENTRIES)
    }

    fn charge_entry(&self) -> io::Result<()> {
        if self.totals.entries.fetch_add(1, Ordering::Relaxed) >= self.max_entries() {
            return Err(invalid("checkout entry limit exceeded"));
        }
        Ok(())
    }

    /// Charged before the bytes are read.
    pub fn charge_bytes(&self, count: u64) -> io::Result<()> {
        let limits = self.request.limits;
        let total = self
            .totals
            .bytes
            .fetch_add(count, Ordering::Relaxed)
            .checked_add(count)
            .ok_or_else(|| invalid("checkout size overflow"))?;
        if count > limits.max_file_bytes as u64 || total > limits.max_total_bytes as u64 {
            return Err(invalid("streaming checkout byte limit exceeded"));
        }
        Ok(())
    }
}

/// What the calling thread does during a pass.
pub(super) struct Caller<'a> {
    observe: &'a mut dyn FnMut(&Chunk) -> io::Result<()>,
    progress: &'a mut dyn FnMut() -> io::Result<()>,
}

impl Caller<'_> {
    /// Gives the observer every chunk received and reports progress, until the
    /// last sender is gone. The first failure stops the pass: what is still
    /// received is dropped.
    pub fn forward(&mut self, chunks: &Receiver<Vec<Chunk>>, totals: &Totals) -> io::Result<()> {
        let mut failure = None;
        loop {
            match chunks.recv_timeout(std::time::Duration::from_millis(50)) {
                Ok(chunks) if failure.is_none() => {
                    failure = chunks.iter().find_map(|chunk| (self.observe)(chunk).err());
                }
                Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return failure.map_or(Ok(()), Err),
            }
            if failure.is_none() {
                failure = (self.progress)().err();
            }
            if failure.is_some() {
                totals.stop();
            }
        }
    }
}

/// Where the chunks of hashed files go.
pub(super) enum Output<'a> {
    Caller(Caller<'a>),
    /// From a subtree walked on another thread, to the calling one, which also
    /// reports progress. The subtrees share the slots.
    Subtree {
        chunks: SyncSender<Vec<Chunk>>,
        slots: &'a HashSlots,
    },
}

/// Walks and classifies every entry in order, reading links and recording
/// regular files. In bounded batches it then hashes the recorded files on a few
/// threads and rechecks the identity and listing of every directory whose
/// subtree is complete, children before parents, closing its handle. Each
/// directory's listing is thus compared over a window covering all reads below
/// it, and only the current directory chain plus a bounded batch of directories
/// stay open.
///
/// The root's subdirectories are walked after it, each as its own scan, in
/// parallel when there are several (`walk_subtrees`).
pub(super) struct Scan<'a> {
    pub context: Context<'a>,
    pub output: Output<'a>,
    pub found: TrustedCapture,
    /// Walked directories in walk order; `None` once rechecked and closed.
    pub directories: Vec<Option<ScannedDirectory>>,
    /// Directories whose subtree is walked but not yet rechecked.
    completed: usize,
    /// Regular files to hash, in walk order.
    pub files: Vec<FileTask>,
    /// The root's subdirectories, once it is walked.
    subtrees: Vec<Subtree>,
}

pub(super) struct ScannedDirectory {
    pub handle: PinnedDirectory,
    disk: PathBuf,
    before: Vec<String>,
    complete: bool,
}

/// What a listed entry is to the checkout, with its path.
enum Observed {
    Entry(String),
    /// Ignored, or the metadata of Layrs or git.
    LeftOut(String),
}

/// Batch bounds: pending files to hash, and walked directories kept open.
const FLUSH_FILES: usize = 2_048;
pub(super) const FLUSH_DIRECTORIES: usize = 32;

/// The whole folder: `root`, at `disk`.
pub(super) fn scan(
    context: Context<'_>,
    observe: &mut dyn FnMut(&Chunk) -> io::Result<()>,
    progress: &mut dyn FnMut() -> io::Result<()>,
    root: PinnedDirectory,
    disk: PathBuf,
) -> io::Result<TrustedCapture> {
    let mut scan = Scan::new(context, Output::Caller(Caller { observe, progress }));
    scan.walk(root, disk, "", 0)?;
    let subtrees = std::mem::take(&mut scan.subtrees);
    scan.walk_subtrees(subtrees)?;
    // Checked again after all that is below it.
    if let Some(Some(root)) = scan.directories.first_mut() {
        root.complete = true;
    }
    let mut found = scan.finish()?;
    let _sort_span = crate::perf::span("scan.sort");
    found.entries.sort_by(|a, b| a.path.cmp(&b.path));
    found.manifests.sort_by(|a, b| a.id().cmp(b.id()));
    found.manifests.dedup_by(|a, b| a.id() == b.id());
    Ok(found)
}

impl<'a> Scan<'a> {
    pub fn new(context: Context<'a>, output: Output<'a>) -> Self {
        Self {
            context,
            output,
            found: TrustedCapture::default(),
            directories: Vec::new(),
            completed: 0,
            files: Vec::new(),
            subtrees: Vec::new(),
        }
    }

    pub fn finish(mut self) -> io::Result<TrustedCapture> {
        self.flush()?;
        Ok(self.found)
    }

    pub fn walk(
        &mut self,
        directory: PinnedDirectory,
        disk: PathBuf,
        relative: &str,
        depth: usize,
    ) -> io::Result<()> {
        if depth > self.context.request.limits.max_depth.min(128) {
            return Err(invalid("checkout depth limit exceeded"));
        }
        directory.verify_path_identity()?;
        let listed = self.list(&directory, &disk, relative)?;
        let _entries_span = crate::perf::span("scan.entries");
        let index = self.directories.len();
        self.directories.push(Some(ScannedDirectory {
            handle: directory,
            disk: disk.clone(),
            // Kept only to list the directory again.
            before: if self.context.request.relist {
                listed.iter().map(|(name, _)| name.clone()).collect()
            } else {
                Vec::new()
            },
            complete: false,
        }));
        for (name, metadata) in listed {
            if self.context.totals.is_stopped() {
                return Err(stopped());
            }
            self.report_progress()?;
            let path = match self.observe(relative, &name, &metadata)? {
                Observed::Entry(path) => path,
                Observed::LeftOut(path) => {
                    self.found.left_out.push(path);
                    continue;
                }
            };
            if metadata.file_type().is_symlink() {
                self.read_link(&disk.join(&name), path)?;
            } else if metadata.is_dir() {
                let subtree = Subtree {
                    disk: disk.join(&name),
                    name,
                    path,
                    listed: metadata,
                };
                if depth == 0 {
                    self.subtrees.push(subtree);
                    continue;
                }
                let child = subtree.open(open_directory(&self.directories, index)?)?;
                self.walk(child, subtree.disk, &subtree.path, depth + 1)?;
            } else if metadata.is_file() {
                self.record_file(index, &disk, name, path, metadata)?;
            } else {
                return Err(invalid(&format!(
                    "{path}: neither a file, a folder nor a link"
                )));
            }
        }
        if depth == 0 {
            // Complete once its subtrees are.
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

    fn list(
        &self,
        directory: &PinnedDirectory,
        disk: &Path,
        relative: &str,
    ) -> io::Result<Vec<(String, fs::Metadata)>> {
        let _span = crate::perf::span("scan.list");
        let kept = self.context.request.listings;
        match kept.and_then(|listings| listings.take(relative, directory)) {
            Some(listed) => Ok(listed),
            None => list_with_metadata(disk, self.context.max_entries()),
        }
    }

    fn report_progress(&mut self) -> io::Result<()> {
        match &mut self.output {
            Output::Caller(caller) => (caller.progress)(),
            Output::Subtree { .. } => Ok(()),
        }
    }

    /// The entry `name` of the folder `relative`.
    fn observe(&self, relative: &str, name: &str, metadata: &fs::Metadata) -> io::Result<Observed> {
        let path = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
            return Ok(Observed::LeftOut(path));
        }
        self.context.charge_entry()?;
        let Request { tracked, .. } = self.context.request;
        // A tracked path is a path of the validated base projection, so
        // already canonical; any other is validated here.
        let exact = tracked.contains(&path);
        if !exact {
            let canonical = layrs_core::scm::RepoPath::parse(&path)
                .map_err(|e| invalid(&format!("{path}: {e}")))?;
            if canonical.as_str() != path {
                return Err(invalid(&format!("{path}: the name is not canonical NFC")));
            }
        }
        let is_dir = metadata.is_dir();
        // Only a directory can hold tracked descendants.
        let kept = exact || (is_dir && tracked.holds_below(&format!("{path}/")));
        let ignored = self.context.ignored;
        if !kept && ignored.ignores(&path, is_dir) && !(is_dir && ignored.has_exceptions) {
            return Ok(Observed::LeftOut(path));
        }
        Ok(Observed::Entry(path))
    }

    /// The listing only classified the entry: the link is read here, twice.
    fn read_link(&mut self, disk: &Path, path: String) -> io::Result<()> {
        let metadata = fs::symlink_metadata(disk)?;
        if !metadata.file_type().is_symlink() {
            return Err(unstable());
        }
        let target = fs::read_link(disk)?;
        let target = target
            .to_str()
            .ok_or_else(|| invalid(&format!("{path}: the link's target is not UTF-8")))?
            .to_owned();
        self.context.charge_bytes(target.len() as u64)?;
        if !same_metadata(&metadata, &fs::symlink_metadata(disk)?)
            || fs::read_link(disk)?.to_str() != Some(&target)
        {
            return Err(unstable());
        }
        self.found.entries.push(CheckoutProjectionEntry {
            path,
            content: CheckoutProjectionContent::Symlink { target },
        });
        Ok(())
    }

    /// A file of the walked directory `directory`: to hash, unless the caller
    /// vouches for it.
    fn record_file(
        &mut self,
        directory: usize,
        folder: &Path,
        name: String,
        path: String,
        listed: fs::Metadata,
    ) -> io::Result<()> {
        let trust = self.context.request.trust;
        let Some(trusted) = trust.and_then(|trust| trust(&path, &listed)) else {
            self.files.push(FileTask {
                directory,
                disk: folder.join(&name),
                name,
                path,
                listed,
            });
            return Ok(());
        };
        self.context.charge_bytes(trusted.length)?;
        self.found.trusted += 1;
        self.found.entries.push(CheckoutProjectionEntry {
            path,
            content: CheckoutProjectionContent::File {
                file_id: trusted.file_id,
                byte_length: trusted.length,
                executable: trusted.executable,
            },
        });
        Ok(())
    }

    /// Hashes every pending file, then rechecks and closes every directory
    /// whose subtree is complete (children before parents).
    fn flush(&mut self) -> io::Result<()> {
        self.hash_files()?;
        for index in (0..self.directories.len()).rev() {
            let Some(directory) = self.directories[index].take_if(|d| d.complete) else {
                continue;
            };
            self.report_progress()?;
            directory.handle.verify_path_identity()?;
            if self.context.request.relist {
                let _relist = crate::perf::span("scan.relist");
                if list(&directory.disk, self.context.max_entries())? != directory.before {
                    return Err(unstable());
                }
            }
        }
        self.completed = 0;
        Ok(())
    }
}

pub(super) fn open_directory(
    directories: &[Option<ScannedDirectory>],
    index: usize,
) -> io::Result<&PinnedDirectory> {
    directories
        .get(index)
        .and_then(Option::as_ref)
        .map(|directory| &directory.handle)
        .ok_or_else(|| io::Error::other("walked directory closed early"))
}

/// The error of a scan stopped because another part of the pass failed: never
/// the one the pass reports when another exists.
#[derive(Debug)]
struct ScanStopped;

impl std::fmt::Display for ScanStopped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("checkout walk stopped")
    }
}

impl std::error::Error for ScanStopped {}

pub(super) fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::Interrupted, ScanStopped)
}

pub(super) fn is_stopped(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<ScanStopped>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stopped_scan_is_recognised() {
        assert!(is_stopped(&stopped()));
        assert!(!is_stopped(&unstable()));
        assert!(!is_stopped(&io::Error::new(
            io::ErrorKind::Interrupted,
            "other"
        )));
    }
}
