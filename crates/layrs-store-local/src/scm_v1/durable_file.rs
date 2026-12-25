//! Small files of the Store that are replaced whole.
use super::{cas::staging_name, format::atomic_replace};
use crate::layout::{create_new_file_no_follow, sync_directory};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// Replaces `name` in `directory`, durably, with a new file renamed over it:
/// whatever the entry was (a link included), it is replaced, never written
/// through.
pub(super) fn replace(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let staged = directory.join(format!(".{name}.{}", staging_name()));
    let mut file = create_new_file_no_follow(&staged)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| atomic_replace(&staged, &directory.join(name)))
        .inspect_err(|_| {
            let _ = fs::remove_file(&staged);
        })?;
    sync_directory(directory)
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
}
