//! Small files that are written whole: a reader finds the old one or the new
//! one, also after a crash.
use super::cas::{is_staging_name, staging_name};
use crate::layout::{create_new_file_no_follow, open_read_no_follow, sync_directory};
use crate::rename::atomic_replace;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The bytes of `name` in `directory`, `None` when it is not there. Refuses a
/// link, on the way included, and a file of more than `limit` bytes.
pub fn read(directory: &Path, name: &str, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match open_read_no_follow(&directory.join(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{name} holds more than {limit} bytes"),
        ));
    }
    Ok(Some(bytes))
}

/// Replaces `name` in `directory`, durably: whatever the entry was (a link
/// included), it is replaced, never written through.
pub fn replace(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    Staged::write(directory, name, bytes)?.replace()
}

/// Creates `name` in `directory`, durably. `AlreadyExists` if it is there.
pub fn create(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    Staged::write(directory, name, bytes)?.create()
}

/// Removes `name` from `directory`, durably.
pub fn remove(directory: &Path, name: &str) -> io::Result<()> {
    fs::remove_file(directory.join(name))?;
    sync_directory(directory)
}

/// The bytes of a file, synced beside the name they are for. Dropped before
/// they have it, they are removed. Those of a killed writer stay: no reader
/// opens them.
#[derive(Debug)]
pub struct Staged {
    directory: PathBuf,
    path: PathBuf,
    target: PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl Staged {
    pub fn write(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<Self> {
        let path = directory.join(format!(".{name}.{}", staging_name()));
        let mut file = create_new_file_no_follow(&path)?;
        let staged = Self {
            directory: directory.to_owned(),
            path,
            target: directory.join(name),
        };
        file.write_all(bytes).and_then(|()| file.sync_all())?;
        Ok(staged)
    }

    /// Takes the name, in place of what has it.
    pub fn replace(self) -> io::Result<()> {
        atomic_replace(&self.path, &self.target)?;
        sync_directory(&self.directory)
    }

    /// Takes the name. `AlreadyExists` if something has it: a hard link never
    /// replaces an entry.
    pub fn create(self) -> io::Result<()> {
        fs::hard_link(&self.path, &self.target)?;
        let directory = self.directory.clone();
        // Its own name goes in the same sync.
        drop(self);
        sync_directory(&directory)
    }
}

/// Whether `entry` is a file that a killed writer staged for `name`.
pub(crate) fn is_left_of(name: &str, entry: &fs::DirEntry) -> bool {
    let staged = entry.file_name();
    staged
        .to_str()
        .and_then(|staged| {
            staged
                .strip_prefix('.')?
                .strip_prefix(name)?
                .strip_prefix('.')
        })
        .is_some_and(is_staging_name)
        && entry.file_type().is_ok_and(|kind| kind.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Process ids come back: the file a killed writer staged must not refuse
    /// the writes of a later process.
    #[test]
    fn a_file_staged_by_a_killed_process_refuses_no_later_write() {
        let directory = std::env::temp_dir().join(staging_name());
        fs::create_dir(&directory).unwrap();
        let left = directory.join(format!(".note.{}.tmp", std::process::id()));
        fs::write(left, "half a no").unwrap();
        replace(&directory, "note", b"whole note").unwrap();
        assert_eq!(fs::read(directory.join("note")).unwrap(), b"whole note");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_read_refuses_a_link_and_more_than_its_limit() {
        let directory = std::env::temp_dir().join(staging_name());
        fs::create_dir(&directory).unwrap();
        assert_eq!(read(&directory, "note", 5).unwrap(), None);
        replace(&directory, "note", b"first").unwrap();
        assert_eq!(read(&directory, "note", 5).unwrap().unwrap(), b"first");
        let refused = read(&directory, "note", 4).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(directory.join("note"), directory.join("link")).unwrap();
            assert!(read(&directory, "link", 5).is_err());
            symlink(&directory, directory.join("parent")).unwrap();
            assert!(read(&directory.join("parent"), "note", 5).is_err());
        }
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_creation_replaces_nothing_and_leaves_nothing() {
        let directory = std::env::temp_dir().join(staging_name());
        fs::create_dir(&directory).unwrap();
        create(&directory, "note", b"first").unwrap();
        let refused = create(&directory, "note", b"second").unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(directory.join("note")).unwrap(), b"first");
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        fs::remove_dir_all(&directory).unwrap();
    }
}
