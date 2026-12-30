//! Files and symlinks of a checkout, each reached through its pinned parent.
use super::*;

/// `opened`, or none where nothing is: no such entry, or a parent that is
/// missing or no directory.
fn if_present<T>(opened: io::Result<T>) -> io::Result<Option<T>> {
    match opened {
        Ok(found) => Ok(Some(found)),
        Err(failure)
            if matches!(
                failure.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(failure) => Err(failure),
    }
}

/// The leaf at `path`; a directory there is no leaf.
pub(super) fn current(checkout: &PinnedDirectory, path: &str) -> io::Result<Option<PinnedLeaf>> {
    let Some((parent, name)) = if_present(checkout.existing_parent(Path::new(path)))? else {
        return Ok(None);
    };
    if_present(parent.open_leaf(&name)).or_else(|failure| {
        parent
            .open_child_for_traversal(&name)
            .map(|_| None)
            .map_err(|_| failure)
    })
}

/// Whether both paths open the same file.
pub(super) fn same_file(checkout: &PinnedDirectory, left: &str, right: &str) -> io::Result<bool> {
    let identity = |path| {
        let leaf = current(checkout, path)?;
        io::Result::Ok(leaf.map(|leaf| leaf.identity_token()))
    };
    let left = identity(left)?;
    Ok(left.is_some() && left == identity(right)?)
}

/// Whether `leaf` holds exactly `expected` (nothing, when none).
pub(super) fn matches_content(
    leaf: Option<&PinnedLeaf>,
    expected: Option<&CheckoutProjectionContent>,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<bool> {
    let (leaf, expected) = match (leaf, expected) {
        (Some(leaf), Some(expected)) => (leaf, expected),
        (leaf, expected) => return Ok(leaf.is_none() && expected.is_none()),
    };
    let link = leaf.link_target()?;
    let (file_id, byte_length, executable) = match expected {
        CheckoutProjectionContent::Symlink { target } => return Ok(link.as_ref() == Some(target)),
        CheckoutProjectionContent::File { .. } if link.is_some() => return Ok(false),
        CheckoutProjectionContent::File {
            file_id,
            byte_length,
            executable,
        } => (file_id, *byte_length, *executable),
    };
    let source = leaf
        .regular_file()
        .ok_or_else(|| error("unsupported checkout leaf"))?
        .file();
    let metadata = source.metadata()?;
    if metadata.len() != byte_length || !has_mode(&metadata, executable) {
        return Ok(false);
    }
    Ok(&read_file_id(source, progress)? == file_id)
}

/// Read without loading the file into memory.
pub(super) fn read_file_id(
    mut source: &fs::File,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<FileId> {
    source.seek(SeekFrom::Start(0))?;
    let mut hash = FileIdHasher::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        progress()?;
        let read = source.read(&mut buffer)?;
        if read == 0 {
            return Ok(hash.finish());
        }
        hash.update(&buffer[..read]);
    }
}

impl LeafStamp {
    /// None when it could not tell a later write to the file.
    pub(super) fn of(leaf: &PinnedLeaf) -> Option<Self> {
        let Some(file) = leaf.regular_file() else {
            // A symlink never changes in place: its identity and the length of
            // its target say which it is.
            return Some(Self {
                identity: leaf.identity_token(),
                length: leaf.link_target().ok()??.len() as u64,
                modified: None,
            });
        };
        let metadata = file.file().metadata().ok()?;
        Some(Self {
            identity: file.identity_token(),
            length: metadata.len(),
            modified: Some(modified_nanos(&metadata)?),
        })
    }
}

fn modified_nanos(metadata: &fs::Metadata) -> Option<u64> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_nanos()).ok()
}

/// Whether the file is executable exactly as asked, where that can be told.
#[cfg(unix)]
pub(super) fn has_mode(metadata: &fs::Metadata, executable: bool) -> bool {
    use std::os::unix::fs::PermissionsExt;
    executable == (metadata.permissions().mode() & 0o111 != 0)
}
#[cfg(not(unix))]
pub(super) fn has_mode(_: &fs::Metadata, _: bool) -> bool {
    true
}

