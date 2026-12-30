//! Installs a sequence of objects on a few threads, as one batch.
use super::*;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// One object for `NativeCasWriter::put_ordered`.
pub enum PutItem<'o> {
    Borrowed(&'o CanonicalObject),
    Owned(CanonicalObject),
}

impl PutItem<'_> {
    /// Bytes this item holds in memory beyond the caller's own data.
    fn owned_bytes(&self) -> u64 {
        match self {
            Self::Owned(CanonicalObject::ChunkRaw(chunk)) => chunk.bytes().len() as u64,
            Self::Owned(_) | Self::Borrowed(_) => 0,
        }
    }

    fn object(&self) -> &CanonicalObject {
        match self {
            Self::Borrowed(object) => object,
            Self::Owned(object) => object,
        }
    }

    /// The part of a run this item takes, in bytes to encode and hash: small
    /// contents and manifests share one, any other object has its own.
    fn weight(&self) -> u64 {
        match self.object() {
            CanonicalObject::ChunkRaw(chunk) => 1024 + chunk.bytes().len() as u64,
            CanonicalObject::FileManifest(manifest) => 1024 * (1 + manifest.chunks().len() as u64),
            _ => MAX_RUN_WEIGHT,
        }
    }
}

/// An object of a batch that `put_ordered` installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOutcome {
    pub object_id: StoreObjectId,
    /// Whether a sound copy was registered, or an equal object came before it
    /// in the batch.
    pub existed: bool,
}

/// Items a worker takes at once, so that small ones do not wake a worker each,
/// with their places in the sequence.
type Run<'o> = Vec<(usize, PutItem<'o>)>;

/// The weight (`PutItem::weight`) of a run of several items.
const MAX_RUN_WEIGHT: u64 = 64 * 1024;

/// The bytes that items submitted and not installed yet may own, so that a
/// streamed source never accumulates in memory; one item is always admitted.
const MAX_IN_FLIGHT_BYTES: u64 = 8 * 1024 * 1024;

impl NativeCasWriter<'_> {
    /// Installs a sequence of objects on a few worker threads: each is a
    /// verified registered copy, a record of the batch's pack, or (too large
    /// for a pack) a loose file staged, published without replacement and
    /// reread. Nothing is present until SQLite registers what
    /// `take_publication` returns, and all of it is durable before this
    /// returns.
    ///
    /// `source` is drained on the caller's thread in order and may read
    /// external input. Its first error ends the batch and is returned; so does
    /// the first object that cannot be installed (the inner result), and
    /// nothing after it is. Outcomes are in the order of `source`. Fault
    /// injectors are consulted from worker threads.
    pub fn put_ordered<'o, E>(
        &self,
        source: impl FnMut() -> Option<std::result::Result<PutItem<'o>, E>>,
    ) -> std::result::Result<CasResult<Vec<InstallOutcome>>, E> {
        let _span = crate::perf::span("cas.put_ordered");
        let cas = self.reader();
        let batch = match RunningBatch::begin(cas) {
            Ok(batch) => batch,
            Err(error) => return Ok(Err(error)),
        };
        let installed = Installs::new(cas).run(source)?;
        Ok(installed.and_then(|outcomes| batch.finish().map(|()| outcomes)))
    }
}

/// A batch: abandoned if it is dropped before it finished.
struct RunningBatch<'c>(&'c NativeCas);

impl<'c> RunningBatch<'c> {
    fn begin(cas: &'c NativeCas) -> CasResult<Self> {
        cas.begin_batch()?;
        Ok(Self(cas))
    }

    /// Publishes the batch's pack, then makes all the batch published durable.
    fn finish(self) -> CasResult<()> {
        self.0.finish_pack_batch()?;
        self.0.end_batch()
    }
}

impl Drop for RunningBatch<'_> {
    fn drop(&mut self) {
        self.0.abandon_batch();
    }
}

/// What the threads of one batch share.
struct Installs<'c> {
    cas: &'c NativeCas,
    progress: Mutex<Progress>,
    /// `progress` changed.
    changed: Condvar,
}

#[derive(Default)]
struct Progress {
    /// An object could not be installed, or a worker panicked: nothing more
    /// is.
    failed: bool,
    /// Bytes owned by the items submitted and not installed yet.
    in_flight: u64,
}

