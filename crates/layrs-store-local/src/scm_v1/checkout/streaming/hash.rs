//! The files of a scan, hashed on a few threads.
use super::scan::{Context, Output, Scan, ScannedDirectory, forward, is_stopped, stopped};
use super::*;
use layrs_core::scm::FileManifestBuilder;
use std::ops::Range;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{SyncSender, sync_channel},
};
use std::thread::{Scope, ScopedJoinHandle};

/// Threads hashing one walk's files. Measured on NTFS (2026-11-04): warm
/// files scale to ~2 threads and contend beyond; freshly written files
/// (antivirus scan on first open) keep scaling. Four balances both.
pub(super) const HASH_THREADS: usize = 4;

/// A file from this length on is hashed on a second thread when a slot is free:
/// a capture of one file gains nothing at 1 MiB, a quarter at 4 and a third at 16
/// (`FileManifestBuilder::hash_beside`).
const HASH_BESIDE_BYTES: u64 = 4 * 1024 * 1024;

/// Bounds of a run of files hashed under one slot.
const RUN_FILES: usize = 64;
const RUN_BYTES: u64 = 1024 * 1024;

pub(super) struct FileTask {
    pub directory: Arc<ScannedDirectory>,
    pub name: String,
    pub path: String,
    pub listed: fs::Metadata,
}

/// A task, by its index, and what became of it.
type Hashed = (usize, io::Result<ReadFile>);

/// A file, and its stamp as it was read.
type ReadFile = (TrustedFile, Option<StatKey>);

impl Scan<'_> {
    /// Hashes the recorded files. Results are applied in walk order and the
    /// first failing file in walk order is reported, as a sequential pass
    /// would: files are claimed in order and every claimed file completes.
    pub fn hash_files(&mut self) -> io::Result<()> {
        let _span = crate::perf::span("checkout.hash_files");
        let tasks = std::mem::take(&mut self.files);
        if tasks.is_empty() {
            return Ok(());
        }
        let at_once = crate::parallelism().clamp(1, HASH_THREADS);
        let threads = at_once.min(tasks.len());
        let own_slots = HashSlots::new(at_once);
        let hashing = Hashing {
            context: self.context,
            tasks: &tasks,
            runs: runs(&tasks),
            next: AtomicUsize::new(0),
            failed: AtomicBool::new(false),
            slots: match &self.output {
                Output::Observer(_) => &own_slots,
                Output::Subtree { slots, .. } => slots,
            },
        };
        let hashed = std::thread::scope(|scope| {
            let (workers, forwarded) = match &mut self.output {
                Output::Observer(observe) => {
                    let (sender, receiver) = sync_channel(threads * 2);
                    let workers = hashing.start(scope, threads, sender);
                    let forwarded = forward(observe, &receiver, hashing.context.totals);
                    (workers, forwarded)
                }
                Output::Subtree { contents, .. } => {
                    (hashing.start(scope, threads, contents.clone()), Ok(()))
                }
            };
            let hashed = join(workers, "checkout hash worker panicked");
            forwarded.and(hashed)
        })?;
        for (index, hashed) in hashed {
            let (hashed, stamp) = hashed?;
            let task = &tasks[index];
            let found = &mut self.found;
            found.hashed.push((task.path.clone(), stamp));
            found.entries.push(CheckoutProjectionEntry {
                path: task.path.clone(),
                content: CheckoutProjectionContent::File {
                    file_id: hashed.file_id,
                    byte_length: hashed.length,
                    executable: hashed.executable,
                },
            });
        }
        Ok(())
    }
}

/// Files are claimed in runs of up to a mebibyte: a slot, a claim and a message
/// per small file cost more than hashing it.
fn runs(tasks: &[FileTask]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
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
    runs
}

/// What the workers of one call did, in the order they claimed it.
pub(super) fn join<T>(
    workers: Vec<ScopedJoinHandle<'_, Vec<(usize, T)>>>,
    panicked: &str,
) -> io::Result<Vec<(usize, T)>> {
    // Every worker is joined: a scope panics for one that was not.
    let done: Vec<_> = workers.into_iter().map(ScopedJoinHandle::join).collect();
    let mut results = Vec::new();
    for done in done {
        results.extend(done.map_err(|_| io::Error::other(panicked))?);
    }
    results.sort_by_key(|(index, _)| *index);
    Ok(results)
}

/// Files being hashed, claimed run after run by the workers.
struct Hashing<'a> {
    context: Context<'a>,
    tasks: &'a [FileTask],
    runs: Vec<Range<usize>>,
    next: AtomicUsize,
    /// No run is claimed any more.
    failed: AtomicBool,
    slots: &'a HashSlots,
}

