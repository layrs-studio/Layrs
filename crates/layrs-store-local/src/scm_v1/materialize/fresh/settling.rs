//! Keeps written files open until later writes to them are sure to show.
use std::{
    fs,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{SendError, Sender, channel},
    },
    thread::{Builder, JoinHandle},
    time::{Duration, Instant},
};

/// Closes written files once a timestamp margin has passed since their last
/// write. Each handle shares no write access, so until it is closed no other
/// process can change the file; a write after the close stamps a later
/// modification time. A few threads close them as they come due (closing is
/// where an antivirus scans a new file), overlapping the other writes.
pub(super) struct SettlingClose {
    sender: Mutex<Option<Sender<(Instant, fs::File)>>>,
    /// Set to close every remaining handle at once (a failed write).
    now: Arc<AtomicBool>,
    /// Some handle was closed before its margin passed (no closing thread
    /// could take it): the proofs are not settled.
    unsettled: AtomicBool,
    workers: Vec<JoinHandle<()>>,
    margin: Duration,
}

impl SettlingClose {
    pub fn new(margin: Duration) -> Self {
        let threads = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .clamp(2, 8);
        Self::with_threads(margin, threads)
    }

    /// `threads` closing threads (tests start none: as if none could be
    /// spawned).
    fn with_threads(margin: Duration, threads: usize) -> Self {
        let (sender, receiver) = channel::<(Instant, fs::File)>();
        let receiver = Arc::new(Mutex::new(receiver));
        let now = Arc::new(AtomicBool::new(false));
        let workers: Vec<JoinHandle<()>> = (0..threads)
            .filter_map(|_| {
                let receiver = Arc::clone(&receiver);
                let now = Arc::clone(&now);
                Builder::new()
                    .spawn(move || {
                        loop {
                            let next = match receiver.lock() {
                                Ok(receiver) => receiver.recv(),
                                Err(_) => return,
                            };
                            let Ok((due, file)) = next else {
                                return;
                            };
                            let wait = due.saturating_duration_since(Instant::now());
                            if !wait.is_zero() && !now.load(Ordering::Acquire) {
                                std::thread::sleep(wait);
                            }
                            drop(file);
                        }
                    })
                    .ok()
            })
            .collect();
        let unsettled = AtomicBool::new(workers.is_empty());
        Self {
            sender: Mutex::new(Some(sender)),
            now,
            unsettled,
            workers,
            margin,
        }
    }

    /// Holds `file` until the margin has passed from now (its last write
    /// was just before); closes it at once if no closer is running.
    pub fn close_later(&self, file: fs::File) {
        let due = Instant::now() + self.margin;
        let sent = self
            .sender
            .lock()
            .ok()
            .and_then(|sender| sender.as_ref().map(|sender| sender.send((due, file))));
        match sent {
            Some(Ok(())) => {}
            Some(Err(SendError((_, file)))) => {
                self.unsettled.store(true, Ordering::Release);
                drop(file);
            }
            None => self.unsettled.store(true, Ordering::Release),
        }
    }

    /// Every handle closed: as each comes due (`wait`), or at once. Whether
    /// every one was held until its margin passed.
    pub fn end(mut self, wait: bool) -> bool {
        self.finish(wait);
        wait && !self.unsettled.load(Ordering::Acquire)
    }

    fn finish(&mut self, wait: bool) {
        if !wait {
            self.now.store(true, Ordering::Release);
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
    use super::*;

    /// Without a closing thread no handle is held through its margin: the
    /// proofs are reported unsettled, so entries stay racy.
    #[test]
    fn handles_not_held_through_their_margin_leave_proofs_unsettled() {
        let dir = std::env::temp_dir().join(format!("layrs-settle-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let file = || fs::File::create(dir.join("f")).unwrap();
        let none = SettlingClose::with_threads(Duration::from_millis(1), 0);
        none.close_later(file());
        assert!(!none.end(true));
        let held = SettlingClose::with_threads(Duration::from_millis(1), 2);
        held.close_later(file());
        assert!(held.end(true));
        let aborted = SettlingClose::with_threads(Duration::from_millis(1), 2);
        aborted.close_later(file());
        assert!(!aborted.end(false));
        let _ = fs::remove_dir_all(&dir);
    }
}
