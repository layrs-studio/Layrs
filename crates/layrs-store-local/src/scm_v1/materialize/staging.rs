//! New files, written and proven in the attempt folder before any checkout
//! path moves, then vouched for once installed.
//!
//! A checkout's files are a projection of content that is durable in the Store
//! (or, for a received graph, made durable before the commit): as in git, their
//! bytes are never flushed. A crash may lose them; recovery then recognises the
//! file by the stamp its journal holds.
use super::change_index::{IndexEntry, StatKey};
use super::indexing::Proven;
use super::sources::{file_jobs, write_files};
use super::*;

/// The new leaves of a write, by path, as `new-N` in the attempt folder.
pub(super) type Staged<'a> = BTreeMap<&'a str, StagedLeaf>;

/// A new leaf, still open through the handle that wrote it. No other writer can
/// open its file meanwhile.
pub(super) struct StagedLeaf {
    pub leaf: PinnedLeaf,
    /// The leaf right after its bytes were proven.
    pub written: LeafStamp,
}

pub(super) fn stage_all<'a>(
    folder: &PinnedDirectory,
    change: &Change<'a>,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<Staged<'a>> {
    let _span = crate::perf::span("materialize.stage");
    // Each staged file stays open until the commit.
    crate::secure_fs::raise_open_file_limit();
    let staged_name = |index: usize| format!("new-{index}");
    let mut files = write_files(
        &|job| folder.create_file_denying_writers(staged_name(job.index).as_ref()),
        &|job, file| {
            set_executable(file.file(), job.executable)?;
            Ok(file)
        },
        &file_jobs(change),
        sources,
    )?;
    let mut staged = Staged::new();
    for (index, path) in change.paths.iter().enumerate() {
        let leaf = match change.next.get(path) {
            Some(CheckoutProjectionContent::File { .. }) => {
                let file = files.remove(&index);
                PinnedLeaf::File(file.ok_or_else(|| error("staged file is missing"))?)
            }
            Some(CheckoutProjectionContent::Symlink { target }) => {
                folder.create_symlink(staged_name(index).as_ref(), target)?
            }
            None => continue,
        };
        let written =
            LeafStamp::of(&leaf).ok_or_else(|| error("staged file has no usable metadata"))?;
        staged.insert(*path, StagedLeaf { leaf, written });
    }
    Ok(staged)
}

/// Checks every changed path once the new leaves are installed: each holds its
/// new content, each removed one is absent. Returns what the change index may
/// learn; none when a path differs.
pub(super) fn check_installed(
    change: &Change<'_>,
    staged: &Staged<'_>,
    checkout: &PinnedDirectory,
    root: &Path,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<Option<Proven>> {
    let _span = crate::perf::span("materialize.postcheck");
    let proven_at = change_index::now();
    let mut proven = Proven::new();
    checkout.verify_path_identity()?;
    for path in &change.paths {
        progress()?;
        let content = change.next.get(path);
        let vouched = staged.get(path).zip(content).and_then(|(staged, content)| {
            let at = path
                .split('/')
                .fold(root.to_path_buf(), |full, part| full.join(part));
            staged.vouch(content, &at, proven_at)
        });
        if let Some(entry) = vouched {
            proven.push(((*path).to_owned(), entry));
            continue;
        }
        let current = leaves::current(checkout, path)?;
        if !leaves::matches_content(current.as_ref(), content, progress)? {
            return Ok(None);
        }
    }
    checkout.verify_path_identity()?;
    Ok(Some(proven))
}

impl StagedLeaf {
    /// The file installed at `at`, when the very handle that wrote its proven
    /// bytes says it is there and that nothing wrote to it since. Reading it
    /// again by its path is slow where an antivirus scans each new file at its
    /// first open.
    fn vouch(
        &self,
        content: &CheckoutProjectionContent,
        at: &Path,
        proven_at: i64,
    ) -> Option<IndexEntry> {
        let CheckoutProjectionContent::File {
            file_id,
            byte_length,
            executable,
        } = content
        else {
            return None;
        };
        let untouched = self.written.modified.is_some()
            && self.written.length == *byte_length
            && LeafStamp::of(&self.leaf).as_ref() == Some(&self.written);
        let file = self.leaf.regular_file()?;
        if !untouched || !file.is_at(at) {
            return None;
        }
        Some(IndexEntry {
            file_id: file_id.clone(),
            length: *byte_length,
            executable: *executable,
            stat: StatKey::of(&file.file().metadata().ok()?)?,
            verified_at: proven_at,
            native: None,
        })
    }
}

/// Closes the staged files on a few threads, joined when the guard drops:
/// closing a file just written is where an antivirus scans it.
pub(super) fn close_in_background(staged: Staged<'_>) -> Closing {
    let mut leaves: Vec<PinnedLeaf> = staged.into_values().map(|staged| staged.leaf).collect();
    let share = leaves.len().div_ceil(crate::parallelism().min(8)).max(1);
    let mut workers = Vec::new();
    while !leaves.is_empty() {
        let part = leaves.split_off(leaves.len().saturating_sub(share));
        // A thread that cannot start drops its closure, and closes them here.
        workers.extend(std::thread::Builder::new().spawn(move || drop(part)));
    }
    Closing(workers)
}

pub(super) struct Closing(Vec<std::thread::JoinHandle<()>>);

impl Drop for Closing {
    fn drop(&mut self) {
        let _span = crate::perf::span("materialize.close_staged");
        for worker in self.0.drain(..) {
            let _ = worker.join();
        }
    }
}
