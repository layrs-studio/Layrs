//! Attempt folders, in `metadata/repair-backups`: each try at a checkout write
//! stages its new files in a folder of its own (`new-N`) and moves there the
//! originals it replaces (`old-…`). Only a holder of the Worktree's checkout
//! lock creates or removes them. A folder that no journal names is what a write
//! left that stopped before its journal, or a direct write part way.
use super::*;
use layrs_core::scm::Symlink;
use layrs_store::scm::FileAvailability;
use std::ffi::{OsStr, OsString};

/// One try at applying a batch to a checkout. A failed one keeps its journal
/// and its backups, so the next has another number and another folder.
pub(super) struct Attempt {
    pub number: u64,
    /// Its folder in `repair-backups`.
    pub folder: String,
    /// The folders of the Worktree's earlier attempts that no journal names.
    left: Vec<OsString>,
}

impl Attempt {
    pub fn next(
        store: &BoundStore<'_>,
        session: &NativeStoreOpen,
        worktree: &WorktreeId,
        batch: &WriteBatch,
    ) -> io::Result<Self> {
        let digest = batch.request_digest().to_string();
        let earlier: u64 = session
            .connection()
            .map_err(error)?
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
            left: unjournaled(session, &backups(store)?, worktree)?,
        })
    }
}

fn backups(store: &BoundStore<'_>) -> io::Result<PinnedDirectory> {
    store.metadata.ensure_child_unsynced(BACKUPS.as_ref())
}

/// What the names of a Worktree's attempt folders begin with.
fn folder_prefix(worktree: &WorktreeId) -> String {
    let digest = blake3::hash(worktree.as_str().as_bytes()).to_hex();
    format!("w{}-", &digest.as_str()[..16])
}

/// The names of the Worktree's attempt folders that no journal names. They stay
/// so for as long as the caller holds its checkout lock.
fn unjournaled(
    session: &NativeStoreOpen,
    backups: &PinnedDirectory,
    worktree: &WorktreeId,
) -> io::Result<Vec<OsString>> {
    let prefix = folder_prefix(worktree);
    let mut left = Vec::new();
    for entry in fs::read_dir(backups.display_path())? {
        let name = entry?.file_name();
        let Some(folder) = name.to_str().filter(|name| name.starts_with(&prefix)) else {
            continue;
        };
        let journaled: bool = session
            .connection()
            .map_err(error)?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM recovery_journals
                 WHERE worktree_id=?1 AND attempt_folder=?2)",
                [worktree.as_str(), folder],
                |row| row.get(0),
            )
            .map_err(error)?;
        if !journaled {
            left.push(name);
        }
    }
    Ok(left)
}

/// The open folder of an attempt.
pub(super) struct AttemptFolder {
    pub folder: PinnedDirectory,
    pub backups: PinnedDirectory,
    name: String,
    /// The originals that `purge` may remove, each as it was when its bytes
    /// were proven.
    sealed: Vec<(String, LeafStamp)>,
}

