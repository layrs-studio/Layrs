//! Connections to the SQLite database of a native SCM Store.

use super::guarded_vfs;
use super::schema::{SCHEMA_CHECKSUM, SCHEMA_MAGIC, SCHEMA_VERSION};
use crate::layout::{create_new_file_no_follow, sync_directory};
use layrs_core::scm::StoreId;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

mod creation;
mod error;
mod linked_names;
mod schema_check;

pub(super) use creation::create_fresh;
use creation::{remove_staged_for_retry, staged_database_path};
pub use error::{Result, ScmSchemaError};
use linked_names::take_back_linked_names;
pub(super) use schema_check::schema_fingerprint;
use schema_check::{validate_schema_once, verify_persistent_wal};

const APPLICATION_ID: u32 = 0x4c59_5253;
/// How much of a database file is read through a memory map: a new connection
/// otherwise pays one system call per page it touches.
const MMAP_BYTES: i64 = 256 * 1024 * 1024;

/// Opens an existing native SCM database for writes without creating or
/// migrating anything.
pub fn open_existing(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    require_existing_file(path)?;
    // A creation interrupted after publishing leaves the staged name as a
    // second link to the database, which the guarded VFS refuses to write.
    let staged = staged_database_path(path)?;
    if fs::symlink_metadata(&staged).is_ok() {
        remove_staged_for_retry(&staged)?;
    }
    let connection = open_guarded_writer(path)?;
    configure_common(&connection, busy_timeout)?;
    validate_schema_once(&connection, path)?;
    configure_writer(&connection, busy_timeout)?;
    validate_writer_pragmas(&connection, busy_timeout)?;
    // Admission reads many rows; writes still go through the WAL.
    connection.pragma_update(None, "mmap_size", MMAP_BYTES)?;
    Ok(connection)
}

/// Verifies that the database is the one of the Store its FORMAT marker names.
pub(crate) fn validate_store_identity(connection: &Connection, store_id: &StoreId) -> Result<()> {
    let bound: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM meta WHERE store_id = ?1)",
        [store_id.as_str()],
        |row| row.get(0),
    )?;
    if bound {
        Ok(())
    } else {
        Err(ScmSchemaError::InvalidMetadata(format!(
            "the database is not that of the FORMAT Store {store_id}"
        )))
    }
}

/// Opens an existing validated database for an exclusively locked writer
/// without creating schema or changing persistent
/// pragmas. `busy_timeout` and `foreign_keys` are connection-local settings.
///
/// The caller must already hold the native Store's exclusive lock. SQLite may
/// maintain its normal WAL sidecars when the returned connection is used.
pub(crate) fn open_writer_existing_no_mutation(
    path: &Path,
    busy_timeout: Duration,
    store_id: &StoreId,
    durability: WriterDurability,
) -> Result<Connection> {
    // Validate through the immutable reader before constructing the writer.
    // A normal WAL-mode read would create `-wal`/`-shm` sidecars merely by
    // inspecting schema; the writer connection is therefore returned before
    // issuing any SQL against it.
    let reader = open_read_only(path, busy_timeout)?;
    validate_store_identity(&reader, store_id)?;
    drop(reader);
    let connection = open_guarded_writer(path)?;
    connection.busy_timeout(busy_timeout)?;
    configure_session_writer(&connection, durability)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    // How pages are read, never how they are written or flushed: mapped reads
    // of the database file (as every other connection of a Store), and room
    // for the pages a batch changes. SQLite's default of 2 MiB wrote the
    // changed pages of a large batch to the WAL and read them back, over and
    // over.
    connection.pragma_update(None, "mmap_size", MMAP_BYTES)?;
    connection.pragma_update(None, "cache_size", -64 * 1024)?;
    Ok(connection)
}

/// The session settings of a writer on an exclusively locked Store, beside
/// those of `open_guarded_writer`. All are connection-local; none changes the
/// database file.
///
/// - Durability (`WriterDurability`): `synchronous=FULL` (each COMMIT flushes
///   the WAL) for every writer, except a session that ends with `finish_writer`
///   on every successful path: `synchronous=NORMAL`, a COMMIT appends to the
///   WAL without flushing it, and the session's durability point is that
///   checked checkpoint, which flushes the WAL, copies it into the database and
///   flushes the database before the session reports success. Nothing that
///   depends on a commit happens between it and that checkpoint, so a power
///   loss there equals one just before the commit, which recovery covers.
/// - A persistent WAL truncated to zero bytes (`journal_size_limit=0`) at
///   every checkpoint and close: no `-wal` file is created and deleted per
///   session. Readers already accept an empty WAL.
///
/// Measured on a fast-forward Room merge (three sessions): a commit costs
/// 1.5–2.5 ms instead of 3.5–6 ms; the checkpoint is unchanged.
fn configure_session_writer(connection: &Connection, durability: WriterDurability) -> Result<()> {
    connection.pragma_update(
        None,
        "synchronous",
        match durability {
            WriterDurability::EachCommit => "FULL",
            WriterDurability::CheckedFinish => "NORMAL",
        },
    )?;
    connection.pragma_update(None, "journal_size_limit", 0)?;
    let mut persist: std::os::raw::c_int = 1;
    // SAFETY: the handle belongs to this open connection, "main" names its
    // database, and SQLITE_FCNTL_PERSIST_WAL reads and writes one int
    // through the pointer, which outlives the call.
    let code = unsafe {
        rusqlite::ffi::sqlite3_file_control(
            connection.handle(),
            c"main".as_ptr(),
            rusqlite::ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut persist).cast(),
        )
    };
    if code != rusqlite::ffi::SQLITE_OK {
        return Err(ScmSchemaError::InvalidMetadata(format!(
            "SQLite refused a persistent WAL (code {code})"
        )));
    }
    Ok(())
}

