//! The derived caches of a Store (change indexes, ADR 0025; projection
//! cache) in one SQLite database, `metadata/derived.sqlite3`.
//!
//! Each value keeps its own encoding, binding and blake3 checksum: the
//! database is only a container, and a value it returns is checked exactly
//! as a file's bytes would be. One database rather than a file per entry: a
//! command reads the caches a previous command just wrote, and a freshly
//! written data file costs several milliseconds more to open than a database
//! page on a machine with real-time antivirus scanning.
//!
//! It is a cache, like git's index: nothing in it is ever the only copy of
//! a fact.
//! - Commits are not synced (`synchronous=OFF`) and the rollback journal is
//!   kept in memory (`journal_mode=MEMORY`): this cache never makes a file
//!   besides the database. A process killed mid-write may leave the database
//!   damaged: a torn value fails its checksum or binding and reads as absent,
//!   and the next writer replaces a database proven damaged (`SQLITE_CORRUPT`,
//!   `SQLITE_NOTADB`, a foreign header or schema), whether a reader or a writer
//!   found the damage.
//! - Every connection goes through a VFS that opens nothing but the database
//!   file: a journal, WAL or shared-memory file beside it, planted or another
//!   program's, is never seen, replayed, opened or deleted, and no temporary
//!   file is made. A writable open refuses a database file with another link or
//!   that is a reparse point, checked on the handle SQLite opened (Windows).
//! - Readers open the database read-only, of a regular file in rollback
//!   mode (its header); a reader checks the schema and runs its queries in
//!   one read transaction.
//! - A writer never writes a database file with more than one link: it takes
//!   the name back (removes it, then creates a fresh database) from a file
//!   that has another link (a hard-link backup, or a link planted to a file
//!   outside the Store), or that is foreign or damaged. An empty database
//!   (another process creating it) is initialized in place; one of a newer
//!   version of this cache, or busy, is a miss and is kept.
//! - Every access checks the schema exactly (marker and version first, then
//!   at most the four objects it expects, of bounded length: two tables and
//!   their keys, no view or trigger), then runs fixed queries
//!   (`trusted_schema=OFF`, defensive mode); a value is read in the
//!   statement that checks its type and length.
//! - Residual risk: on Unix SQLite does not hand out its descriptor, so the
//!   name is checked again after the open; a name swapped for a hard link
//!   between the open and that check is written (protected links on Linux
//!   mitigate it).
//! - Every access is best effort: a busy or damaged database only makes the
//!   caller read the Store or the folder again.
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) mod change_index;
mod projections;

pub(crate) use projections::{ProjectionRow, Projections};

const FILE: &str = "derived.sqlite3";
/// "LYRD": marks a database as this cache.
const APPLICATION_ID: i64 = 0x4C59_5244;
const SCHEMA_VERSION: i64 = 1;
const BUSY: Duration = Duration::from_secs(1);
const CHANGE_INDEX_TABLE: &str =
    "CREATE TABLE change_index (worktree TEXT PRIMARY KEY NOT NULL, bytes BLOB NOT NULL)";
const PROJECTION_TABLE: &str = "CREATE TABLE projection (root TEXT PRIMARY KEY NOT NULL, base TEXT, positions INTEGER NOT NULL, seq INTEGER NOT NULL, bytes BLOB NOT NULL)";
/// The last sequence given to a projection: it only grows, whatever rows are
/// removed.
const CLOCK_TABLE: &str = "CREATE TABLE clock (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), seq INTEGER NOT NULL)";

pub(super) fn path(store_root: &Path) -> PathBuf {
    store_root.join("metadata").join(FILE)
}

/// How a caller uses the cache database.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Access {
    /// Fixed queries whose values are checked.
    Read,
    /// Writes to an existing database of this schema.
    Write,
    /// Writes, creating the database when missing and replacing one proven
    /// foreign or damaged.
    Create,
}

/// Why `open` gave no connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refused {
    /// There is no database.
    Missing,
    /// Busy, of a newer version, beside a sidecar, or otherwise unusable
    /// now: kept as it is.
    Unavailable,
    /// Proven damaged, foreign, empty, or a file with another link: the next
    /// writer replaces it.
    Damaged,
}

