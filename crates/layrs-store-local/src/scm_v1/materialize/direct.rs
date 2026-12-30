//! A fast-forward, written directly, as `git merge --ff-only` writes it: no
//! journal and no directory syncs.
//!
//! New files are staged (and their bytes proven) first. The folder is then
//! written inside the batch's own transaction, once the batch is validated
//! there with the exclusive Store held, right before its commit. Each original
//! is moved aside into the attempt folder and proven there again: one that
//! changed since the first check refuses the whole write, and every original
//! goes back, never over another entry. Once files are installed, a failure or
//! a crash leaves the folder partly at the target while the Worktree's base has
//! not moved: `status` shows those paths as changes, as after an interrupted
//! git. Each original that nothing replaced goes back, after a crash when the
//! folder is next written or captured; the same fast-forward run again leaves
//! out the paths already at the target, and so finishes it.
use super::attempt::AttemptFolder;
use super::indexing::{PreparedIndex, Proven};
use super::staging::Staged;
use super::*;
use layrs_store::scm::StoreError;
use std::sync::mpsc::sync_channel;

pub(super) fn apply(
    write: &CheckoutWrite<'_>,
    step: &StepId,
    sources: &mut CheckoutSources<'_>,
) -> io::Result<ApplyBatchOutcome> {
    let _span = crate::perf::span("materialize.direct");
    crate::perf::count("materialize.direct_paths", write.change.paths.len() as u64);
    let mut attempt = AttemptFolder::create(write)?;
    let (proven, written) = sync_channel::<Proven>(1);
    let (store_root, worktree, change) = (write.store.root, write.worktree.id(), &write.change);
    let outcome = std::thread::scope(|scope| {
        // The change index is made ready while the files are staged and the
        // batch validated, then recorded while the batch commits. Nothing
        // arrives when the folder was not written.
        scope.spawn(move || {
            if let Some(index) = PreparedIndex::load(store_root, worktree, change) {
                if let Ok(proven) = written.recv() {
                    index.record(proven, Some(step));
                }
            }
        });
        let proven = proven;
        let staged = staging::stage_all(&attempt.folder, change, sources);
        sources.end_staging();
        let staged = staged?;
        let mut folder = DirectWrite {
            write,
            checkout: write.open_checkout()?,
            attempt: &mut attempt,
            moved: Vec::new(),
        };
        let mut failure = None;
        let outcome = write
            .store
            .repository()
            .apply_batch_with_chunks_before_commit(
                write.batch,
                sources.chunks,
                &mut sources.read_chunk,
                || match folder.files(&staged) {
                    Ok(files) => {
                        let _ = proven.send(files);
                        Ok(())
                    }
                    Err(error) => {
                        let message = error.to_string();
                        failure = Some(error);
                        Err(StoreError::Backend { message })
                    }
                },
            );
        // The folder's own failure is reported as itself, not as the Store's.
        if let Some(failure) = failure {
            return Err(failure);
        }
        drop(staging::close_in_background(staged));
        outcome.map_err(io::Error::other)
    });
    attempt.purge(false);
    outcome
}

struct DirectWrite<'w> {
    write: &'w CheckoutWrite<'w>,
    checkout: PinnedDirectory,
    attempt: &'w mut AttemptFolder,
    /// The originals moved aside: their name there, and their path.
    moved: Vec<(String, &'w str)>,
}

impl<'w> DirectWrite<'w> {
    /// Replaces the files and returns what the new ones prove.
    fn files(&mut self, staged: &Staged<'_>) -> io::Result<Proven> {
        let _span = crate::perf::span("materialize.direct_write");
        if let Err(failure) = self.move_originals() {
            return Err(self.put_originals_back(failure));
        }
        self.install(staged)
            .and_then(|()| self.check_installed(staged))
            .map_err(|failure| {
                for (aside, path) in self.moved.iter().rev() {
                    let folder = &self.attempt.folder;
                    // Where a new file is, the original stays replaced.
                    if attempt::put_back(folder, aside, &self.checkout, path).is_err() {
                        self.attempt.keep(aside);
                    }
                }
                let message = format!(
                    "{failure}. The folder may be partly updated: run the operation again to finish it"
                );
                io::Error::new(failure.kind(), message)
            })
    }

