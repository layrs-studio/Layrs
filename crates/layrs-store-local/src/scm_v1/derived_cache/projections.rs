//! The table of cached projections.
use super::*;
use std::cell::Cell;

const TABLE: Table = Table {
    name: "projection",
    key: "root",
};

/// The projection cache's access to the database, one connection per use.
/// A write that finds the database damaged replaces it once the connection
/// is closed.
pub(crate) struct Projections {
    connection: Option<Connection>,
    path: PathBuf,
    damaged: Cell<bool>,
}

impl Drop for Projections {
    fn drop(&mut self) {
        drop(self.connection.take());
        if self.damaged.get() {
            discard(&self.path);
        }
    }
}

/// A cached projection's row: its root, the root of the complete
/// projection it is a delta to, and its sequence (larger is more recent).
pub(crate) struct ProjectionRow {
    pub root: String,
    pub base: Option<String>,
    pub seq: i64,
}

impl Projections {
    pub(crate) fn open(store_root: &Path, access: Access) -> Option<Self> {
        open(store_root, access).ok().map(|connection| Self {
            connection: Some(connection),
            path: path(store_root),
            damaged: Cell::new(false),
        })
    }

    fn connection(&self) -> &Connection {
        self.connection
            .as_ref()
            .expect("a Projections connection is only taken when dropped")
    }

    /// Records a damaged database for replacement on drop (only writers
    /// write: a reader's connection is read-only).
    fn noted<T>(&self, result: rusqlite::Result<T>) -> rusqlite::Result<T> {
        if let Err(error) = &result {
            if invalid(error) {
                self.damaged.set(true);
            }
        }
        result
    }

    /// The value of `root`: `Ok(None)` when there is none; `Malformed` when
    /// one is there but damaged (a load removes it); `Unavailable` when the
    /// database could not answer (kept).
    pub(crate) fn fetch(&self, root: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, Unread> {
        get(self.connection(), &TABLE, root, max_bytes)
    }

    /// Runs `write` with the next sequence of the clock row (past every one
    /// given before, whatever rows were removed since) in one write
    /// transaction: a sequence is applied in the order it was given, and a trim
    /// that read the clock before sees the write as newer. A missing clock row
    /// is damage.
    fn with_next_seq<T>(
        &self,
        write: impl FnOnce(&Connection, i64) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let connection = self.connection();
        let transaction =
            rusqlite::Transaction::new_unchecked(connection, TransactionBehavior::Immediate)?;
        let seq = match connection.query_row(
            "UPDATE clock SET seq = seq + 1 WHERE singleton = 1 RETURNING seq",
            [],
            |row| row.get::<_, i64>(0),
        ) {
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                self.damaged.set(true);
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            other => self.noted(other)?,
        };
        let written = self.noted(write(connection, seq))?;
        transaction.commit()?;
        Ok(written)
    }

    /// Marks `root` most recent; whether it was recorded.
    pub(crate) fn touch(&self, root: &str) -> bool {
        self.with_next_seq(|connection, seq| {
            connection.execute(
                "UPDATE projection SET seq = ?2 WHERE root = ?1",
                params![root, seq],
            )
        })
        .is_ok_and(|changed| changed > 0)
    }

    /// The most recently recorded complete projection a caller can read
    /// (one naming files by position only with `positions`): its root, its
    /// sequence (read first: bytes changed since carry another) and bytes.
    pub(crate) fn newest_complete(
        &self,
        max_bytes: u64,
        positions: bool,
    ) -> Option<(String, i64, Vec<u8>)> {
        let (root, seq): (String, i64) = self
            .connection()
            .query_row(
                "SELECT root, seq FROM projection WHERE base IS NULL AND (positions = 0 OR ?1) \
                 ORDER BY seq DESC LIMIT 1",
                [positions],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        let bytes = self.fetch(&root, max_bytes).ok()??;
        Some((root, seq, bytes))
    }

    /// Records `root`'s value; whether it was written: a delta is written only
    /// while the complete projection it applies to (`base`: its root and the
    /// sequence it was read at) is still recorded as read, on another root, and
    /// while no delta applies to `root` itself, in the same statement, so
    /// maintenance's trim never leaves a delta written after its base went or
    /// changed, and a delta never replaces another delta's base.
    pub(crate) fn insert(
        &self,
        root: &str,
        base: Option<(&str, i64)>,
        positions: bool,
        bytes: &[u8],
    ) -> io::Result<bool> {
        let bytes = compress(bytes)?;
        let (base_root, base_seq) = base.unzip();
        self.with_next_seq(|connection, seq| {
            connection.execute(
                "INSERT INTO projection (root, base, positions, seq, bytes) \
                 SELECT ?1, ?2, ?3, ?5, ?4 \
                 WHERE ?2 IS NULL OR (?2 <> ?1 \
                 AND EXISTS (SELECT 1 FROM projection \
                 WHERE root = ?2 AND base IS NULL AND seq = ?6) \
                 AND NOT EXISTS (SELECT 1 FROM projection AS delta WHERE delta.base = ?1)) \
                 ON CONFLICT (root) DO UPDATE SET base = excluded.base, \
                 positions = excluded.positions, seq = excluded.seq, bytes = excluded.bytes",
                params![root, base_root, positions, bytes, seq, base_seq],
            )
        })
        .map(|changed| changed > 0)
        .map_err(io::Error::other)
    }

    /// Every recorded projection, most recent first.
    pub(crate) fn rows(&self) -> Vec<ProjectionRow> {
        let Ok(mut statement) = self
            .connection()
            .prepare("SELECT root, base, seq FROM projection ORDER BY seq DESC")
        else {
            return Vec::new();
        };
        statement
            .query_map([], |row| {
                Ok(ProjectionRow {
                    root: row.get(0)?,
                    base: row.get(1)?,
                    seq: row.get(2)?,
                })
            })
            .and_then(|rows| rows.collect())
            .unwrap_or_default()
    }

    pub(crate) fn count(&self) -> usize {
        self.connection()
            .query_row("SELECT count(*) FROM projection", [], |row| {
                row.get::<_, i64>(0)
            })
            .map_or(0, |count| usize::try_from(count).unwrap_or(usize::MAX))
    }

    /// The last sequence given (the clock's): every projection written or
    /// touched after this call has a larger one; `None` when the database
    /// cannot answer.
    pub(crate) fn newest_seq(&self) -> Option<i64> {
        self.connection()
            .query_row("SELECT seq FROM clock WHERE singleton = 1", [], |row| {
                row.get(0)
            })
            .ok()
    }

    /// Removes the value of `root` unless it was written or touched since
    /// it held sequence `seq`, or a recorded delta applies to it; whether it
    /// was removed. One statement: a delta recorded meanwhile either keeps
    /// it or is not written (`insert`).
    pub(crate) fn remove_unused(&self, root: &str, seq: i64) -> bool {
        self.noted(self.connection().execute(
            "DELETE FROM projection WHERE root = ?1 AND seq = ?2 \
             AND NOT EXISTS (SELECT 1 FROM projection AS delta WHERE delta.base = ?1)",
            params![root, seq],
        ))
        .is_ok_and(|changed| changed > 0)
    }

    /// Whether the value is gone (removed, or was never there).
    pub(crate) fn remove(&self, root: &str) -> bool {
        self.noted(
            self.connection()
                .execute("DELETE FROM projection WHERE root = ?1", [root]),
        )
        .is_ok()
    }
}
