//! Attempt folders, in `metadata/repair-backups`: each try at a checkout write
//! stages its new files in a folder of its own (`new-N`) and moves there the
//! originals it replaces (`old-N`). Only a holder of the Worktree's checkout
//! lock creates or removes them.
use super::*;
use layrs_store::scm::FileAvailability;

/// One try at applying a batch to a checkout. A failed one keeps its journal
/// and its backups, so the next has another number and another folder.
pub(super) struct Attempt {
    pub number: u64,
    /// Its folder in `repair-backups`.
    pub folder: String,
    /// The folders that journals of the Worktree name.
    journaled: BTreeSet<String>,
}

impl Attempt {
    pub fn next(
        store: &NativeStoreOpen,
        worktree: &WorktreeId,
        batch: &WriteBatch,
    ) -> io::Result<Self> {
        let connection = store.connection().map_err(error)?;
        let digest = batch.request_digest().to_string();
        let earlier: u64 = connection
            .query_row(
                "SELECT count(*) FROM recovery_journals WHERE worktree_id=?1 AND batch_digest=?2",
                [worktree.as_str(), &digest],
                |row| row.get(0),
            )
            .map_err(error)?;
        let number = earlier + 1;
        Ok(Self {
            number,
            folder: format!(
                "{}{}-attempt-{number}",
                folder_prefix(worktree),
                digest.replace(':', "-")
            ),
            journaled: journaled_folders(&connection, worktree)?,
        })
    }
}

/// What the names of a Worktree's attempt folders begin with.
fn folder_prefix(worktree: &WorktreeId) -> String {
    let digest = blake3::hash(worktree.as_str().as_bytes()).to_hex();
    format!("w{}-", &digest.as_str()[..16])
}

fn journaled_folders(
    connection: &rusqlite::Connection,
    worktree: &WorktreeId,
) -> io::Result<BTreeSet<String>> {
    connection
        .prepare(
            "SELECT attempt_folder FROM recovery_journals
             WHERE worktree_id=?1 AND attempt_folder IS NOT NULL",
        )
        .and_then(|mut statement| {
            statement
                .query_map([worktree.as_str()], |row| row.get(0))?
                .collect()
        })
        .map_err(error)
}

/// The open folder of an attempt.
pub(super) struct AttemptFolder {
    pub folder: PinnedDirectory,
    pub backups: PinnedDirectory,
    name: String,
    /// The originals that `purge` may remove, each as it was when its bytes
    /// were proven.
    pub sealed: Vec<(String, LeafStamp)>,
}

impl AttemptFolder {
    /// The folder of `write`'s attempt, new and not durable yet. What an
    /// earlier write left staged without a journal is removed first, a folder
    /// of this very attempt included.
    pub fn create(write: &CheckoutWrite<'_>) -> io::Result<Self> {
        let backups = write
            .store
            .metadata
            .ensure_child_unsynced(BACKUPS.as_ref())?;
        let name = write.attempt.folder.clone();
        sweep(
            &write.store,
            &backups,
            write.worktree.id(),
            &write.attempt.journaled,
        );
        let folder = backups
            .create_new_child_unsynced(name.as_ref())
            .map_err(|failure| match failure.kind() {
                io::ErrorKind::AlreadyExists => error(format!(
                    "{} holds originals that an earlier attempt could not put back: move them first",
                    backups.display_path().join(&name).display()
                )),
                _ => failure,
            })?;
        folder.verify_path_identity()?;
        Ok(Self {
            folder,
            backups,
            name,
            sealed: Vec::new(),
        })
    }

