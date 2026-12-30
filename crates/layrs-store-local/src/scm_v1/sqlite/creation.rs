//! The making of a new database: staged beside its name, then published.
use super::schema_check::{schema_catalog, validate_schema};
use super::*;
use crate::scm_v1::schema::{PAGE_SIZE, SCHEMA_SQL, schema_checksum};
use rusqlite::{TransactionBehavior, params};
use std::io::ErrorKind;

/// Creates and durably publishes the one supported schema at a path that does
/// not exist.
///
/// The caller must hold the exclusive Store lock and have authenticated the
/// Store's `Initializing` FORMAT marker. Creation happens in the deterministic
/// path returned by [`staged_database_path`] in the final file's directory.
/// The baseline is committed, checkpointed, synced, and only then atomically
/// published without clobbering an existing final file. A retry removes and
/// durably recreates only this exact authenticated staging path. This function
/// never opens, upgrades, or replaces an existing final database.
pub(in crate::scm_v1) fn create_fresh(
    path: &Path,
    busy_timeout: Duration,
    store_id: &StoreId,
) -> Result<Connection> {
    let embedded = schema_checksum();
    if embedded != SCHEMA_CHECKSUM {
        return Err(ScmSchemaError::EmbeddedChecksumMismatch {
            published: SCHEMA_CHECKSUM.into(),
            actual: embedded,
        });
    }
    if path.exists() {
        return Err(ScmSchemaError::AlreadyExists(path.to_path_buf()));
    }
    let parent = path.parent().ok_or_else(|| {
        ScmSchemaError::InvalidMetadata("database path has no parent directory".into())
    })?;
    if !parent.is_dir() {
        return Err(ScmSchemaError::NotFound(parent.to_path_buf()));
    }

    let staged = staged_database_path(path)?;
    remove_staged_for_retry(&staged)?;
    let staged_file = create_new_file_no_follow(&staged)?;
    staged_file.sync_all()?;
    drop(staged_file);
    sync_directory(parent)?;

    let mut connection = open_guarded_writer(&staged)?;
    // The switch to WAL writes the header in a transaction that uses a
    // rollback journal unless the journal is off: kept in memory (the
    // guarded VFS opens no journal file), as SQLite moves from MEMORY to WAL
    // through OFF. A staged file: a crash only means a retry.
    let journal: String =
        connection.query_row("PRAGMA journal_mode = MEMORY", [], |row| row.get(0))?;
    require_pragma("journal_mode", "memory", journal.to_ascii_lowercase())?;
    // Only an empty database takes these. The vacuum mode returns the pages
    // a commit frees (retired inline packs, a dropped Room's rows) to the
    // file system.
    connection.pragma_update(None, "page_size", PAGE_SIZE)?;
    connection.pragma_update(None, "auto_vacuum", "FULL")?;
    configure_writer(&connection, busy_timeout)?;
    if !schema_catalog(&connection)?.0.is_empty() {
        return Err(ScmSchemaError::InvalidStagedDatabase {
            path: staged,
            reason: "exclusive staging file was not empty".into(),
        });
    }

    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute_batch(SCHEMA_SQL)?;
    transaction.execute(
        "INSERT INTO meta(singleton, magic, schema_version, schema_checksum, store_id)
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![
            SCHEMA_MAGIC,
            SCHEMA_VERSION,
            SCHEMA_CHECKSUM,
            store_id.as_str()
        ],
    )?;
    transaction.pragma_update(None, "application_id", APPLICATION_ID)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()?;
    validate_schema(&connection, &staged)?;
    validate_writer_pragmas(&connection, busy_timeout)?;
    checkpoint(&connection, &staged)?;
    drop(connection);
    require_clean_stage_sidecars(&staged)?;

    let staged_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&staged)?;
    staged_file.sync_all()?;
    drop(staged_file);
    sync_directory(parent)?;
    publish_no_clobber(&staged, path)?;
    sync_directory(parent)?;
    remove_regular_staged_file(&staged)?;
    sync_directory(parent)?;
    open_existing(path, busy_timeout)
}

/// Deterministic, same-directory path reserved for fresh SQLite bootstrap.
pub(super) fn staged_database_path(final_path: &Path) -> Result<PathBuf> {
    let parent = final_path.parent().ok_or_else(|| {
        ScmSchemaError::InvalidMetadata("database path has no parent directory".into())
    })?;
    let name = final_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            ScmSchemaError::InvalidMetadata(format!(
                "database filename is not valid UTF-8: {}",
                final_path.display()
            ))
        })?;
    Ok(parent.join(format!(".{name}.initializing")))
}

pub(super) fn remove_staged_for_retry(staged: &Path) -> Result<()> {
    for candidate in [
        staged.to_path_buf(),
        sidecar_path(staged, "-wal"),
        sidecar_path(staged, "-shm"),
        sidecar_path(staged, "-journal"),
    ] {
        remove_regular_staged_file(&candidate)?;
    }
    let parent = staged.parent().ok_or_else(|| {
        ScmSchemaError::InvalidMetadata("staged database has no parent directory".into())
    })?;
    sync_directory(parent)?;
    Ok(())
}

pub(super) fn remove_regular_staged_file(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
            fs::remove_file(path)?;
            Ok(())
        }
        Ok(_) => Err(ScmSchemaError::InvalidStagedDatabase {
            path: path.to_path_buf(),
            reason: "expected a regular non-link file".into(),
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn require_clean_stage_sidecars(staged: &Path) -> Result<()> {
    for sidecar in [sidecar_path(staged, "-wal"), sidecar_path(staged, "-shm")] {
        match fs::symlink_metadata(&sidecar) {
            Ok(metadata)
                if metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && metadata.len() == 0 =>
            {
                fs::remove_file(&sidecar)?;
            }
            Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => {
                return Err(ScmSchemaError::InvalidStagedDatabase {
                    path: sidecar,
                    reason: "checkpoint left a non-empty SQLite sidecar".into(),
                });
            }
            Ok(_) => {
                return Err(ScmSchemaError::InvalidStagedDatabase {
                    path: sidecar,
                    reason: "SQLite sidecar is not a regular non-link file".into(),
                });
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn publish_no_clobber(staged: &Path, final_path: &Path) -> Result<()> {
    match fs::hard_link(staged, final_path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            Err(ScmSchemaError::AlreadyExists(final_path.to_path_buf()))
        }
        Err(error) => Err(error.into()),
    }
}
