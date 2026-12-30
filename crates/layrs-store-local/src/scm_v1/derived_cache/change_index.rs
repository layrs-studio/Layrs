//! The table of what a capture left for each Worktree: its change index and,
//! under a key of its own, its status view.
use super::*;

const TABLE: Table = Table {
    name: "change_index",
    key: "worktree",
};

/// What is stored under a key.
pub(crate) enum Stored {
    Missing,
    Present(Vec<u8>),
    /// A damaged value or database: read as empty, replaced by the next
    /// save.
    Malformed,
    /// The database could not answer (busy, newer, beside a sidecar).
    Unreadable,
}

pub(crate) fn get(store_root: &Path, key: &str, max_bytes: u64) -> Stored {
    let connection = match open(store_root, Access::Read) {
        Ok(connection) => connection,
        Err(Refused::Missing) => return Stored::Missing,
        Err(Refused::Damaged) => return Stored::Malformed,
        Err(Refused::Unavailable) => return Stored::Unreadable,
    };
    match super::get(&connection, &TABLE, key, max_bytes) {
        Ok(Some(bytes)) => Stored::Present(bytes),
        Ok(None) => Stored::Missing,
        Err(Unread::Malformed) => Stored::Malformed,
        Err(Unread::Unavailable) => Stored::Unreadable,
    }
}

pub(crate) enum Presence {
    Missing,
    Present,
    /// The database exists but cannot be read.
    Unknown,
}

/// Whether a value is stored under `key`, without reading it.
pub(crate) fn presence(store_root: &Path, key: &str) -> Presence {
    let connection = match open(store_root, Access::Read) {
        Ok(connection) => connection,
        Err(Refused::Missing) => return Presence::Missing,
        Err(_) => return Presence::Unknown,
    };
    match connection
        .query_row(
            "SELECT 1 FROM change_index WHERE worktree = ?1",
            [key],
            |_| Ok(()),
        )
        .optional()
    {
        Ok(Some(())) => Presence::Present,
        Ok(None) => Presence::Missing,
        Err(_) => Presence::Unknown,
    }
}

/// Stores each value under its key, in one transaction (one opening, one
/// commit).
pub(crate) fn put(store_root: &Path, values: &[(&str, &[u8])]) -> io::Result<()> {
    // Each value compressed on its own thread.
    let values = std::thread::scope(|scope| {
        let handles: Vec<_> = values
            .iter()
            .map(|(key, bytes)| (*key, scope.spawn(move || compress(bytes))))
            .collect();
        handles
            .into_iter()
            .map(|(key, handle)| match handle.join() {
                Ok(compressed) => Ok((key, compressed?)),
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect::<io::Result<Vec<_>>>()
    })?;
    let write = || -> Result<(), Option<rusqlite::Error>> {
        let mut connection = open(store_root, Access::Create).map_err(|_| None)?;
        let transaction = connection.transaction().map_err(Some)?;
        for (key, bytes) in &values {
            transaction
                .execute(
                    "INSERT INTO change_index (worktree, bytes) VALUES (?1, ?2) \
                     ON CONFLICT (worktree) DO UPDATE SET bytes = excluded.bytes",
                    params![key, bytes],
                )
                .map_err(Some)?;
        }
        transaction.commit().map_err(Some)
    };
    match write() {
        // A database damaged by a process killed mid-write: replaced, once.
        Err(Some(error)) if invalid(&error) => {
            discard(&path(store_root));
            write()
        }
        other => other,
    }
    .map_err(|error| match error {
        Some(error) => io::Error::other(error),
        None => io::Error::other("the derived cache database cannot be opened"),
    })
}

/// Best effort: a value left behind (busy or damaged database) names a retired
/// Worktree, which nothing reads again.
pub(crate) fn delete(store_root: &Path, key: &str) {
    if let Ok(connection) = open(store_root, Access::Write) {
        let _ = connection.execute("DELETE FROM change_index WHERE worktree = ?1", [key]);
    }
}
