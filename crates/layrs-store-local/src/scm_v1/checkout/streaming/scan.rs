//! One pass over the folder.
use super::hash::{FileTask, HashSlots};
use super::subtrees::Subtree;
use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{Receiver, SyncSender},
};

/// What a pass reads, and against what.
#[derive(Clone, Copy)]
pub(super) struct Request<'a> {
    pub max_entries: usize,
    pub tracked: &'a dyn Tracked,
    pub trust: Option<&'a Trust<'a>>,
    /// The expected projection, when the Store holds its content
    /// (`CheckoutReader::with_expected_stored`).
    pub stored: Option<SortedPaths<'a>>,
    /// Folders already listed (`CheckoutReader::with_listings`).
    pub listings: Option<&'a Listings>,
    /// Whether each completed directory is listed again (`Passes::Equal`).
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
    fn charge_entry(&self) -> io::Result<()> {
        if self.totals.entries.fetch_add(1, Ordering::Relaxed) >= self.request.max_entries {
            return Err(invalid("checkout entry limit exceeded"));
        }
        Ok(())
    }
}

/// Gives the observer everything received, until the last sender is gone. Its
/// first failure stops the pass: what is still received is dropped.
pub(super) fn forward(
    observe: &mut Observe<'_>,
    contents: &Receiver<Vec<ReadContent>>,
    totals: &Totals,
) -> io::Result<()> {
    let mut observed = Ok(());
    for contents in contents {
        if observed.is_ok() {
            observed = contents.into_iter().try_for_each(&mut *observe);
            if observed.is_err() {
                totals.stop();
            }
        }
    }
    observed
}

/// Where the contents of hashed files go.
pub(super) enum Output<'a> {
    Observer(&'a mut Observe<'a>),
    /// From a subtree walked on another thread, to the calling one. The subtrees
    /// share the slots.
    Subtree {
        contents: SyncSender<Vec<ReadContent>>,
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
    /// Directories whose subtree is walked but not yet rechecked, children before
    /// parents.
    completed: Vec<Arc<ScannedDirectory>>,
    /// Regular files to hash, in walk order.
    pub files: Vec<FileTask>,
    /// The root's subdirectories, once it is walked.
    pub subtrees: Vec<Subtree>,
}

/// Open as long as its files are to hash, or itself to recheck.
pub(super) struct ScannedDirectory {
    pub handle: PinnedDirectory,
    /// In the checkout.
    path: String,
    before: Vec<String>,
}

/// Batch bounds: pending files to hash, and walked directories kept open.
const FLUSH_FILES: usize = 2_048;
pub(super) const FLUSH_DIRECTORIES: usize = 32;