impl Hashing<'_> {
    fn start<'scope>(
        &'scope self,
        scope: &'scope Scope<'scope, '_>,
        threads: usize,
        contents: SyncSender<Vec<ReadContent>>,
    ) -> Vec<ScopedJoinHandle<'scope, Vec<Hashed>>> {
        (0..threads)
            .map(|_| {
                let contents = contents.clone();
                scope.spawn(move || self.work(&contents))
            })
            .collect()
    }

    fn work(&self, contents: &SyncSender<Vec<ReadContent>>) -> Vec<Hashed> {
        let mut done = Vec::new();
        while !self.failed.load(Ordering::Relaxed) {
            let run = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(run) = self.runs.get(run) else {
                break;
            };
            let _slot = self.slots.acquire();
            let mut sink = ContentSink {
                sender: contents,
                contents: Vec::new(),
                bytes: 0,
            };
            // A claimed run completes, or stops at its own failure.
            for index in run.clone() {
                let task = &self.tasks[index];
                let hashed = self.hash(task, &mut sink).map_err(|e| {
                    if is_stopped(&e) {
                        e
                    } else {
                        let disk = task.directory.handle.display_path().join(&task.name);
                        entry_error(e, &disk, &task.path, &task.listed)
                    }
                });
                let hashed = hashed.and_then(|hashed| {
                    if index + 1 == run.end {
                        sink.send()?;
                    }
                    Ok(hashed)
                });
                let failed = hashed.is_err();
                done.push((index, hashed));
                if failed {
                    self.failed.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        done
    }

    /// Reads one regular file as one stable observation: same file reopened by
    /// name, unchanged metadata, exact length, end of file. It goes to `sink` at
    /// once, unless it is stored; if it has several chunks, each as it is read.
    fn hash(&self, task: &FileTask, sink: &mut ContentSink<'_>) -> io::Result<ReadFile> {
        let directory = &task.directory.handle;
        let (mut file, identity, first) = directory.open_to_read(task.name.as_ref())?;
        let chunk_bytes = layrs_core::scm::fixed_chunk_bytes(first.len());
        let chunks = usize::try_from(first.len().div_ceil(chunk_bytes))
            .map_err(|_| invalid("file chunk count exceeds this platform"))?;
        // A small file is one chunk named by its FileId: one digest, computed
        // once.
        let chunking = layrs_core::scm::capture_chunking(first.len());
        let whole = chunking.is_whole();
        // Declared before the builder, which joins its thread when dropped.
        let _beside;
        let mut builder = FileManifestBuilder::new(chunking, first.len(), chunks)
            .map_err(|e| invalid(&e.to_string()))?;
        if first.len() >= HASH_BESIDE_BYTES {
            _beside = self.slots.try_acquire();
            if _beside.is_some() {
                builder.hash_beside();
            }
        }
        let mut remaining = first.len();
        let mut only = None;
        while remaining != 0 {
            if self.context.totals.is_stopped() {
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
            if chunks > 1 {
                sink.push(ReadContent::Chunk(chunk))?;
            } else {
                only = Some(chunk);
            }
            remaining -= count as u64;
        }
        if file.read(&mut [0u8; 1])? != 0 {
            return Err(unstable());
        }
        let (_reopened, reopened_identity, reopened) =
            directory.open_to_read(task.name.as_ref())?;
        if identity != reopened_identity
            || !same_metadata(&first, &file.metadata()?)
            || !same_metadata(&first, &reopened)
        {
            return Err(unstable());
        }
        let manifest = builder.finish().map_err(|e| invalid(&e.to_string()))?;
        let file_id = manifest.file_id().clone();
        let stored = self.context.request.stored;
        let stored = stored.and_then(|stored| stored.file_id(&task.path));
        // The chunks that left wait for their manifest.
        if stored != Some(&file_id) || chunks > 1 {
            sink.push(ReadContent::File(manifest.into(), only))?;
        }
        let file = TrustedFile {
            file_id,
            length: first.len(),
            executable: executable(&first),
        };
        Ok((file, StatKey::of(&first)))
    }
}

/// The contents of one run on their way to the observer, sent once they reach
/// a run's bytes and at its end.
struct ContentSink<'a> {
    sender: &'a SyncSender<Vec<ReadContent>>,
    contents: Vec<ReadContent>,
    bytes: u64,
}

impl ContentSink<'_> {
    fn push(&mut self, content: ReadContent) -> io::Result<()> {
        if let ReadContent::Chunk(chunk) | ReadContent::File(_, Some(chunk)) = &content {
            self.bytes += chunk.bytes().len() as u64;
        }
        self.contents.push(content);
        if self.bytes >= RUN_BYTES {
            self.send()?;
        }
        Ok(())
    }

    fn send(&mut self) -> io::Result<()> {
        self.bytes = 0;
        if self.contents.is_empty() {
            return Ok(());
        }
        self.sender
            .send(std::mem::take(&mut self.contents))
            .map_err(|_| io::Error::other("checkout scan stopped"))
    }
}

/// At most `HASH_THREADS` files hashed at once across the parallel subtrees of
/// one walk.
pub(super) struct HashSlots {
    free: Mutex<usize>,
    released: Condvar,
}

impl HashSlots {
    pub fn new(count: usize) -> Self {
        Self {
            free: Mutex::new(count.max(1)),
            released: Condvar::new(),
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
