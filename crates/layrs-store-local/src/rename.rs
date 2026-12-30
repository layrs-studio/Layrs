//! Renames that wait for a file another program holds for a moment.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_millis(100);

/// `std::fs::rename`, tried again for a short while when Windows refuses it
/// because another program holds one of the files. For a folder, or a file whose
/// new name may be lost in a power cut; else [`atomic_replace`].
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    retry_while_held(|| fs::rename(from, to))
}

/// `rename`, but never in place of something: that a folder is not replaced by the
/// one that comes back to its path, even empty.
pub fn rename_to_free(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return crate::secure_fs::rename_to_free(from, to);
    #[cfg(windows)]
    return move_file(from, to, 0);
}

/// Gives the file `source` the name `destination`, at once in place of the file
/// that has it. The name is durable once the caller synced the folder.
#[cfg(windows)]
pub(crate) fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
    move_file(source, destination, flags)
}

#[cfg(windows)]
fn move_file(source: &Path, destination: &Path, flags: u32) -> io::Result<()> {
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, replacement: *const u16, flags: u32) -> i32;
    }
    let source = native_path(source)?;
    let destination = native_path(destination)?;
    retry_while_held(|| {
        // SAFETY: both path buffers are NUL-terminated and live for the native call.
        let moved = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
        if moved == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

#[cfg(not(windows))]
pub(crate) fn atomic_replace(source: &Path, destination: &Path) -> io::Result<()> {
    fs::rename(source, destination)
}

/// `path` for a native call, with its final NUL. In the verbatim form, which
/// has no limit of 260 characters; the standard library does the same.
#[cfg(windows)]
pub(crate) fn native_path(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};

    let path = std::path::absolute(path)?;
    let (verbatim, skipped) = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) => (r"\\?\", 0),
            Prefix::UNC(..) => (r"\\?\UNC", 1),
            _ => ("", 0),
        },
        _ => ("", 0),
    };
    let path: Vec<u16> = path.as_os_str().encode_wide().skip(skipped).collect();
    if path.contains(&0) {
        let message = "a path contains NUL";
        return Err(io::Error::new(io::ErrorKind::InvalidInput, message));
    }
    Ok(verbatim.encode_utf16().chain(path).chain([0]).collect())
}

/// Runs `rename` until Windows no longer answers that another program holds
/// the file: a scanner or an indexer opens each new file for a moment. Any
/// other error, or a file held for longer than `PATIENCE`, is returned.
pub(crate) fn retry_while_held<T>(mut rename: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let deadline = Instant::now() + PATIENCE;
    let mut pause = Duration::from_millis(2);
    loop {
        match rename() {
            Err(error) if is_held(&error) && Instant::now() < deadline => {
                std::thread::sleep(pause);
                pause = (pause * 2).min(LONGEST_PAUSE);
            }
            result => return result,
        }
    }
}

/// Access denied, sharing violation or lock violation. A rename elsewhere
/// never waits for a reader, and gives these numbers other meanings.
fn is_held(error: &io::Error) -> bool {
    cfg!(windows) && matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn a_folder_comes_back_only_to_a_free_name() {
        let root = std::env::temp_dir().join(format!("layrs-free-{}", std::process::id()));
        let (aside, path) = (root.join("aside"), root.join("folder"));
        fs::create_dir_all(aside.join("work")).unwrap();
        fs::create_dir(&path).unwrap();
        let refused = rename_to_free(&aside, &path).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
        fs::remove_dir(&path).unwrap();
        rename_to_free(&aside, &path).unwrap();
        assert!(path.join("work").is_dir());
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_file_is_replaced_past_260_characters() {
        let root = std::env::temp_dir().join(format!("layrs-long-{}", std::process::id()));
        let folder = root.join("a".repeat(120)).join("b".repeat(120));
        fs::create_dir_all(&folder).unwrap();
        let (new, old) = (folder.join("new"), folder.join("old"));
        fs::write(&new, b"new").unwrap();
        fs::write(&old, b"old").unwrap();
        atomic_replace(&new, &old).unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"new");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_rename_waits_for_a_scanner() {
        const FILE_SHARE_READ: u32 = 1;
        let root = std::env::temp_dir().join(format!("layrs-rename-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let (new, old) = (root.join("new"), root.join("old"));
        fs::write(&new, b"new").unwrap();
        fs::write(&old, b"old").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&old)
            .unwrap();
        let scanner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(held);
        });
        rename(&new, &old).unwrap();
        scanner.join().unwrap();
        assert_eq!(fs::read(&old).unwrap(), b"new");
        fs::remove_dir_all(&root).unwrap();
    }
}