    /// Whether the original just moved here as `name` holds `content`; it is
    /// then sealed for `purge`. An editor that had it open can still write to
    /// it: stamped before it is read, and the same after, a seal never vouches
    /// for bytes that were not proven. A file whose stamp tells nothing gets no
    /// seal: it is kept.
    pub fn seal(
        &mut self,
        name: String,
        content: &CheckoutProjectionContent,
        progress: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<bool> {
        let original = self.folder.open_leaf(name.as_ref())?;
        let stamp = LeafStamp::of(&original);
        let proven = matches_content(Some(&original), Some(content), progress)?
            && LeafStamp::of(&original) == stamp;
        if proven {
            self.sealed.extend(stamp.map(|stamp| (name, stamp)));
        }
        Ok(proven)
    }

    /// Ends an attempt that has no journal. Best effort: what stays is swept by
    /// the Worktree's next write or recovery.
    pub fn discard(self) {
        drop(self.folder);
        discard(&self.backups, self.name.as_ref());
    }

    /// Removes the originals of a finished write, then their folder when only
    /// staged files are left there. The Store holds their content, proven
    /// before they moved: keeping them would double the disk use of every
    /// replaced file. Each is checked to be still the sealed one, untouched
    /// since; any other entry stays, and so does the folder. Best effort: a
    /// backup left behind is never read again. `durable` for a folder that a
    /// journal names: no sweep will come for it.
    pub fn purge(self, durable: bool) {
        for (name, seal) in &self.sealed {
            let _ = unlink_untouched(&self.folder, name.as_ref(), seal);
        }
        drop(self.folder);
        discard(&self.backups, self.name.as_ref());
        if durable {
            let _ = self.backups.sync();
        }
    }
}

/// Removes the original `name` if it is still the one stamped `seal`.
fn unlink_untouched(
    folder: &PinnedDirectory,
    name: &std::ffi::OsStr,
    seal: &LeafStamp,
) -> io::Result<()> {
    // On Windows the check holds the file against writers: an open that refuses
    // any existing write handle fails while another process still holds one, and
    // the original is then kept.
    #[cfg(windows)]
    let checked = folder.open_immutable_file(name).map(PinnedLeaf::File)?;
    #[cfg(not(windows))]
    let checked = folder.open_leaf(name)?;
    let untouched = LeafStamp::of(&checked).as_ref() == Some(seal);
    drop(checked);
    if untouched {
        folder.unlink_file(name)?;
    }
    Ok(())
}

/// Removes an attempt folder that holds only staged files. Any other entry may
/// be an original: the folder is then left as it is.
fn discard(backups: &PinnedDirectory, name: &std::ffi::OsStr) {
    let staged = |folder: &PinnedDirectory| -> Option<Vec<std::ffi::OsString>> {
        fs::read_dir(folder.display_path())
            .ok()?
            .map(|entry| {
                let name = entry.ok()?.file_name();
                name.to_str()?.starts_with("new-").then_some(name)
            })
            .collect()
    };
    let Ok(folder) = backups.open_child(name) else {
        return;
    };
    let Some(staged) = staged(&folder) else {
        return;
    };
    for file in staged {
        let _ = folder.unlink_file(&file);
    }
    drop(folder);
    let _ = backups.remove_empty_child_unsynced(name);
}

/// Best effort: removes the Worktree's attempt folders that no journal names,
/// left by a process stopped between staging and its journal, or during a
/// direct write.
fn sweep(
    store: &BoundStore<'_>,
    backups: &PinnedDirectory,
    worktree: &WorktreeId,
    journaled: &BTreeSet<String>,
) {
    let prefix = folder_prefix(worktree);
    let Ok(entries) = fs::read_dir(backups.display_path()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let unjournaled = name
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix) && !journaled.contains(name));
        if unjournaled {
            crate::perf::count("materialize.swept_attempt", 1);
            let _ = remove_stored_originals(store, backups, &name);
            discard(backups, &name);
        }
    }
}

