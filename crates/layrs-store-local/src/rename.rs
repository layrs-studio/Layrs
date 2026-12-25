//! Renames that wait for a file another program holds for a moment.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(2);
const LONGEST_PAUSE: Duration = Duration::from_millis(100);

/// `std::fs::rename`, tried again for a short while when Windows refuses it
/// because another program holds one of the files.
pub fn rename(from: &Path, to: &Path) -> io::Result<()> {
    retry_while_held(|| fs::rename(from, to))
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;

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
