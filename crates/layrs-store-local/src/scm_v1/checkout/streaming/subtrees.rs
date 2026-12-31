//! The root's subdirectories, walked in parallel.
use super::hash::{HASH_THREADS, HashSlots, join};
use super::scan::{Context, FLUSH_DIRECTORIES, Output, Scan, forward, is_stopped};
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
    /// In the checkout.
    pub path: String,
    pub listed: fs::Metadata,
}

impl Scan<'_> {
    /// Walks each subdirectory of the root as its own scan, on up to eight
    /// threads when there are several, while this thread forwards what they read
    /// to the observer. The first failing subtree, in name order, decides the
    /// error.
    pub fn walk_subtrees(&mut self, root: &PinnedDirectory) -> io::Result<()> {
        let subtrees = std::mem::take(&mut self.subtrees);
        if subtrees.len() < 2 {
            return subtrees
                .iter()
                .try_for_each(|subtree| self.walk_subtree(root, subtree, 1));
        }
        let Output::Observer(observe) = &mut self.output else {
            return Err(io::Error::other("only the root has subtrees"));
        };
        let _span = crate::perf::span("scan.subtrees");
        let threads = subtree_threads(subtrees.len());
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
            let forwarded = forward(observe, &receiver, self.context.totals);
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
    fn work(
        &self,
        contents: &SyncSender<Vec<ReadContent>>,
    ) -> Vec<(usize, io::Result<TrustedCapture>)> {
        let mut done = Vec::new();
        while !self.context.totals.is_stopped() {
            let index = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(subtree) = self.subtrees.get(index) else {
                break;
            };
            let found = self.walk(subtree, contents.clone());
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
        contents: SyncSender<Vec<ReadContent>>,
    ) -> io::Result<TrustedCapture> {
        let output = Output::Subtree {
            contents,
            slots: &self.slots,
        };
        let mut scan = Scan::new(self.context, output);
        scan.walk_subtree(self.root, subtree, 1)?;
        scan.finish()
    }
}

/// Subtrees walked at once: up to eight, and never more than the process's
/// open-file limit allows. A walk keeps at most its chain of directories (one
/// per level, `MAX_CHECKOUT_DEPTH` at most), a batch of completed directories and a few
/// files open; all walks together stay within half the limit. Windows handles
/// have no such low limit.
fn subtree_threads(subtrees: usize) -> usize {
    walkers_within(crate::parallelism(), subtrees, open_file_limit())
}

/// `subtree_threads` for `available` threads and an open-file `limit`
/// (`None`: no such low limit).
fn walkers_within(available: usize, subtrees: usize, limit: Option<usize>) -> usize {
    let wanted = available.clamp(1, 8).min(subtrees);
    let Some(limit) = limit else {
        return wanted;
    };
    let per_walk = MAX_CHECKOUT_DEPTH + 1 + FLUSH_DIRECTORIES + HASH_THREADS + 4;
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
        assert_eq!(walkers_within(16, 10, None), 8);
        assert_eq!(walkers_within(16, 3, None), 3);
        // 1,024 files, depth 128: three walks of at most 169 handles each.
        assert_eq!(walkers_within(8, 10, Some(1024)), 3);
        // A tiny limit still walks, one subtree at a time.
        assert_eq!(walkers_within(8, 10, Some(256)), 1);
    }
}