    fn check_installed(&self, staged: &Staged<'_>) -> io::Result<Proven> {
        let (checkout, root) = (&self.checkout, self.write.root());
        staging::check_installed(&self.write.change, staged, checkout, root, &mut || Ok(()))?
            .ok_or_else(|| error("The checkout changed while this operation wrote it"))
    }

    fn move_originals(&mut self) -> io::Result<()> {
        let change = &self.write.change;
        for path in &change.paths {
            if let Some(content) = change.prior.get(path) {
                self.move_original(path, content)?;
            }
        }
        leaves::clear_obstructing_directories(
            &self.checkout,
            change.old_leaves(),
            change.new_leaves(),
            &mut || Ok(()),
        )?;
        // As git does.
        let left = left_folders(change.removed_leaves(), &change.next);
        leaves::remove_empty_folders(&self.checkout, left);
        Ok(())
    }

    fn move_original(
        &mut self,
        path: &'w str,
        content: &CheckoutProjectionContent,
    ) -> io::Result<()> {
        let changed = || {
            error(format!(
                "{path} changed while this operation replaced it. {KEEP_THEM}"
            ))
        };
        self.checkout.verify_path_identity()?;
        let Some(original) = leaves::current(&self.checkout, path)? else {
            // Somebody else removed it, which is all this write may have to do.
            return match self.write.change.after_at(path) {
                None => Ok(()),
                Some(_) => Err(changed()),
            };
        };
        let aside = attempt::original_name(path, content);
        if original.rename_to(&self.attempt.folder, aside.as_ref())? {
            return Err(error("an attempt folder entry already exists"));
        }
        drop(original);
        self.moved.push((aside.clone(), path));
        if !self.attempt.seal(aside, content, &mut || Ok(()))? {
            return Err(changed());
        }
        Ok(())
    }

    /// Nothing is installed yet: every original goes back, so that the refusal
    /// `failure` leaves the folder as it was. The error returned names each
    /// original that is not back at its own path; one that could not go back at
    /// all stays in the attempt folder.
    fn put_originals_back(&mut self, failure: io::Error) -> io::Error {
        let mut beside = Vec::new();
        let mut kept = Vec::new();
        for (aside, path) in self.moved.iter().rev() {
            match self.put_back(aside, path) {
                Ok(None) => {}
                Ok(Some(name)) => beside.push(format!("{path} as {name}")),
                Err(_) => kept.push((path, aside)),
            }
        }
        for (_, aside) in &kept {
            self.attempt.keep(aside);
        }
        let mut message = failure.to_string();
        if !beside.is_empty() {
            message.push_str(&format!(
                "; originals whose path was taken are kept beside it: {}",
                beside.join(", ")
            ));
        }
        if !kept.is_empty() {
            let kept: Vec<_> = kept
                .iter()
                .map(|(path, aside)| format!("{path} as {aside}"))
                .collect();
            message.push_str(&format!(
                "; originals that could not be put back are kept in {}: {}",
                self.attempt.folder.display_path().display(),
                kept.join(", ")
            ));
        }
        io::Error::new(failure.kind(), message)
    }

    /// Never over another entry: when the path was taken meanwhile, the
    /// original is kept next to it as `<path>.layrs-kept-<ms>`, the name
    /// returned.
    fn put_back(&self, aside: &str, path: &str) -> io::Result<Option<String>> {
        let back = |to: &str| attempt::put_back(&self.attempt.folder, aside, &self.checkout, to);
        if back(path)? {
            return Ok(None);
        }
        let kept = format!("{path}.layrs-kept-{}", now_ms()?);
        if !back(&kept)? {
            return Err(error("a kept original's name is taken"));
        }
        Ok(Some(kept))
    }

    fn install(&self, staged: &Staged<'_>) -> io::Result<()> {
        let mut folders: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
        for (path, new) in staged {
            let (directory, name) = split(path);
            let folder =
                leaves::pin_directory(&self.checkout, directory, &mut folders, |_| Ok(()))?;
            if new.leaf.rename_to(folder, name.as_ref())? {
                return Err(error(format!(
                    "{path} appeared while this operation wrote it: move it elsewhere"
                )));
            }
        }
        Ok(())
    }
}
