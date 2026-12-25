//! Small text files under `metadata/`: what consolidation and maintenance
//! remember between sessions. They only ever leave work out or put it off.
use std::io::{self, Read, Write};
use std::path::Path;

/// The most bytes a note may hold.
const MAX_BYTES: u64 = 64 * 1024;

/// General failures in a row before pausing: one may be transient.
const FAILURES_BEFORE_PAUSE: u64 = 2;
const FAILURE_PAUSE_MS: u64 = 60 * 60 * 1000;

/// Reads a note without following links: a regular file of at most
/// `MAX_BYTES`, else absent.
pub(super) fn read(metadata: &Path, name: &str) -> Option<String> {
    let path = metadata.join(name);
    let found = std::fs::symlink_metadata(&path).ok()?;
    if !found.is_file() || found.len() > MAX_BYTES {
        return None;
    }
    let file = crate::layout::open_read_no_follow(&path).ok()?;
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_BYTES).then_some(text)
}

/// Replaces a note, durably, with a new file renamed over it: whatever the
/// entry was (a link included), it is replaced, never written through.
pub(super) fn write(metadata: &Path, name: &str, text: &str) -> io::Result<()> {
    let staged = metadata.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut file = crate::layout::create_new_file_no_follow(&staged)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| super::super::format::atomic_replace(&staged, &metadata.join(name)))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&staged);
        })?;
    crate::layout::sync_directory(metadata)
}

/// The note counting the general failures in a row of one kind of work: their
/// count, the time of the last (Unix ms) and its message. After repeated
/// failures the work pauses, as git pauses its automatic gc after a failure
/// (`gc.log`); a success removes the note.
pub(super) struct Failures<'a> {
    pub metadata: &'a Path,
    pub name: &'static str,
}

impl Failures<'_> {
    pub fn paused(&self) -> bool {
        self.last().is_some_and(|(count, at)| {
            count >= FAILURES_BEFORE_PAUSE && now_ms().saturating_sub(at) < FAILURE_PAUSE_MS
        })
    }

    /// Counts a failure, or forgets the ones before a run that `completed`; any
    /// other outcome leaves the note as it is. Best effort.
    pub fn record<T>(&self, result: &Result<T, String>, completed: impl Fn(&T) -> bool) {
        match result {
            Ok(outcome) if completed(outcome) => self.forget(),
            Ok(_) => {}
            Err(message) => {
                let count = self.last().map_or(0, |(count, _)| count) + 1;
                let text = format!("{count} {}\n{message}\n", now_ms());
                let _ = write(self.metadata, self.name, &text);
            }
        }
    }

    fn forget(&self) {
        let note = self.metadata.join(self.name);
        if std::fs::symlink_metadata(&note).is_ok_and(|found| found.is_file())
            && crate::layout::reject_reparse_components(&note).is_ok()
        {
            let _ = std::fs::remove_file(&note);
        }
    }

    /// (count, time of the last), if any.
    fn last(&self) -> Option<(u64, u64)> {
        let note = read(self.metadata, self.name)?;
        let mut fields = note.lines().next()?.split(' ');
        Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