/// The cache database of `store_root` for `access`.
fn open(store_root: &Path, access: Access) -> Result<Connection, Refused> {
    let _span = crate::perf::span("derived.open");
    let path = path(store_root);
    let creating = access == Access::Create;
    // A refusal a writer that may create acts on: a damaged database is
    // replaced; anything else is returned.
    let settle = |refused: Refused| {
        if creating && refused == Refused::Damaged {
            replace(&path)
        } else {
            Err(refused)
        }
    };
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if !creating {
                return Err(Refused::Missing);
            }
            let _ = fs::create_dir_all(path.parent().ok_or(Refused::Unavailable)?);
            return initialize(&path).map_err(|_| Refused::Unavailable);
        }
        Err(_) => return Err(Refused::Unavailable),
    };
    if !metadata.is_file() {
        return Err(Refused::Unavailable);
    }
    match inspect(&path) {
        (Header::Rollback, single) if single || access == Access::Read => {}
        (Header::Unreadable, _) => return Err(Refused::Unavailable),
        // A foreign header, or a file with another link: never written.
        _ => return settle(Refused::Damaged),
    }
    let mode = if access == Access::Read {
        Connect::ReadOnly
    } else {
        Connect::ReadWrite
    };
    let connection = match connect(&path, mode) {
        Ok(connection) => connection,
        Err(error) => return settle(classify(&error)),
    };
    match check_schema(&connection, access == Access::Read) {
        Ok(Schema::Ours) => Ok(connection),
        Ok(Schema::Empty) if creating => {
            drop(connection);
            initialize(&path).map_err(|_| Refused::Unavailable)
        }
        Ok(Schema::Newer) => Err(Refused::Unavailable),
        Ok(Schema::Empty | Schema::Foreign) => {
            drop(connection);
            settle(Refused::Damaged)
        }
        Err(error) => {
            drop(connection);
            settle(classify(&error))
        }
    }
}

/// Takes the name back from a database proven foreign or damaged, then creates
/// a fresh one. Only once the name is gone: a file still there (in use
/// elsewhere) is never initialized in place.
fn replace(path: &Path) -> Result<Connection, Refused> {
    discard(path);
    if fs::symlink_metadata(path).is_ok() {
        return Err(Refused::Unavailable);
    }
    initialize(path).map_err(|_| Refused::Unavailable)
}

fn classify(error: &rusqlite::Error) -> Refused {
    if invalid(error) {
        Refused::Damaged
    } else {
        Refused::Unavailable
    }
}

enum Header {
    /// Empty, or a SQLite database in rollback-journal mode.
    Rollback,
    /// Not a SQLite database, or one in WAL mode (never this cache's).
    Foreign,
    Unreadable,
}

/// The database file's header, and whether the file has a single link.
fn inspect(path: &Path) -> (Header, bool) {
    use std::io::Read;
    let Ok(file) = fs::File::open(path) else {
        return (Header::Unreadable, false);
    };
    let single = single_link(&file);
    let mut header = Vec::with_capacity(100);
    let header = match (&file).take(100).read_to_end(&mut header) {
        Err(_) => Header::Unreadable,
        Ok(0) => Header::Rollback,
        Ok(_)
            if header.len() == 100
                && header.starts_with(b"SQLite format 3\0")
                && header[18] == 1
                && header[19] == 1 =>
        {
            Header::Rollback
        }
        Ok(_) => Header::Foreign,
    };
    (header, single)
}

#[cfg(windows)]
fn single_link(file: &fs::File) -> bool {
    use std::os::windows::io::AsRawHandle;
    single_link_handle(file.as_raw_handle())
}

/// A handle names a regular file with one link and no reparse point.
#[cfg(windows)]
fn single_link_handle(handle: std::os::windows::io::RawHandle) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: `handle` is an open file handle owned by the caller for the
    // whole call, and the whole output structure is writable.
    (unsafe { GetFileInformationByHandle(handle, &mut info) }) != 0
        && info.nNumberOfLinks == 1
        && info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

#[cfg(unix)]
fn single_link(file: &fs::File) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.metadata().is_ok_and(|metadata| metadata.nlink() == 1)
}

#[cfg(not(any(windows, unix)))]
fn single_link(_file: &fs::File) -> bool {
    false
}

