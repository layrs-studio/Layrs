//! A database that shares its file with another name.
use super::creation::remove_regular_staged_file;
use super::*;

/// Gives the database at `path` and its `-wal` names of their own when another
/// link shares their file (a hard-link backup, `cp -al`), as git, which never
/// writes into an existing file, keeps such a backup intact. The caller holds
/// the Store's exclusive lock.
/// - The database: its bytes are copied to a staged file in the same folder,
///   synced, and renamed over its name; the other link keeps its bytes. On Unix
///   the staged file is created `0600` and takes the database's mode before it
///   is published; on Windows it inherits the folder's access rules, as the
///   database did when created. A failed copy removes the staged file.
/// - An empty `-wal`: its name is removed (SQLite makes a new one).
/// - A `-wal` holding frames: copied like the database, so the other link keeps
///   its frames and this Store folds in its own copy.
///
/// A copy is staged beside its name, created `0600` on Unix, given the
/// source's mode (and, where permitted, its owner) before it is published,
/// and removed if the copy fails.
pub(super) fn take_back_linked_names(path: &Path) -> Result<()> {
    let _span = crate::perf::span("sqlite.take_back");
    let linked = |path: &Path| -> Result<bool> {
        Ok(guarded_vfs::link_count(path)?.is_some_and(|links| links > 1))
    };
    let wal = sidecar_path(path, "-wal");
    if linked(&wal)? {
        if fs::symlink_metadata(&wal)?.len() == 0 {
            fs::remove_file(&wal)?;
        } else {
            give_own_file(&wal, linked)?;
        }
    }
    if linked(path)? {
        give_own_file(path, linked)?;
    }
    Ok(())
}

/// Replaces the name `path` with a copy of its bytes in a file of its own.
fn give_own_file(path: &Path, linked: impl Fn(&Path) -> Result<bool>) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        ScmSchemaError::InvalidMetadata("database path has no parent directory".into())
    })?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| ScmSchemaError::InvalidMetadata("database name is not UTF-8".into()))?;
    let staged = parent.join(format!(".{name}.unlinking"));
    remove_regular_staged_file(&staged)?;
    let copied = (|| -> std::io::Result<()> {
        let mut source = crate::layout::open_read_no_follow(path)?;
        let mut copy = create_private_file_no_follow(&staged)?;
        std::io::copy(&mut source, &mut copy)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = source.metadata()?;
            // Only root may give the copy another owner; anyone else already
            // owns it as the original's owner would.
            let _ = std::os::unix::fs::fchown(&copy, Some(metadata.uid()), Some(metadata.gid()));
            copy.set_permissions(metadata.permissions())?;
        }
        copy.sync_all()
    })();
    if let Err(error) = copied {
        let _ = remove_regular_staged_file(&staged);
        return Err(error.into());
    }
    crate::scm_v1::format::atomic_replace(&staged, path)?;
    sync_directory(parent)?;
    if linked(path)? {
        return Err(ScmSchemaError::InvalidMetadata(format!(
            "{} still has another hard link",
            path.display()
        )));
    }
    Ok(())
}

/// A new file only its owner can read and write on Unix (`0600`, whatever
/// the umask), not following a link at its name.
fn create_private_file_no_follow(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        create_new_file_no_follow(path)
    }
}
