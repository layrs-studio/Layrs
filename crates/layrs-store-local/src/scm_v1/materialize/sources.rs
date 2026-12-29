//! Where the bytes of new files come from, and the threads that write them.
use super::*;
use crate::verified_writer::VerifiedWriter;
use layrs_core::scm::{ChunkId, FileId};

/// Writes one file's bytes into its staged file.
pub type WriteContent<'c> = dyn FnMut(&mut dyn Write) -> io::Result<()> + 'c;
/// Stages the file at a position of the paths asked, from its content.
pub type StageContent<'s> = dyn FnMut(usize, &mut WriteContent<'_>) -> io::Result<()> + 's;
/// Thread-safe source of several files at once: calls back once per path.
pub type SharedSource<'a> = dyn Fn(&[&str], &mut StageContent<'_>) -> io::Result<()> + Sync + 'a;

/// The bytes of the new files.
#[allow(clippy::type_complexity)]
pub enum FileSource<'a> {
    /// One file after the other.
    Single(&'a mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>),
    /// A few files at a time, on several threads: reads, verification and
    /// writes overlap.
    Shared(&'a SharedSource<'a>),
}

/// All callbacks are local prepared I/O, never network operations.
#[allow(clippy::type_complexity)]
pub struct CheckoutSources<'a> {
    pub files: FileSource<'a>,
    /// The Chunks that the batch brings, and how to read them.
    pub chunks: &'a [(ChunkId, u64)],
    pub read_chunk: &'a mut dyn FnMut(&ChunkId) -> layrs_store::scm::Result<Vec<u8>>,
    /// Called once after the last file, before any journal/commit phase: a
    /// source may hold a shared Store capability while staging and must
    /// release it here (never across exclusive phases).
    pub end_staging: Option<&'a mut dyn FnMut()>,
    /// A shared session on this Store the caller hands over (the one its
    /// reads for this transition held), or an empty slot: the
    /// materializer's first reads use it instead of opening the Store, and
    /// on the direct path it is put back for the staging; on any other path
    /// it is released before the Store is taken exclusively. The caller's
    /// `end_staging` empties the slot.
    pub session: Option<&'a std::sync::Mutex<Option<NativeStoreOpen>>>,
}

impl CheckoutSources<'_> {
    pub(super) fn take_session(&self) -> Option<NativeStoreOpen> {
        self.session?.lock().ok()?.take()
    }

    pub(super) fn hand_back(&self, session: NativeStoreOpen) {
        if let Some(Ok(mut slot)) = self.session.map(std::sync::Mutex::lock) {
            *slot = Some(session);
        }
    }

    pub(super) fn end_staging(&mut self) {
        if let Some(end) = self.end_staging.as_mut() {
            end();
        }
    }
}

/// One new file to write.
pub(super) struct FileJob<'a> {
    /// The position of `path` among the changed paths.
    pub index: usize,
    pub path: &'a str,
    pub file_id: &'a FileId,
    pub length: u64,
    pub executable: bool,
}

pub(super) fn file_jobs<'a>(change: &Change<'a>) -> Vec<FileJob<'a>> {
    change
        .paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| match change.next.get(path)? {
            CheckoutProjectionContent::File {
                file_id,
                byte_length,
                executable,
            } => Some(FileJob {
                index,
                path,
                file_id,
                length: *byte_length,
                executable: *executable,
            }),
            CheckoutProjectionContent::Symlink { .. } => None,
        })
        .collect()
}

/// Positions of the items whose directories are `parents`, in an order that
/// takes the directories in turn, one item each: consecutive positions are
/// in different directories as long as several remain.
pub(super) fn spread_by_directory<'p>(parents: impl Iterator<Item = &'p str>) -> Vec<usize> {
    let mut groups: BTreeMap<&str, std::collections::VecDeque<usize>> = BTreeMap::new();
    let mut count = 0;
    for (position, parent) in parents.enumerate() {
        groups.entry(parent).or_default().push_back(position);
        count += 1;
    }
    let mut queues: Vec<_> = groups.into_values().collect();
    let mut order = Vec::with_capacity(count);
    while !queues.is_empty() {
        queues.retain_mut(|queue| {
            order.extend(queue.pop_front());
            !queue.is_empty()
        });
    }
    order
}

/// A file just created, to be filled.
pub(super) trait CreatedFile: Send {
    fn output(&mut self) -> &mut dyn Write;
}
impl CreatedFile for PinnedFile {
    fn output(&mut self) -> &mut dyn Write {
        self.file_mut()
    }
}
impl CreatedFile for fs::File {
    fn output(&mut self) -> &mut dyn Write {
        self
    }
}