/// Raised when a database is proven not to be this cache.
fn not_this_cache() -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
        Some("not the derived cache database".into()),
    )
}

/// Whether `error` proves the database is not this cache or is damaged
/// (what a writer may replace); busy, locked or I/O errors do not.
fn invalid(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(failure.code, ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt)
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Connect {
    ReadOnly,
    ReadWrite,
    Create,
}

fn connect(path: &Path, mode: Connect) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | match mode {
            Connect::ReadOnly => OpenFlags::SQLITE_OPEN_READ_ONLY,
            Connect::ReadWrite => OpenFlags::SQLITE_OPEN_READ_WRITE,
            Connect::Create => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        };
    if !super::guarded_vfs::register() {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some("the guarded SQLite VFS is unavailable".into()),
        ));
    }
    // Through the VFS that opens nothing but the database file: no journal,
    // WAL, shared memory or temporary file is ever seen, replayed or written,
    // and a database file with another link is refused.
    let connection =
        Connection::open_with_flags_and_vfs(path, flags, super::guarded_vfs::MAIN_ONLY)?;
    connection.busy_timeout(BUSY)?;
    connection.pragma_update(None, "temp_store", "MEMORY")?;
    connection.pragma_update(None, "trusted_schema", "OFF")?;
    connection.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    if mode == Connect::ReadOnly {
        return Ok(connection);
    }
    // Before anything is written: no journal file, ever.
    let mode: String =
        connection.query_row("PRAGMA journal_mode = MEMORY", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("memory") {
        return Err(not_this_cache());
    }
    connection.pragma_update(None, "synchronous", "OFF")?;
    Ok(connection)
}

/// Creates the tables of an empty database (another process may be doing
/// the same: the first transaction creates them, the other finds them).
fn initialize(path: &Path) -> rusqlite::Result<Connection> {
    let mut connection = connect(path, Connect::Create)?;
    // Only effective before the first table: a database another process
    // initialized keeps its own (identical) settings.
    connection.pragma_update(None, "page_size", 4096)?;
    connection.pragma_update(None, "auto_vacuum", "FULL")?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        // The clock starts at the microseconds since the epoch: a cache
        // replaced while a trim runs gives sequences past the cutoff it read
        // from the one before.
        transaction.execute_batch(&format!(
            "{CHANGE_INDEX_TABLE}; {PROJECTION_TABLE}; {CLOCK_TABLE}; \
             INSERT INTO clock (singleton, seq) \
             VALUES (1, CAST(unixepoch('subsec') * 1000000 AS INTEGER));"
        ))?;
        transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    transaction.commit()?;
    match check_schema(&connection, false)? {
        Schema::Ours => Ok(connection),
        _ => Err(not_this_cache()),
    }
}

/// What a database holds, for `open`.
enum Schema {
    /// Exactly this cache's schema.
    Ours,
    /// Nothing yet (another process may be creating it).
    Empty,
    /// This cache, of a version this binary does not know: kept.
    Newer,
    Foreign,
}

/// Longest name and definition this cache's schema has: a database whose schema
/// holds more is foreign, and is never read in full.
const SCHEMA_TEXT_MAX: i64 = 512;