/// When a writer's commits become durable (`configure_session_writer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriterDurability {
    /// At each COMMIT (`synchronous=FULL`).
    EachCommit,
    /// At `finish_writer`, which every successful path of the session must
    /// call before acting on its commits (`synchronous=NORMAL`).
    CheckedFinish,
}

/// Ends a writer session: the checked durability point of every commit it
/// made (`configure_session_writer`). A `TRUNCATE` checkpoint flushes the
/// WAL, copies every frame into the database, flushes it and empties the
/// WAL; it must report no busy reader and every frame copied, the close
/// must succeed, and no frame may remain. Only then may the caller act on
/// the commits (touch a checkout, acknowledge).
pub(crate) fn finish_writer(connection: Connection, path: &Path) -> Result<()> {
    let _span = crate::perf::span("sqlite.finish_writer");
    let checkpointed = checkpoint(&connection, path);
    connection.close().map_err(|(_, error)| error)?;
    checkpointed?;
    refuse_uncheckpointed_wal(path)
}

/// Copies every frame of the WAL into the database at `path`, flushes it and
/// empties the WAL; refused while a reader is in the way or a frame is left.
fn checkpoint(connection: &Connection, path: &Path) -> Result<()> {
    let (busy, frames, copied): (i64, i64, i64) =
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if busy == 0 && frames == copied {
        Ok(())
    } else {
        Err(uncheckpointed_wal(path))
    }
}

/// Opens an existing database read-only. Missing files and foreign
/// databases are refused; this function never creates schema, directories, or
/// WAL sidecars and never checkpoints. The caller must hold the store's read
/// lock so no writer can appear between the WAL check and immutable open. A
/// non-empty WAL is refused. Because immutable SQLite reports connection-local
/// `journal_mode=delete`, persistent WAL is verified directly from the
/// database header instead of issuing a mutating PRAGMA.
pub fn open_read_only(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    let connection = open_audit_read_only(path, busy_timeout)?;
    verify_persistent_wal(path)?;
    connection.pragma_update(None, "mmap_size", MMAP_BYTES)?;
    validate_schema_once(&connection, path)?;
    let synchronous: u32 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    require_pragma("synchronous", "2", synchronous.to_string())?;
    Ok(connection)
}

/// Opens raw SQLite metadata for audit without trusting or validating the SCM
/// schema. The immutable URI prevents SQLite from creating sidecars or
/// checkpointing. A non-empty WAL is refused before SQLite is opened so audit
/// callers can report the unsafe snapshot as a typed finding.
pub(crate) fn open_audit_read_only(path: &Path, busy_timeout: Duration) -> Result<Connection> {
    require_existing_file(path)?;
    refuse_uncheckpointed_wal(path)?;
    let uri = immutable_file_uri(path)?;
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    connection.busy_timeout(busy_timeout)?;
    Ok(connection)
}

fn refuse_uncheckpointed_wal(path: &Path) -> Result<()> {
    if has_uncheckpointed_wal(path)? {
        return Err(uncheckpointed_wal(path));
    }
    Ok(())
}

fn uncheckpointed_wal(path: &Path) -> ScmSchemaError {
    ScmSchemaError::UncheckpointedWal(sidecar_path(path, "-wal"))
}

pub(crate) fn has_uncheckpointed_wal(path: &Path) -> Result<bool> {
    let wal_path = sidecar_path(path, "-wal");
    Ok(wal_path.is_file() && fs::metadata(&wal_path)?.len() > 0)
}

/// Folds a WAL left by a writer that died before closing back into the
/// database. SQLite replays committed frames and discards a torn tail, exactly
/// as it would for the next writer. The caller must hold the Store's exclusive
/// lock, so no live connection can own those frames.
pub(crate) fn checkpoint_orphaned_wal(path: &Path, busy_timeout: Duration) -> Result<()> {
    require_existing_file(path)?;
    verify_persistent_wal(path)?;
    let connection = open_guarded_writer(path)?;
    connection.busy_timeout(busy_timeout)?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    checkpoint(&connection, path)?;
    drop(connection);
    refuse_uncheckpointed_wal(path)
}