impl AttemptFolder {
    /// The folder of `write`'s attempt, new and not durable yet. What earlier
    /// writes left without a journal is swept first, a folder of this very
    /// attempt included.
    pub fn create(write: &CheckoutWrite<'_>) -> io::Result<Self> {
        let backups = backups(&write.store)?;
        let name = write.attempt.folder.clone();
        for left in &write.attempt.left {
            sweep(&write.store, &backups, left);
        }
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

    /// `purge` leaves the original `name`, for the Worktree's next write to put
    /// it back.
    pub fn keep(&mut self, name: &str) {
        self.sealed.retain(|(sealed, _)| sealed != name);
    }

    /// Ends a failed attempt that has no journal. Best effort: what stays, an
    /// original that did not go back included, is for the Worktree's next write.
    pub fn discard(self) {
        drop(self.folder);
        discard(&self.backups, self.name.as_ref());
    }

    /// Removes the originals that a write replaced, then their folder when only
    /// staged files are left there. The Store holds their content, proven
    /// before they moved: keeping them would double the disk use of every
    /// replaced file. Each is checked to be still the sealed one, untouched
    /// since; any other entry stays, and so does the folder. Best effort.
    /// `durable` for a folder that a journal names: no sweep will come for it.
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
fn unlink_untouched(folder: &PinnedDirectory, name: &OsStr, seal: &LeafStamp) -> io::Result<()> {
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
fn discard(backups: &PinnedDirectory, name: &OsStr) {
    let staged = |folder: &PinnedDirectory| -> Option<Vec<OsString>> {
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

/// What the name of an original adds when its tracked content is executable.
const EXECUTABLE: &str = "-x";

/// The name in its attempt folder of the original that a direct write moves
/// from `path`, where `content` is tracked. No journal says what the folder
/// holds: the next write finds each original by this name, and a sweep reads
/// there the mode it must have.
pub(super) fn original_name(path: &str, content: &CheckoutProjectionContent) -> String {
    let (id, mode) = match content {
        CheckoutProjectionContent::File {
            file_id,
            executable,
            ..
        } => (
            file_id.to_string(),
            if *executable { EXECUTABLE } else { "" },
        ),
        CheckoutProjectionContent::Symlink { target } => (target.clone(), ""),
    };
    let digest = blake3::hash(format!("{path}\0{id}").as_bytes()).to_hex();
    format!("old-{}{mode}", &digest.as_str()[..32])
}

/// The originals in an attempt folder.
fn originals(folder: &PinnedDirectory) -> io::Result<BTreeSet<String>> {
    let mut originals = BTreeSet::new();
    for entry in fs::read_dir(folder.display_path())? {
        if let Ok(name) = entry?.file_name().into_string() {
            if name.starts_with("old-") {
                originals.insert(name);
            }
        }
    }
    Ok(originals)
}

/// The attempt folders among `left` that hold originals: those of the direct
/// writes that were stopped part way.
fn stopped(
    backups: &PinnedDirectory,
    left: &[OsString],
) -> io::Result<Vec<(PinnedDirectory, BTreeSet<String>)>> {
    let mut stopped = Vec::new();
    for name in left {
        let folder = backups.open_child(name)?;
        let originals = originals(&folder)?;
        if !originals.is_empty() {
            stopped.push((folder, originals));
        }
    }
    Ok(stopped)
}

/// Undoes the moves of a direct write that was stopped part way: each file that
/// is still tracked as in `before` goes back to its path, unless something is
/// there now. A tracked file that is missing after that was removed by somebody
/// else, and an edit that the stopped write had moved is seen as one.
pub(super) fn put_stopped_originals_back(
    write: &CheckoutWrite<'_>,
    checkout: &PinnedDirectory,
) -> io::Result<()> {
    let stopped = stopped(&backups(&write.store)?, &write.attempt.left)?;
    put_originals_back(&stopped, write.change.before, checkout)
}

fn put_originals_back(
    stopped: &[(PinnedDirectory, BTreeSet<String>)],
    before: &[CheckoutProjectionEntry],
    checkout: &PinnedDirectory,
) -> io::Result<()> {
    for (folder, originals) in stopped {
        for CheckoutProjectionEntry { path, content } in before {
            let original = original_name(path, content);
            if originals.contains(&original) {
                put_back(folder, &original, checkout, path)?;
            }
        }
    }
    Ok(())
}

/// Before a folder is captured: the originals of a direct write that was
/// stopped part way go back, which would else be recorded as removed. `before`
/// reads the projection of the Worktree's base. While another process writes
/// the folder, there is nothing to undo.
pub fn undo_stopped_moves<E: From<io::Error>>(
    target: &CheckoutTarget<'_>,
    session: &NativeStoreOpen,
    before: impl FnOnce() -> Result<Vec<CheckoutProjectionEntry>, E>,
) -> Result<(), E> {
    let store = BoundStore::pin(target)?;
    let backups = backups(&store)?;
    if unjournaled(session, &backups, target.worktree_id)?.is_empty() {
        return Ok(());
    }
    let _checkout_lock = match lock_checkout(session, target.worktree_id) {
        Err(failure) if failure.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            return Ok(());
        }
        lock => lock?,
    };
    // Listed again: the write that had just left a folder may have ended.
    let left = unjournaled(session, &backups, target.worktree_id)?;
    let stopped = stopped(&backups, &left)?;
    if stopped.is_empty() {
        return Ok(());
    }
    let worktree = NativeScmReader::new(session)
        .and_then(|reader| reader.get_worktree(target.worktree_id))
        .map_err(error)?
        .ok_or_else(|| error("missing Worktree"))?;
    let checkout = open_checkout(worktree.checkout_root(), worktree.filesystem_identity())?;
    put_originals_back(&stopped, &before()?, &checkout)?;
    drop(stopped);
    for name in &left {
        sweep(&store, &backups, name);
    }
    Ok(())
}

/// Moves the original `name` to `path`, whose folders are made again if they
/// are gone. False, and nothing moved, when something else is there.
pub(super) fn put_back(
    folder: &PinnedDirectory,
    name: &str,
    checkout: &PinnedDirectory,
    path: &str,
) -> io::Result<bool> {
    let (parent, leaf) = match checkout.components_to_parent_with(Path::new(path), false) {
        Err(failure) if failure.kind() == io::ErrorKind::NotADirectory => return Ok(false),
        parent => parent?,
    };
    parent.verify_path_identity()?;
    let taken = folder.open_leaf(name.as_ref())?.rename_to(&parent, &leaf)?;
    Ok(!taken)
}

/// Best effort: removes from an attempt folder that no journal names all that
/// the Store holds, and the folder once it is empty.
fn sweep(store: &BoundStore<'_>, backups: &PinnedDirectory, name: &OsStr) {
    crate::perf::count("materialize.swept_attempt", 1);
    let _ = remove_stored_originals(store, backups, name);
    discard(backups, name);
}

/// Removes the originals whose content the Store holds, read whole there: a
/// damaged File leaves the original as its only copy. What was edited between
/// the check of a direct write and its move, its bytes or its mode, is in no
/// Step. It stays, and so does the folder.
fn remove_stored_originals(
    store: &BoundStore<'_>,
    backups: &PinnedDirectory,
    attempt: &OsStr,
) -> io::Result<()> {
    let folder = backups.open_child(attempt)?;
    let originals = originals(&folder)?;
    if originals.is_empty() {
        return Ok(());
    }
    let session = store.open()?;
    let reader = NativeScmReader::new(&session).map_err(error)?;
    for name in originals {
        let leaf = folder.open_leaf(name.as_ref())?;
        let Some(seal) = LeafStamp::of(&leaf) else {
            continue;
        };
        let held = if let Some(target) = leaf.link_target()? {
            let link = Symlink::new(target).map_err(error)?;
            matches!(reader.get_symlink(link.id()), Ok(Some(_)))
        } else {
            let file = leaf
                .regular_file()
                .ok_or_else(|| error("unsupported original"))?;
            let content = leaves::read_file_id(file.file(), &mut || Ok(()))?;
            leaves::has_mode(&file.file().metadata()?, name.ends_with(EXECUTABLE))
                && matches!(
                    reader.file_availability(&content),
                    Ok(FileAvailability::Present(_))
                )
        };
        drop(leaf);
        if held {
            unlink_untouched(&folder, name.as_ref(), &seal)?;
        }
    }
    Ok(())
}

/// Best effort: removes the files that writes without a journal left staged.
/// The originals of a direct write stay: they go back when the folder is next
/// written or captured.
pub(super) fn discard_staged(store: &BoundStore<'_>, worktree: &WorktreeId) -> io::Result<()> {
    let backups = backups(store)?;
    for name in unjournaled(&store.open()?, &backups, worktree)? {
        discard(&backups, &name);
    }
    Ok(())
}

/// Best effort, for a retired Worktree (`room drop`), which no write follows:
/// sweeps the attempt folders that no journal names. Skipped while another
/// process holds the Worktree's checkout lock.
pub fn sweep_retired_attempts(target: &CheckoutTarget<'_>) -> io::Result<()> {
    // Staging only runs under this lock: a Worktree that never took it has no
    // attempt folder, and its lock file is not created now.
    let lock = target.store_root.join("metadata");
    if !lock.join(checkout_lock_name(target.worktree_id)).is_file() {
        return Ok(());
    }
    let store = BoundStore::pin(target)?;
    let session = store.open()?;
    let _checkout_lock = lock_checkout(&session, target.worktree_id)?;
    let backups = backups(&store)?;
    for name in unjournaled(&session, &backups, target.worktree_id)? {
        sweep(&store, &backups, &name);
    }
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