impl<'c> Installs<'c> {
    fn new(cas: &'c NativeCas) -> Self {
        Self {
            cas,
            progress: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    /// Installs what `source` gives: its outcomes in order, or the first
    /// failure.
    fn run<'o, E>(
        &self,
        source: impl FnMut() -> Option<std::result::Result<PutItem<'o>, E>>,
    ) -> std::result::Result<CasResult<Vec<InstallOutcome>>, E> {
        let threads = std::thread::available_parallelism()
            .map_or(4, |threads| threads.get())
            .clamp(1, 8);
        let (runs, receiver) = sync_channel(threads);
        // Owned by the workers only: once none is left, `send` fails instead of
        // blocking.
        let receiver = Arc::new(Mutex::new(receiver));
        let (submitted, workers) = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    let receiver = Arc::clone(&receiver);
                    scope.spawn(move || self.work(&receiver))
                })
                .collect();
            drop(receiver);
            let submitted = self.submit(source, &runs);
            drop(runs);
            let workers: Vec<_> = workers.into_iter().map(|worker| worker.join()).collect();
            (submitted, workers)
        });
        submitted?;
        let mut installed = Vec::new();
        for worker in workers {
            let Ok(done) = worker else {
                return Ok(Err(io_error(
                    "install CAS objects",
                    &self.cas.objects_dir,
                    io::Error::other("CAS install worker panicked"),
                )));
            };
            installed.extend(done);
        }
        installed.sort_unstable_by_key(|(index, _)| *index);
        Ok(installed.into_iter().map(|(_, result)| result).collect())
    }

    /// Hands the items of `source` to the workers, until it ends or fails or
    /// an install does.
    fn submit<'o, E>(
        &self,
        mut source: impl FnMut() -> Option<std::result::Result<PutItem<'o>, E>>,
        runs: &SyncSender<Run<'o>>,
    ) -> std::result::Result<(), E> {
        let mut run = Vec::new();
        let mut run_weight = 0;
        let mut index = 0;
        while !self.progress().failed {
            let next = {
                let _span = crate::perf::span("cas.put_source");
                source()
            };
            let Some(item) = next.transpose()? else { break };
            // A full run leaves before this item may wait: what it waits for
            // is always in the workers' hands.
            let weight = item.weight();
            if run_weight + weight > MAX_RUN_WEIGHT && !run.is_empty() {
                if runs.send(std::mem::take(&mut run)).is_err() {
                    break;
                }
                run_weight = 0;
            }
            self.wait_for_room(item.owned_bytes());
            run.push((index, item));
            run_weight += weight;
            index += 1;
        }
        // Refused only when every worker panicked, which `run` reports.
        let _ = runs.send(run);
        Ok(())
    }

    /// Waits until `size` more bytes may be in flight, or nothing is worth
    /// waiting for.
    fn wait_for_room(&self, size: u64) {
        if size == 0 {
            return;
        }
        let full = |progress: &mut Progress| {
            !progress.failed
                && progress.in_flight > 0
                && progress.in_flight.saturating_add(size) > MAX_IN_FLIGHT_BYTES
        };
        let mut progress = self
            .changed
            .wait_while(self.progress(), full)
            .unwrap_or_else(PoisonError::into_inner);
        progress.in_flight = progress.in_flight.saturating_add(size);
    }

    /// Installs the runs it receives; after a failure, none of what is left.
    fn work(&self, runs: &Mutex<Receiver<Run<'_>>>) -> Vec<(usize, CasResult<InstallOutcome>)> {
        let _guard = FailOnPanic(self);
        let mut done = Vec::new();
        loop {
            let received = match runs.lock() {
                Ok(runs) => runs.recv(),
                Err(_) => break,
            };
            let Ok(run) = received else { break };
            if self.progress().failed {
                continue;
            }
            for (index, item) in run {
                let result = {
                    let _span = crate::perf::span("cas.put_in_batch");
                    self.cas.put_in_batch(item.object())
                };
                let (size, failed) = (item.owned_bytes(), result.is_err());
                drop(item);
                self.installed(size, failed);
                done.push((index, result));
                if failed {
                    break;
                }
            }
        }
        done
    }

    fn installed(&self, size: u64, failed: bool) {
        let mut progress = self.progress();
        progress.in_flight = progress.in_flight.saturating_sub(size);
        progress.failed |= failed;
        self.changed.notify_all();
    }

    /// No update of it can panic: a poisoned lock holds it whole.
    fn progress(&self) -> MutexGuard<'_, Progress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Ends the batch when a worker panics: the bytes it held would be waited for
/// forever.
struct FailOnPanic<'a, 'c>(&'a Installs<'c>);

impl Drop for FailOnPanic<'_, '_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.installed(0, true);
        }
    }
}
