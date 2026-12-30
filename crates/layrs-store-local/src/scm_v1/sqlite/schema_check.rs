//! Whether a database holds the schema of this Store format: checked once per
//! version of its file.
use super::*;
use crate::scm_v1::schema::{REQUIRED_TABLES, SCHEMA_FINGERPRINT};
use std::collections::BTreeSet;
use std::io::Read;
use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

/// The length and modification time of a database file.
type FileVersion = (u64, Option<SystemTime>);
/// The version of each database file a check last passed for, one entry per
/// path: a new version replaces the old one, so a long-lived process keeps one
/// entry per Store, not one per commit.
type FileVersions = LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<Option<FileVersion>>>>>>;

fn current_version(path: &Path) -> Option<FileVersion> {
    fs::metadata(path)
        .ok()
        .map(|metadata| (metadata.len(), metadata.modified().ok()))
}

/// Runs `check` unless it last passed for this very version of `path`.
/// Openings of the same file wait for a running check rather than repeat it.
fn once_per_version(
    versions: &FileVersions,
    path: &Path,
    check: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let passed = Arc::clone(
        versions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.to_path_buf())
            .or_default(),
    );
    let mut passed = passed.lock().unwrap_or_else(PoisonError::into_inner);
    let version = current_version(path);
    if version.is_none() || *passed != version {
        check()?;
        *passed = version;
    }
    Ok(())
}

pub(super) fn verify_persistent_wal(path: &Path) -> Result<()> {
    // The header's journal-mode bytes only change with the file.
    static VERIFIED: FileVersions = LazyLock::new(Mutex::default);
    once_per_version(&VERIFIED, path, || {
        let mut header = [0_u8; 20];
        fs::File::open(path)?.read_exact(&mut header)?;
        let wal = header.starts_with(b"SQLite format 3\0") && header[18..20] == [2, 2];
        let actual = if wal { "wal" } else { "not-wal" };
        require_pragma("journal_mode", "wal", actual.into())
    })
}

/// `validate_schema` once per database file state (path, length, last
/// write): the schema only changes through a write, which moves both. A
/// read-only opening of an unchanged file needs no new fingerprint.
pub(super) fn validate_schema_once(connection: &Connection, path: &Path) -> Result<()> {
    static VALIDATED: FileVersions = LazyLock::new(Mutex::default);
    once_per_version(&VALIDATED, path, || {
        let _span = crate::perf::span("sqlite.validate_schema");
        validate_schema(connection, path)
    })
}

pub(super) fn validate_schema(connection: &Connection, path: &Path) -> Result<()> {
    let (tables, fingerprint) = schema_catalog(connection)?;
    if !tables.iter().any(|table| table == "meta") {
        return Err(ScmSchemaError::ForeignDatabase {
            path: path.to_path_buf(),
            tables,
        });
    }
    validate_required_tables(&tables)?;
    if fingerprint != SCHEMA_FINGERPRINT {
        return Err(ScmSchemaError::SchemaFingerprintMismatch {
            expected: SCHEMA_FINGERPRINT.into(),
            actual: fingerprint,
        });
    }

    let meta_count: u32 =
        connection.query_row("SELECT COUNT(*) FROM meta", [], |row| row.get(0))?;
    if meta_count != 1 {
        return Err(ScmSchemaError::InvalidMetadata(format!(
            "meta must contain exactly one row, found {meta_count}"
        )));
    }
    let (magic, version, checksum): (String, u32, String) = connection.query_row(
        "SELECT magic, schema_version, schema_checksum FROM meta WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if magic != SCHEMA_MAGIC {
        return Err(ScmSchemaError::MagicMismatch {
            expected: SCHEMA_MAGIC.into(),
            actual: magic,
        });
    }
    if version != SCHEMA_VERSION {
        return Err(ScmSchemaError::UnsupportedSchema {
            found: version,
            supported: SCHEMA_VERSION,
        });
    }
    if checksum != SCHEMA_CHECKSUM {
        return Err(ScmSchemaError::ChecksumMismatch {
            expected: SCHEMA_CHECKSUM.into(),
            actual: checksum,
        });
    }

    let application_id: u32 =
        connection.pragma_query_value(None, "application_id", |row| row.get(0))?;
    require_pragma(
        "application_id",
        &APPLICATION_ID.to_string(),
        application_id.to_string(),
    )?;
    let user_version: u32 =
        connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if user_version != SCHEMA_VERSION {
        return Err(ScmSchemaError::UnsupportedSchema {
            found: user_version,
            supported: SCHEMA_VERSION,
        });
    }
    Ok(())
}

fn validate_required_tables(actual: &[String]) -> Result<()> {
    let expected: BTreeSet<_> = REQUIRED_TABLES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let actual: BTreeSet<_> = actual.iter().cloned().collect();
    let missing_tables = expected.difference(&actual).cloned().collect::<Vec<_>>();
    let unexpected_tables = actual.difference(&expected).cloned().collect::<Vec<_>>();
    if missing_tables.is_empty() && unexpected_tables.is_empty() {
        Ok(())
    } else {
        Err(ScmSchemaError::SchemaStructureMismatch {
            missing_tables,
            unexpected_tables,
        })
    }
}

/// Fingerprints the real ordered SQLite catalog, not just the metadata claim.
pub(in crate::scm_v1) fn schema_fingerprint(connection: &Connection) -> Result<String> {
    Ok(schema_catalog(connection)?.1)
}

/// The table names, in order, and the fingerprint of the SQLite catalog.
pub(super) fn schema_catalog(connection: &Connection) -> Result<(Vec<String>, String)> {
    let mut statement = connection.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_schema \
         WHERE type IN ('table', 'index', 'trigger', 'view') \
           AND name NOT LIKE 'sqlite_%' \
         ORDER BY type, name",
    )?;
    let mut rows = statement.query([])?;
    let mut tables = Vec::new();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"layrs-sqlite-schema-v1");
    hasher.update(&[0]);
    while let Some(row) = rows.next()? {
        for index in 0..4 {
            let value: Option<String> = row.get(index)?;
            match value {
                Some(value) => {
                    hasher.update(&(value.len() as u64).to_le_bytes());
                    hasher.update(value.as_bytes());
                }
                None => {
                    hasher.update(&u64::MAX.to_le_bytes());
                }
            }
        }
        if row.get_ref(0)?.as_str() == Ok("table") {
            tables.push(row.get(1)?);
        }
    }
    Ok((tables, hasher.finalize().to_hex().to_string()))
}