/// Opens the Store's database for a writer through the guarded VFS: it opens
/// the database and its `-wal` only, each a regular file with a single link
/// (checked on the handle SQLite opened, on Windows), and never sees a rollback
/// journal, so a journal planted beside the database is never replayed (nor the
/// super-journal it names deleted). The connection takes
/// `locking_mode=EXCLUSIVE` before its first read, so its WAL index lives in
/// its memory and no `-shm` is ever opened (SQLite opens one through the file's
/// methods, which the VFS does not see). Every writer holds the Store's
/// exclusive lock; readers open the database `immutable=1` and take no SQLite
/// lock.
///
/// Always `SQLITE_OPEN_NOFOLLOW`: SQLite refuses a path whose resolution
/// follows a link. A database or `-wal` name with another link (a hard-link
/// backup) is first given a file of its own (`take_back_linked_names`).
fn open_guarded_writer(path: &Path) -> Result<Connection> {
    if !guarded_vfs::register() {
        return Err(ScmSchemaError::InvalidMetadata(
            "the guarded SQLite VFS is unavailable".into(),
        ));
    }
    take_back_linked_names(path)?;
    let connection = Connection::open_with_flags_and_vfs(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        guarded_vfs::MAIN_AND_WAL,
    )?;
    let mode: String =
        connection.query_row("PRAGMA locking_mode = EXCLUSIVE", [], |row| row.get(0))?;
    require_pragma("locking_mode", "exclusive", mode.to_ascii_lowercase())?;
    Ok(connection)
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn immutable_file_uri(path: &Path) -> Result<String> {
    // The canonical form of a Store's database path, resolved once per
    // process (its Store root is pinned and its identity checked by every
    // session that uses the connection).
    static URIS: LazyLock<Mutex<HashMap<PathBuf, String>>> = LazyLock::new(Mutex::default);
    if let Some(uri) = URIS.lock().ok().and_then(|map| map.get(path).cloned()) {
        return Ok(uri);
    }
    let uri = immutable_file_uri_uncached(path)?;
    if let Ok(mut map) = URIS.lock() {
        map.insert(path.to_path_buf(), uri.clone());
    }
    Ok(uri)
}

fn immutable_file_uri_uncached(path: &Path) -> Result<String> {
    let canonical = fs::canonicalize(path)?;
    let canonical = canonical.to_str().ok_or_else(|| {
        ScmSchemaError::InvalidMetadata(format!(
            "SQLite path is not valid UTF-8: {}",
            canonical.display()
        ))
    })?;
    let normalized = if cfg!(windows) {
        let slashed = canonical.replace('\\', "/");
        if let Some(rest) = slashed.strip_prefix("//?/UNC/") {
            // An empty authority: SQLite refuses one that names a server.
            format!("////{rest}")
        } else if let Some(rest) = slashed.strip_prefix("//?/") {
            rest.to_owned()
        } else {
            slashed
        }
    } else {
        // A backslash is a letter of a name.
        canonical.to_owned()
    };
    let mut uri = String::with_capacity(normalized.len() + 24);
    uri.push_str("file:");
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in normalized.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    uri.push_str("?immutable=1");
    Ok(uri)
}

fn require_existing_file(path: &Path) -> Result<()> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(ScmSchemaError::NotFound(path.to_path_buf())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Err(ScmSchemaError::NotFound(path.to_path_buf()))
        }
        Err(error) => Err(error.into()),
    }
}

fn configure_common(connection: &Connection, busy_timeout: Duration) -> Result<()> {
    connection.busy_timeout(busy_timeout)?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    let foreign_keys: u32 =
        connection.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    require_pragma("foreign_keys", "1", foreign_keys.to_string())
}

fn configure_writer(connection: &Connection, busy_timeout: Duration) -> Result<()> {
    configure_common(connection, busy_timeout)?;
    let journal_mode: String =
        connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
    require_pragma("journal_mode", "wal", journal_mode.to_ascii_lowercase())?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok(())
}

fn validate_writer_pragmas(connection: &Connection, busy_timeout: Duration) -> Result<()> {
    let foreign_keys: u32 =
        connection.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    require_pragma("foreign_keys", "1", foreign_keys.to_string())?;
    let journal_mode: String =
        connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
    require_pragma("journal_mode", "wal", journal_mode.to_ascii_lowercase())?;
    let synchronous: u32 = connection.pragma_query_value(None, "synchronous", |row| row.get(0))?;
    require_pragma("synchronous", "2", synchronous.to_string())?;
    let actual_timeout: u64 =
        connection.pragma_query_value(None, "busy_timeout", |row| row.get(0))?;
    let expected_timeout = u64::try_from(busy_timeout.as_millis()).map_err(|_| {
        ScmSchemaError::InvalidMetadata("busy timeout exceeds u64 milliseconds".into())
    })?;
    require_pragma(
        "busy_timeout",
        &expected_timeout.to_string(),
        actual_timeout.to_string(),
    )
}

fn require_pragma(name: &'static str, expected: &str, actual: String) -> Result<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(ScmSchemaError::PragmaMismatch {
            name,
            expected: expected.into(),
            actual,
        })
    }
}

#[cfg(test)]
mod tests;