/// Removes the originals of an attempt folder whose content the Store holds,
/// read whole there: a damaged File leaves the original as its only copy. An
/// edit made between the check of a direct write and its move is in no Step. It
/// stays, and so does the folder.
fn remove_stored_originals(
    store: &BoundStore<'_>,
    backups: &PinnedDirectory,
    attempt: &std::ffi::OsStr,
) -> io::Result<()> {
    let folder = backups.open_child(attempt)?;
    let mut originals = Vec::new();
    for entry in fs::read_dir(folder.display_path())? {
        let name = entry?.file_name();
        if name.to_str().is_some_and(|name| name.starts_with("old-")) {
            originals.push(name);
        }
    }
    if originals.is_empty() {
        return Ok(());
    }
    let session = store.open()?;
    let reader = NativeScmReader::new(&session).map_err(error)?;
    for name in originals {
        let leaf = folder.open_leaf(&name)?;
        let (Some(file), Some(seal)) = (leaf.regular_file(), LeafStamp::of(&leaf)) else {
            continue;
        };
        let content = leaves::read_file_id(file.file(), &mut || Ok(()))?;
        let held = reader.file_availability(&content);
        drop(leaf);
        if matches!(held, Ok(FileAvailability::Present(_))) {
            unlink_untouched(&folder, &name, &seal)?;
        }
    }
    Ok(())
}

/// `sweep` without a write: its next one may never come.
pub(super) fn sweep_worktree(store: &BoundStore<'_>, worktree: &WorktreeId) {
    let journaled = store
        .open()
        .ok()
        .and_then(|store| journaled_folders(&*store.connection().ok()?, worktree).ok());
    let backups = store.metadata.open_child(BACKUPS.as_ref());
    if let (Some(journaled), Ok(backups)) = (journaled, backups) {
        sweep(store, &backups, worktree, &journaled);
    }
}

/// Best effort, for a retired Worktree (`room drop`): removes the attempt
/// folders that no journal names. Skipped while another process holds the
/// Worktree's checkout lock.
pub fn sweep_retired_attempts(target: &CheckoutTarget<'_>) -> io::Result<()> {
    // Staging only runs under this lock: a Worktree that never took it has no
    // attempt folder, and its lock file is not created now.
    let lock = target.store_root.join("metadata");
    if !lock.join(checkout_lock_name(target.worktree_id)).is_file() {
        return Ok(());
    }
    let store = BoundStore::pin(target)?;
    let _checkout_lock = lock_checkout(&store.open()?, target.worktree_id)?;
    sweep_worktree(&store, target.worktree_id);
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;
    use std::time::{Duration, UNIX_EPOCH};

    /// An editor that had the original open writes, during the proof, to a block
    /// that was already read: the only copy of that edit is never sealed.
    #[test]
    fn an_original_written_to_while_it_is_proven_gets_no_seal() {
        let root = std::env::temp_dir().join(format!(
            "layrs-seal-{}-{}",
            std::process::id(),
            UNIX_EPOCH.elapsed().unwrap().as_nanos()
        ));
        fs::create_dir_all(root.join("attempt")).unwrap();
        let bytes = vec![7; 200 * 1024];
        fs::write(root.join("attempt/old-0"), &bytes).unwrap();
        let editor = fs::File::options()
            .write(true)
            .open(root.join("attempt/old-0"))
            .unwrap();
        editor
            .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
            .unwrap();
        let backups = PinnedDirectory::open(&root).unwrap();
        let mut attempt = AttemptFolder {
            folder: backups.open_child("attempt".as_ref()).unwrap(),
            backups,
            name: "attempt".into(),
            sealed: Vec::new(),
        };
        let content = CheckoutProjectionContent::File {
            file_id: FileId::from_bytes(&bytes),
            byte_length: bytes.len() as u64,
            executable: false,
        };
        let mut reads = 0;
        let proven = attempt.seal("old-0".into(), &content, &mut || {
            reads += 1;
            if reads == 3 {
                editor.write_all_at(b"edit", 0)?;
            }
            Ok(())
        });
        assert!(!proven.unwrap());
        attempt.purge(false);
        assert!(
            fs::read(root.join("attempt/old-0"))
                .unwrap()
                .starts_with(b"edit")
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