#[cfg(unix)]
pub(super) fn set_executable(file: &fs::File, executable: bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(if executable {
        0o755
    } else {
        0o644
    }))
}
/// Every other platform refused an executable file before the write began.
#[cfg(not(unix))]
pub(super) fn set_executable(_: &fs::File, _: bool) -> io::Result<()> {
    Ok(())
}

/// Removes the directories that stand where a leaf of `new` goes, once the
/// `old` leaves have moved away. Each must be empty: its removal is not
/// recursive, and fails beside any other entry.
pub(super) fn clear_obstructing_directories<'a>(
    checkout: &PinnedDirectory,
    old: impl Iterator<Item = &'a str>,
    new: impl Iterator<Item = &'a str>,
    progress: &mut dyn FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let leaves: BTreeSet<&str> = new.collect();
    let mut obstructing = leaves.clone();
    for path in old {
        progress()?;
        let mut folders = path.match_indices('/').map(|(end, _)| &path[..end]);
        // A folder that a leaf replaces goes with every folder below it.
        if folders.by_ref().any(|folder| leaves.contains(folder)) {
            obstructing.extend(folders);
        }
    }
    // Every folder before the one that holds it.
    for path in obstructing.into_iter().rev() {
        progress()?;
        checkout.verify_path_identity()?;
        let Some((parent, name)) = if_present(checkout.existing_parent(Path::new(path)))? else {
            continue;
        };
        if let Some(directory) = if_present(parent.open_child_for_traversal(&name))? {
            directory.verify_path_identity()?;
            drop(directory);
            parent.remove_empty_child(&name)?;
        }
    }
    Ok(())
}

/// Removes each of `folders` that is empty. Best effort.
pub(super) fn remove_empty_folders(checkout: &PinnedDirectory, folders: BTreeSet<&str>) {
    // Every folder before the one that holds it.
    for folder in folders.into_iter().rev() {
        if let Ok((parent, name)) = checkout.existing_parent(Path::new(folder)) {
            if parent.remove_empty_child_unsynced(&name).is_ok() {
                crate::perf::count("materialize.emptied_folders", 1);
            }
        }
    }
}

/// Folders pinned at once, by path: each holds a handle open.
pub(super) const PINNED_FOLDERS: usize = 64;

/// The folder `directory` of the checkout, created if missing, kept in `pinned`
/// for the next files. `full` is called with those of a full `pinned`, before
/// their handles close.
pub(super) fn pin_directory<'f, 'p>(
    checkout: &PinnedDirectory,
    directory: &'p str,
    pinned: &'f mut BTreeMap<&'p str, PinnedDirectory>,
    full: impl FnOnce(&BTreeMap<&'p str, PinnedDirectory>) -> io::Result<()>,
) -> io::Result<&'f PinnedDirectory> {
    if !pinned.contains_key(directory) {
        if pinned.len() >= PINNED_FOLDERS {
            full(pinned)?;
            pinned.clear();
        }
        ensure_directory(checkout, directory, pinned)?;
    }
    let folder = &pinned[directory];
    folder.verify_path_identity()?;
    Ok(folder)
}

/// Pins `directory` (a checkout path, `""` at the root) and its ancestors
/// in `pinned`, creating those that do not exist, without syncing any.
fn ensure_directory<'p>(
    checkout: &PinnedDirectory,
    directory: &'p str,
    pinned: &mut BTreeMap<&'p str, PinnedDirectory>,
) -> io::Result<()> {
    if pinned.contains_key(directory) {
        return Ok(());
    }
    let folder = if directory.is_empty() {
        checkout.try_clone()?
    } else {
        let (parent, name) = split(directory);
        ensure_directory(checkout, parent, pinned)?;
        pinned[parent].ensure_child_unsynced(name.as_ref())?
    };
    pinned.insert(directory, folder);
    Ok(())
}

/// The directory of a checkout path (`""` at the root), and its name there.
pub(super) fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}
