use super::*;
use layrs_core::scm::{ChunkId, FileId};

/// Writes one file's bytes into its staged file.
pub type WriteContent<'c> = dyn FnMut(&mut dyn Write) -> io::Result<()> + 'c;
/// Stages the file at a position of the paths asked, from its content.
pub type StageContent<'s> = dyn FnMut(usize, &mut WriteContent<'_>) -> io::Result<()> + 's;
/// Thread-safe source of several files at once: calls back once per path.
pub type SharedSource<'a> = dyn Fn(&[&str], &mut StageContent<'_>) -> io::Result<()> + Sync + 'a;

/// All callbacks are local prepared I/O, never network operations.
#[allow(clippy::type_complexity)]
pub struct CheckoutSources<'a> {
    pub chunks: &'a [(ChunkId, u64)],
    pub read_chunk: &'a mut dyn FnMut(&ChunkId) -> layrs_store::scm::Result<Vec<u8>>,
    pub write_file: &'a mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
    /// Called once after the last `write_file`, before any journal/commit
    /// phase: a source may hold a shared Store capability while staging and
    /// must release it here (never across exclusive phases).
    pub end_staging: Option<&'a mut dyn FnMut()>,
    /// Optional thread-safe equivalent of `write_file`, for a few files at a
    /// time. When present, files are staged concurrently (reads, verification
    /// and writes overlap).
    pub write_file_shared: Option<&'a SharedSource<'a>>,
    /// A shared session on this Store the caller hands over (the one its
    /// reads for this transition held), or an empty slot: the
    /// materializer's first reads use it instead of opening the Store, and
    /// on the direct path it is put back for the staging; on any other path
    /// it is released before the Store is taken exclusively. The caller's
    /// `end_staging` empties the slot.
    pub session: Option<&'a std::sync::Mutex<Option<NativeStoreOpen>>>,
}

/// One regular file to stage as `new-{index}` in the backup directory.
pub(super) struct StageJob<'a> {
    pub index: usize,
    pub path: &'a str,
    pub file_id: &'a FileId,
    pub length: u64,
}

/// Creates and writes every staged file, each through `VerifiedWriter`
/// (exclusive creation, bytes proven against the FileId and length). With a
/// shared source the files are staged concurrently; claims are in order and
/// the first failure in staging order is reported. No per-file flush: see the
/// checkout durability contract in `materialize`.
pub(super) fn stage_files(
    backup: &PinnedDirectory,
    jobs: &[StageJob<'_>],
    sources: &mut CheckoutSources<'_>,
) -> io::Result<std::collections::BTreeMap<usize, PinnedFile>> {
    // No other writer can open the staged file while we hold it: the
    // postcheck relies on that to vouch for the bytes proven here.
    let create = |job: &StageJob<'_>| {
        backup.create_file_denying_writers(format!("new-{}", job.index).as_ref())
    };
    write_files(&create, &|_, file| Ok(file), jobs, sources)
}

/// The directory part of a checkout path (`""` at the root).
fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Positions of the items whose directories are `parents`, in an order that
/// takes the directories in turn, one item each: consecutive positions are
/// in different directories as long as several remain.
pub(super) fn spread_by_directory<'p>(parents: impl Iterator<Item = &'p str>) -> Vec<usize> {
    let mut groups: std::collections::BTreeMap<&str, std::collections::VecDeque<usize>> =
        std::collections::BTreeMap::new();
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

/// A freshly created file the staging writer fills.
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

/// As `stage_files`, each file exclusively created by `create`, and what
/// `finish` makes of it once its bytes are proven kept (on its writer thread).
pub(super) fn write_files<H: CreatedFile, T: Send>(
    create: &(dyn Fn(&StageJob<'_>) -> io::Result<H> + Sync),
    finish: &(dyn Fn(&StageJob<'_>, H) -> io::Result<T> + Sync),
    jobs: &[StageJob<'_>],
    sources: &mut CheckoutSources<'_>,
) -> io::Result<std::collections::BTreeMap<usize, T>> {
    let _span = crate::perf::span("stage.files");
    let stage_one = |job: &StageJob<'_>, write: &mut WriteContent<'_>| -> io::Result<T> {
        let created = crate::perf::span("stage.create");
        let mut file = create(job)?;
        drop(created);
        let _write = crate::perf::span("stage.write");
        let mut verified = VerifiedWriter::new(file.output(), job.file_id, job.length);
        write(&mut verified)?;
        verified.finish()?;
        finish(job, file)
    };
    let mut staged = std::collections::BTreeMap::new();
    let Some(shared) = sources.write_file_shared else {
        for job in jobs {
            let file = stage_one(job, &mut |output| (sources.write_file)(job.path, output))?;
            staged.insert(job.index, file);
        }
        return Ok(staged);
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let batches = batches(jobs);
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 8)
        .min(batches.len().max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let stage_batch = |batch: &[StageJob<'_>]| -> io::Result<Vec<(usize, T)>> {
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
    let order = spread_by_directory(batches.iter().map(|batch| parent_of(batch[0].path)));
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
fn batches<'j, 'a>(jobs: &'j [StageJob<'a>]) -> Vec<&'j [StageJob<'a>]> {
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

pub(super) struct VerifiedWriter<'a> {
    output: &'a mut dyn Write,
    hasher: blake3::Hasher,
    expected: &'a FileId,
    length: u64,
    written: u64,
    failed: bool,
}

impl<'a> VerifiedWriter<'a> {
    pub(super) fn new(output: &'a mut dyn Write, expected: &'a FileId, length: u64) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"layrs-file-v1\0");
        Self {
            output,
            hasher,
            expected,
            length,
            written: 0,
            failed: false,
        }
    }
    pub(super) fn finish(self) -> io::Result<()> {
        if self.failed
            || self.written != self.length
            || self.expected.as_str() != format!("blake3:{}", self.hasher.finalize().to_hex())
        {
            return Err(error(
                "staged file does not match its expected FileId/length",
            ));
        }
        Ok(())
    }
}

impl Write for VerifiedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.failed || bytes.len() as u64 > self.length.saturating_sub(self.written) {
            self.failed = true;
            return Err(error("staged file exceeds expected length"));
        }
        match self.output.write(bytes) {
            Ok(n) => {
                self.hasher.update(&bytes[..n]);
                self.written += n as u64;
                Ok(n)
            }
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.output.flush().inspect_err(|_| self.failed = true)
    }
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
    #[test]
    fn staged_writer_rejects_corruption_truncation_overrun_and_ignored_errors() {
        let id = FileId::from_bytes(b"abcd");
        for bytes in [&b"abc"[..], &b"abce"[..]] {
            let mut sink = Vec::new();
            let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
            writer.write_all(bytes).unwrap();
            assert!(writer.finish().is_err());
        }
        let mut sink = Vec::new();
        let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
        writer.write_all(b"abcd").unwrap();
        assert!(writer.write(b"e").is_err());
        assert!(
            writer.finish().is_err(),
            "ignoring the write error must not admit the file"
        );
        assert_eq!(sink, b"abcd");
        let mut sink = Vec::new();
        let mut writer = VerifiedWriter::new(&mut sink, &id, 4);
        writer.write_all(b"ab").unwrap();
        writer.write_all(b"cd").unwrap();
        writer.finish().unwrap();
    }
}