/// Exactly this cache's schema: its marker, version, two tables and their
/// primary key indexes, and nothing else (no view, trigger or index). Read
/// in one transaction (one snapshot: another process may be initializing
/// it). With `hold`, that read transaction stays open for the caller's
/// queries, so the schema they run against is the one checked (a reader's;
/// it ends when the connection closes).
fn check_schema(connection: &Connection, hold: bool) -> rusqlite::Result<Schema> {
    connection.execute_batch("BEGIN")?;
    let checked = (|| -> rusqlite::Result<Schema> {
        let application: i64 =
            connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        // Counted and measured before anything is read: a foreign schema is
        // never materialized.
        let (count, longest): (i64, Option<i64>) = connection.query_row(
            "SELECT count(*), max(max(length(name), length(tbl_name), \
             coalesce(length(sql), 0))) FROM sqlite_master",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if application == 0 && version == 0 && count == 0 {
            return Ok(Schema::Empty);
        }
        if application == APPLICATION_ID && version > SCHEMA_VERSION {
            return Ok(Schema::Newer);
        }
        if application != APPLICATION_ID
            || version != SCHEMA_VERSION
            || count != 5
            || longest.unwrap_or(0) > SCHEMA_TEXT_MAX
        {
            return Ok(Schema::Foreign);
        }
        let mut statement = connection
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name")?;
        let objects = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let expected = [
            (
                "table",
                "change_index",
                "change_index",
                Some(CHANGE_INDEX_TABLE),
            ),
            ("table", "clock", "clock", Some(CLOCK_TABLE)),
            ("table", "projection", "projection", Some(PROJECTION_TABLE)),
            (
                "index",
                "sqlite_autoindex_change_index_1",
                "change_index",
                None,
            ),
            ("index", "sqlite_autoindex_projection_1", "projection", None),
        ];
        let same = objects.len() == expected.len()
            && objects.iter().zip(expected).all(|(found, wanted)| {
                found.0 == wanted.0
                    && found.1 == wanted.1
                    && found.2 == wanted.2
                    && found.3.as_deref() == wanted.3
            });
        Ok(if same { Schema::Ours } else { Schema::Foreign })
    })();
    match &checked {
        Ok(Schema::Ours) if hold => {}
        Ok(_) => connection.execute_batch("COMMIT")?,
        Err(_) => {
            let _ = connection.execute_batch("ROLLBACK");
        }
    }
    checked
}

/// Removes a database proven not to be this cache or damaged (best effort:
/// one in use stays, and is then neither read nor written). Removing a name
/// never writes to the file it names.
fn discard(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Why a value could not be read.
pub(crate) enum Unread {
    /// The row is not a blob within the bound, or the database proved
    /// damaged reading it: a damaged value, which a writer replaces.
    Malformed,
    /// The database could not answer (busy, locked, I/O).
    Unavailable,
}

/// A table of values, and the column that names them.
struct Table {
    name: &'static str,
    key: &'static str,
}

/// The value stored under `key` in `table`, at most `max_bytes` long.
/// `Ok(None)`: no such value. One statement checks the value and reads it
/// (one snapshot): a value larger than allowed is never materialized.
fn get(
    connection: &Connection,
    table: &Table,
    key: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, Unread> {
    let query = format!(
        "SELECT CASE WHEN typeof(bytes) = 'blob' AND length(bytes) <= ?2 THEN bytes END \
         FROM {} WHERE {} = ?1",
        table.name, table.key
    );
    // The bound is on the stored frame, a few bytes over its content when the
    // content does not compress.
    let limit = usize::try_from(max_bytes)
        .ok()
        .map(zstd::zstd_safe::compress_bound)
        .and_then(|bound| i64::try_from(bound).ok())
        .unwrap_or(i64::MAX);
    match connection
        .query_row(&query, params![key, limit], |row| {
            row.get::<_, Option<Vec<u8>>>(0)
        })
        .optional()
    {
        Err(error) if invalid(&error) => Err(Unread::Malformed),
        Err(_) => Err(Unread::Unavailable),
        Ok(None) => Ok(None),
        Ok(Some(Some(stored))) => decompress(&stored, max_bytes).map(Some),
        Ok(Some(None)) => Err(Unread::Malformed),
    }
}

/// A value as stored: one zstd frame declaring its content size. Each value
/// keeps its own encoding and checksum inside; this only shrinks the
/// database (a change index or a projection compresses to about a third).
fn compress(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let _span = crate::perf::span("derived.compress");
    zstd::bulk::compress(bytes, 1)
}

/// The value of a stored frame of at most `max_bytes` declared bytes,
/// allocated to that size; anything else is a malformed value.
fn decompress(stored: &[u8], max_bytes: u64) -> Result<Vec<u8>, Unread> {
    let _span = crate::perf::span("derived.decompress");
    let size = match zstd::zstd_safe::get_frame_content_size(stored) {
        Ok(Some(size)) if size <= max_bytes => size,
        _ => return Err(Unread::Malformed),
    };
    let capacity = usize::try_from(size).map_err(|_| Unread::Malformed)?;
    match zstd::bulk::decompress(stored, capacity) {
        Ok(bytes) if bytes.len() == capacity => Ok(bytes),
        _ => Err(Unread::Malformed),
    }
}

#[cfg(test)]
mod tests;
