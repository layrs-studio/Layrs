//! A fast-forward, written directly, as `git merge --ff-only` writes it: no
//! journal and no directory syncs.
//!
//! New files are staged (and their bytes proven) first. The folder is then
//! written inside the batch's own transaction, once the batch is validated
//! there with the exclusive Store held, right before its commit. Each original
//! is moved aside into the attempt folder and proven there again: one that
//! changed since the first check refuses the whole write, and every original
//! goes back, never over another entry. Once files are installed, a crash or a
//! failure leaves the folder partly at the target while the Worktree's base has
//! not moved: `status` shows those paths as changes, as after an interrupted
//! git. The same fast-forward run again finishes it: a path that is missing, or
//! already at the target, does not stop it. The originals held base content,
//! which is in the Store: the next write sweeps the attempt folder.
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
        self.install(staged)?;
        self.remove_emptied_folders();
        let (checkout, root) = (&self.checkout, self.write.root());
        staging::check_installed(&self.write.change, staged, checkout, root, &mut || Ok(()))?
            .ok_or_else(|| {
                error("checkout changed during materialization: the folder is partly updated")
            })
    }

    fn move_originals(&mut self) -> io::Result<()> {
        let change = &self.write.change;
        for (index, path) in change.paths.iter().enumerate() {
            if let Some(content) = change.prior.get(path) {
                self.move_original(path, format!("old-{index}"), content)?;
            }
        }
        leaves::clear_obstructing_directories(
            &self.checkout,
            change.old_leaves(),
            change.new_leaves(),
            &mut || Ok(()),
        )
    }

    fn move_original(
        &mut self,
        path: &'w str,
        aside: String,
        content: &CheckoutProjectionContent,
    ) -> io::Result<()> {
        self.checkout.verify_path_identity()?;
        let Some(original) = leaves::current(&self.checkout, path)? else {
            return Ok(());
        };
        if original.rename_to(&self.attempt.folder, aside.as_ref())? {
            return Err(error("an attempt folder entry already exists"));
        }
        drop(original);
        self.moved.push((aside.clone(), path));
        let file = self.attempt.folder.open_leaf(aside.as_ref())?;
        // Sealed before it is hashed and unchanged after: a write during the
        // hash changes the stamp, so a seal never vouches for bytes that were
        // not proven.
        let seal = LeafStamp::of(&file);
        let proven = matches_content(Some(&file), Some(content), &mut || Ok(()))?
            && LeafStamp::of(&file) == seal;
        match seal {
            Some(seal) if proven => self.attempt.sealed.push((aside, seal)),
            _ => {
                return Err(error(format!(
                    "{path} changed while this operation replaced it. {KEEP_THEM}"
                )));
            }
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
            self.attempt.sealed.retain(|(name, _)| name != aside);
            match self.put_back(aside, path) {
                Ok(None) => {}
                Ok(Some(name)) => beside.push(format!("{path} as {name}")),
                Err(_) => kept.push(format!("{path} as {aside}")),
            }
        }
        let mut message = failure.to_string();
        if !beside.is_empty() {
            message.push_str(&format!(
                "; originals whose path was taken are kept beside it: {}",
                beside.join(", ")
            ));
        }
        if !kept.is_empty() {
            message.push_str(&format!(
                "; originals that could not be put back are kept in {}: {}",
                self.attempt.folder.display_path().display(),
                kept.join(", ")
            ));
        }
        io::Error::new(failure.kind(), message)
    }

    /// Never over another entry: when the path was taken meanwhile, the
    /// original is kept next to it as `<name>.layrs-kept-<ms>`, the name
    /// returned.
    fn put_back(&self, aside: &str, path: &str) -> io::Result<Option<String>> {
        // Its folders are made again if they were removed as obstructions.
        let (parent, name) = self
            .checkout
            .components_to_parent_with(Path::new(path), false)?;
        parent.verify_path_identity()?;
        let original = self.attempt.folder.open_leaf(aside.as_ref())?;
        if !original.rename_to(&parent, &name)? {
            return Ok(None);
        }
        let kept = format!("{}.layrs-kept-{}", name.to_string_lossy(), now_ms()?);
        if original.rename_to(&parent, kept.as_ref())? {
            return Err(error("a kept original's name is taken"));
        }
        Ok(Some(kept))
    }

    fn install(&self, staged: &Staged<'_>) -> io::Result<()> {
        let mut folders: BTreeMap<&str, PinnedDirectory> = BTreeMap::new();
        for (path, new) in staged {
            let (directory, name) = split(path);
            if !folders.contains_key(directory) {
                // Bounded open handles.
                if folders.len() >= 64 {
                    folders.clear();
                }
                leaves::ensure_directory(&self.checkout, directory, &mut folders)?;
            }
            let folder = &folders[directory];
            folder.verify_path_identity()?;
            if new.leaf.rename_to(folder, name.as_ref())? {
                return Err(error(
                    "checkout path appeared during materialization: the folder is partly updated",
                ));
            }
        }
        Ok(())
    }

    /// Removes the folders this write emptied, as git does: each only while it
    /// is empty and no longer holds a tracked path. Best effort.
    fn remove_emptied_folders(&self) {
        let change = &self.write.change;
        let removed = change
            .old_leaves()
            .filter(|path| !change.next.contains(path));
        let folders: BTreeSet<&str> = removed
            .flat_map(|path| path.match_indices('/').map(move |(end, _)| &path[..end]))
            .collect();
        // Every folder before the one that holds it.
        for folder in folders.into_iter().rev() {
            if change.next.below(folder).next().is_some() {
                continue;
            }
            if let Ok((parent, name)) = self.checkout.existing_parent(Path::new(folder)) {
                if parent.remove_empty_child_unsynced(&name).is_ok() {
                    crate::perf::count("materialize.emptied_folders", 1);
                }
            }
        }
    }
}