/// Writes every file, each exclusively created by `create`, and returns by its
/// index what `finish` makes of it once its bytes are proven against its FileId
/// and length (on its writer thread). With a shared source files are written
/// concurrently; the first failure in the order of the jobs is reported.
pub(super) fn write_files<H: CreatedFile, T: Send>(
    create: &(dyn Fn(&FileJob<'_>) -> io::Result<H> + Sync),
    finish: &(dyn Fn(&FileJob<'_>, H) -> io::Result<T> + Sync),
    jobs: &[FileJob<'_>],
    sources: &mut CheckoutSources<'_>,
) -> io::Result<BTreeMap<usize, T>> {
    let _span = crate::perf::span("stage.files");
    let stage_one = |job: &FileJob<'_>, write: &mut WriteContent<'_>| -> io::Result<T> {
        let created = crate::perf::span("stage.create");
        let mut file = create(job)?;
        drop(created);
        let _write = crate::perf::span("stage.write");
        let mut verified = VerifiedWriter::new(file.output(), job.file_id, job.length);
        write(&mut verified)?;
        verified.finish()?;
        finish(job, file)
    };
    let mut staged = BTreeMap::new();
    let shared = match &mut sources.files {
        FileSource::Shared(shared) => *shared,
        FileSource::Single(write_file) => {
            for job in jobs {
                let file = stage_one(job, &mut |output| write_file(job.path, output))?;
                staged.insert(job.index, file);
            }
            return Ok(staged);
        }
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let batches = batches(jobs);
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8)
        .min(batches.len().max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let stage_batch = |batch: &[FileJob<'_>]| -> io::Result<Vec<(usize, T)>> {
        let paths: Vec<&str> = batch.iter().map(|job| job.path).collect();
        let mut done = Vec::with_capacity(batch.len());
        shared(&paths, &mut |position, content| {
            let job = &batch[position];
            done.push((job.index, stage_one(job, content)?));
            Ok(())
        })?;
        Ok(done)
    };
    // Concurrent workers write into different directories: files created
    // at once in one NTFS directory serialize on it (8 threads, 1,000 files
    // each: about 3.7 times slower than in separate directories).
    let order = spread_by_directory(batches.iter().map(|batch| split(batch[0].path).0));
    let mut results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                let (next, stop, stage_batch) = (&next, &stop, &stage_batch);
                let (order, batches) = (&order, &batches);
                scope.spawn(move || {
                    let mut done = Vec::new();
                    while !stop.load(Ordering::Relaxed) {
                        let claimed = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&position) = order.get(claimed) else {
                            break;
                        };
                        let result = stage_batch(batches[position]);
                        if result.is_err() {
                            stop.store(true, Ordering::Relaxed);
                        }
                        done.push((position, result));
                    }
                    done
                })
            })
            .collect::<Vec<_>>();
        let mut results = Vec::with_capacity(batches.len());
        let mut panicked = false;
        for worker in workers {
            match worker.join() {
                Ok(done) => results.extend(done),
                Err(_) => panicked = true,
            }
        }
        if panicked {
            return Err(error("checkout staging worker panicked"));
        }
        Ok(results)
    })?;
    results.sort_by_key(|(position, _)| *position);
    for (_, result) in results {
        staged.extend(result?);
    }
    if staged.len() != jobs.len() {
        return Err(error(
            "checkout staging stopped before every file was written",
        ));
    }
    Ok(staged)
}

/// Runs of consecutive files a worker stages together: neighbours in path
/// order were stored together, so one read answers many of them.
fn batches<'j, 'a>(jobs: &'j [FileJob<'a>]) -> Vec<&'j [FileJob<'a>]> {
    const FILES: usize = 64;
    const BYTES: u64 = 1024 * 1024;
    let mut batches = Vec::new();
    let mut rest = jobs;
    while !rest.is_empty() {
        let mut bytes = 0u64;
        let count = rest
            .iter()
            .take(FILES)
            .take_while(|job| {
                let first = bytes == 0;
                bytes = bytes.saturating_add(job.length.max(1));
                first || bytes <= BYTES
            })
            .count();
        let (batch, next) = rest.split_at(count);
        batches.push(batch);
        rest = next;
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_positions_spread_over_directories() {
        let parents = ["a", "a", "a", "b", "b", "", "c"];
        let order = spread_by_directory(parents.iter().copied());
        assert_eq!(order, vec![5, 0, 3, 6, 1, 4, 2]);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..parents.len()).collect::<Vec<_>>());
    }
}