/// The whole folder `root`.
pub(super) fn scan(
    context: Context<'_>,
    observe: &mut Observe<'_>,
    root: PinnedDirectory,
) -> io::Result<TrustedCapture> {
    let mut scan = Scan::new(context, Output::Observer(observe));
    let root = scan.walk(root, "", 0)?;
    scan.walk_subtrees(&root.handle)?;
    // Checked again after all that is below it.
    scan.completed.push(root);
    let mut found = scan.finish()?;
    let _sort_span = crate::perf::span("scan.sort");
    found.entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

impl<'a> Scan<'a> {
    pub fn new(context: Context<'a>, output: Output<'a>) -> Self {
        Self {
            context,
            output,
            found: TrustedCapture::default(),
            completed: Vec::new(),
            files: Vec::new(),
            subtrees: Vec::new(),
        }
    }

    pub fn finish(mut self) -> io::Result<TrustedCapture> {
        self.flush()?;
        Ok(self.found)
    }

    /// Walks `subtree`, a folder of `parent`, `depth` levels below the root.
    pub fn walk_subtree(
        &mut self,
        parent: &PinnedDirectory,
        subtree: &Subtree,
        depth: usize,
    ) -> io::Result<()> {
        let Subtree { name, path, listed } = subtree;
        let child = parent
            .open_listed_child(name.as_ref(), false)
            .map_err(|e| entry_error(e, &parent.display_path().join(name), path, listed))?;
        let walked = self.walk(child, path, depth)?;
        self.completed.push(walked);
        if self.files.len() >= FLUSH_FILES || self.completed.len() >= FLUSH_DIRECTORIES {
            self.flush()?;
        }
        Ok(())
    }

    fn walk(
        &mut self,
        directory: PinnedDirectory,
        relative: &str,
        depth: usize,
    ) -> io::Result<Arc<ScannedDirectory>> {
        let listed = directory
            .verify_path_identity()
            .and_then(|()| self.list(&directory, relative))
            .map_err(|error| named(error, relative))?;
        let _entries_span = crate::perf::span("scan.entries");
        let directory = Arc::new(ScannedDirectory {
            handle: directory,
            path: relative.to_owned(),
            // Kept only to list the directory again.
            before: if self.context.request.relist {
                listed.iter().map(|(name, _)| name.clone()).collect()
            } else {
                Vec::new()
            },
        });
        let mut leaves = 0;
        for (name, metadata) in listed {
            if self.context.totals.is_stopped() {
                return Err(stopped());
            }
            let path = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            if !self.is_kept(&name, &path, &metadata)? {
                self.found.left_out.push(path);
                continue;
            }
            // No other entry can be too deep.
            if depth == MAX_CHECKOUT_DEPTH {
                check_depth(&path)?;
            }
            leaves += usize::from(!metadata.is_dir());
            if metadata.file_type().is_symlink() {
                let link = directory.handle.display_path().join(&name);
                let target = read_link(&link);
                let target = target.map_err(|e| entry_error(e, &link, &path, &metadata))?;
                let content = CheckoutProjectionContent::Symlink { target };
                self.found
                    .entries
                    .push(CheckoutProjectionEntry { path, content });
            } else if metadata.is_dir() {
                let listed = metadata;
                let subtree = Subtree { name, path, listed };
                if depth == 0 {
                    self.subtrees.push(subtree);
                } else {
                    self.walk_subtree(&directory.handle, &subtree, depth + 1)?;
                }
            } else if metadata.is_file() {
                self.record_file(&directory, name, path, metadata);
            } else {
                return Err(invalid(&format!(
                    "{path}: neither a file, a folder nor a link"
                )));
            }
        }
        // Before any file of it is read.
        check_folder(relative, leaves)?;
        Ok(directory)
    }

    fn list(
        &self,
        directory: &PinnedDirectory,
        relative: &str,
    ) -> io::Result<Vec<(String, fs::Metadata)>> {
        let _span = crate::perf::span("scan.list");
        let kept = self.context.request.listings;
        match kept.and_then(|listings| listings.take(relative, directory)) {
            Some(listed) => Ok(listed),
            None => list_with_metadata(directory.display_path(), self.context.request.max_entries),
        }
    }

    /// Whether the checkout holds the entry `path`, named `name`: it is neither
    /// ignored nor the metadata of Layrs or git. A new name that no folder may
    /// receive is an error.
    fn is_kept(&self, name: &str, path: &str, metadata: &fs::Metadata) -> io::Result<bool> {
        if name.eq_ignore_ascii_case(".layrs") || name.eq_ignore_ascii_case(".git") {
            return Ok(false);
        }
        self.context.charge_entry()?;
        let Request { tracked, .. } = self.context.request;
        // A tracked path is a path of the validated base projection, so
        // already canonical; any other is validated here.
        let exact = tracked.contains(path);
        if !exact {
            layrs_core::scm::RepoPath::check(path).map_err(|e| invalid(&format!("{path}: {e}")))?;
        }
        let is_dir = metadata.is_dir();
        // Only a directory can hold tracked descendants.
        if exact || (is_dir && tracked.holds_below(&format!("{path}/"))) {
            return Ok(true);
        }
        let ignored = self.context.ignored;
        if ignored.ignores(path, is_dir) {
            return Ok(is_dir && ignored.has_exceptions);
        }
        // A folder is not recorded, only what it holds.
        if !is_dir {
            layrs_core::scm::refuse_metadata(path).map_err(|e| invalid(&e.to_string()))?;
        }
        Ok(true)
    }

    /// A file of `directory`: to hash, unless the caller vouches for it.
    fn record_file(
        &mut self,
        directory: &Arc<ScannedDirectory>,
        name: String,
        path: String,
        listed: fs::Metadata,
    ) {
        let trust = self.context.request.trust;
        let Some(trusted) = trust.and_then(|trust| trust(&path, &listed)) else {
            self.files.push(FileTask {
                directory: directory.clone(),
                name,
                path,
                listed,
            });
            return;
        };
        self.found.trusted += 1;
        self.found.entries.push(CheckoutProjectionEntry {
            path,
            content: CheckoutProjectionContent::File {
                file_id: trusted.file_id,
                byte_length: trusted.length,
                executable: trusted.executable,
            },
        });
    }

    /// Hashes every pending file, then rechecks and closes every directory
    /// whose subtree is complete (children before parents).
    fn flush(&mut self) -> io::Result<()> {
        self.hash_files()?;
        for directory in std::mem::take(&mut self.completed) {
            self.check_again(&directory)
                .map_err(|error| named(error, &directory.path))?;
        }
        Ok(())
    }

    /// Whether `directory` is still the one that was read, and holds the same
    /// names if asked.
    fn check_again(&self, directory: &ScannedDirectory) -> io::Result<()> {
        directory.handle.verify_path_identity()?;
        if self.context.request.relist {
            let _relist = crate::perf::span("scan.relist");
            let disk = directory.handle.display_path();
            if list(disk, self.context.request.max_entries)? != directory.before {
                return Err(unstable());
            }
        }
        Ok(())
    }
}

/// The listing only classified the entry: the link is read here, twice.
fn read_link(disk: &Path) -> io::Result<String> {
    let metadata = fs::symlink_metadata(disk)?;
    if !metadata.file_type().is_symlink() {
        return Err(unstable());
    }
    let target = fs::read_link(disk)?;
    let target = target
        .to_str()
        .ok_or_else(|| invalid("the link's target is not UTF-8"))?
        .to_owned();
    if !same_metadata(&metadata, &fs::symlink_metadata(disk)?)
        || fs::read_link(disk)?.to_str() != Some(&target)
    {
        return Err(unstable());
    }
    Ok(target)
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
