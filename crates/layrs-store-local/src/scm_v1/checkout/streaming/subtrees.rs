//! The root's subdirectories, walked in parallel.
use super::hash::{HASH_THREADS, HashSlots, join};
use super::scan::{Context, FLUSH_DIRECTORIES, Output, Scan, is_stopped, open_directory};
use super::*;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc::{SyncSender, sync_channel},
};

/// A directory still to walk. It is opened, relative to its pinned parent, only
/// when its walk starts: open handles are bounded by the walks in progress, not
/// by the width of the root.
pub(super) struct Subtree {
    pub name: String,
    pub disk: PathBuf,
    /// In the checkout.
    pub path: String,
    pub listed: fs::Metadata,
}

impl Subtree {
    pub fn open(&self, parent: &PinnedDirectory) -> io::Result<PinnedDirectory> {
        parent
            .open_child_for_traversal(self.name.as_ref())
            .map_err(|e| retype_error(e, &self.disk, &self.listed))
    }
}

/// The listing's entry metadata classifies each name without another path
/// stat. If opening by that class fails because the entry changed kind since
/// the listing, the pass is unstable (retried), as a fresh stat would have
/// classified it differently; any other failure is reported unchanged.
///
/// An entry gone since the listing (a folder deleted while the walk ran) is the
/// same kind of change: the pass is retried.
pub(super) fn retype_error(error: io::Error, disk: &Path, listed: &fs::Metadata) -> io::Error {
    match fs::symlink_metadata(disk) {
        Ok(fresh) if fresh.file_type() != listed.file_type() => unstable(),
        Err(gone) if gone.kind() == io::ErrorKind::NotFound => unstable(),
        _ => error,
    }
}

impl Scan<'_> {
    /// Walks each subdirectory of the root as its own scan, on up to eight
    /// threads when there are several, while this thread forwards their chunks
    /// to the observer and reports progress. The first failing subtree, in name
    /// order, decides the error.
    pub fn walk_subtrees(&mut self, mut subtrees: Vec<Subtree>) -> io::Result<()> {
        let root = open_directory(&self.directories, 0)?;
        if subtrees.len() < 2 {
            let Some(subtree) = subtrees.pop() else {
                return Ok(());
            };
            let child = subtree.open(root)?;
            return self.walk(child, subtree.disk, &subtree.path, 1);
        }
        let Output::Caller(caller) = &mut self.output else {
            return Err(io::Error::other("only the root has subtrees"));
        };
        let _span = crate::perf::span("scan.subtrees");
        let threads = subtree_threads(subtrees.len(), self.context.request.limits.max_depth);
        let walks = Walks {
            context: self.context,
            root,
            subtrees: &subtrees,
            next: AtomicUsize::new(0),
            slots: HashSlots::new(HASH_THREADS),
        };
        // Only hashers send, `HASH_THREADS` at once.
        let (sender, receiver) = sync_channel(HASH_THREADS * 2);
        let found = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let (walks, sender) = (&walks, sender.clone());
                    scope.spawn(move || walks.work(&sender))
                })
                .collect();
            drop(sender);
            let forwarded = caller.forward(&receiver, self.context.totals);
            let found = join(workers, "checkout walk worker panicked");
            forwarded.and(found)
        })?;
        // The first real failure; scans it stopped report less.
        let mut first_stop = None;
        for (_, found) in found {
            match found {
                Ok(found) => self.found.extend(found),
                Err(error) if is_stopped(&error) => {
                    first_stop.get_or_insert(error);
                }
                Err(error) => return Err(error),
            }
        }
        first_stop.map_or(Ok(()), Err)
    }
}

/// Subtrees being walked, each claimed by one worker.
struct Walks<'a> {
    context: Context<'a>,
    root: &'a PinnedDirectory,
    subtrees: &'a [Subtree],
    next: AtomicUsize,
    slots: HashSlots,
}

impl Walks<'_> {
    fn work(&self, chunks: &SyncSender<Vec<Chunk>>) -> Vec<(usize, io::Result<TrustedCapture>)> {
        let mut done = Vec::new();
        while !self.context.totals.is_stopped() {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(subtree) = self.subtrees.get(index) else {
                break;
            };
            let found = self.walk(subtree, chunks.clone());
            if found.is_err() {
                self.context.totals.stop();
            }
            done.push((index, found));
        }
        done
    }

    fn walk(
        &self,
        subtree: &Subtree,
        chunks: SyncSender<Vec<Chunk>>,
    ) -> io::Result<TrustedCapture> {
        let output = Output::Subtree {
            chunks,
            slots: &self.slots,
        };
        let mut scan = Scan::new(self.context, output);
        let child = subtree.open(self.root)?;
        scan.walk(child, subtree.disk.clone(), &subtree.path, 1)?;
        scan.finish()
    }
}

/// Subtrees walked at once: up to eight, and never more than the process's
/// open-file limit allows. A walk keeps at most its chain of directories (one
/// per level, `max_depth` at most), a batch of completed directories and a few
/// files open; all walks together stay within half the limit. Windows handles
/// have no such low limit.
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

#[cfg(test)]
mod tests {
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
}
