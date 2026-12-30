//! The format marker, the schema and SQLite's own checks.
use super::*;
use crate::scm_v1::schema::{
    REQUIRED_TABLES, SCHEMA_CHECKSUM, SCHEMA_FINGERPRINT, SCHEMA_MAGIC, SCHEMA_VERSION,
};
use FsckFindingCode::{
    ForeignKeyViolation, FormatInvalid, SchemaFingerprintMismatch, SchemaMetadataMismatch,
    SqliteIntegrityFailure, StoreIdMismatch,
};

impl Context<'_> {
    pub(super) fn check_format(&mut self) -> Checked {
        let path = self.audit.layout().format_path().to_path_buf();
        let file = open_read_no_follow(&path)?;
        if !file.metadata()?.is_file() {
            self.finding(FsckFinding::new(FormatInvalid, "FORMAT is not a regular file").at(path));
            return Ok(());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FORMAT_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FORMAT_BYTES {
            return Err(self.stop("FORMAT is too large to be read"));
        }
        let marker: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|error| FsckError::Native(format!("FORMAT is not valid JSON: {error}")))?;
        let canonical = canonical_json(&marker)
            .map_err(|error| FsckError::Native(format!("FORMAT is not canonical: {error}")))?;
        if canonical != bytes {
            self.finding(
                FsckFinding::new(FormatInvalid, "FORMAT marker is not exact canonical JSON")
                    .at(&path),
            );
        }
        let store_id = self.audit.store_id();
        if marker.get("storeId").and_then(serde_json::Value::as_str) != Some(store_id.as_str()) {
            self.finding(
                FsckFinding::new(
                    StoreIdMismatch,
                    "FORMAT StoreId differs from the audit capability",
                )
                .at(path),
            );
        }
        if sqlite::validate_store_identity(self.connection, store_id).is_err() {
            self.finding(
                FsckFinding::new(
                    StoreIdMismatch,
                    "the database does not name the FORMAT Store",
                )
                .entity(store_id.to_string()),
            );
        }
        Ok(())
    }

    pub(super) fn check_schema(&mut self) {
        let meta = self.connection.query_row(
            "SELECT magic, schema_version, schema_checksum FROM meta WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        );
        let problem = match meta {
            Ok((magic, version, checksum)) => (magic != SCHEMA_MAGIC
                || version != SCHEMA_VERSION
                || checksum != SCHEMA_CHECKSUM)
                .then(|| {
                    format!("meta mismatch: magic={magic}, version={version}, checksum={checksum}")
                }),
            Err(error) => Some(format!("meta cannot be read: {error}")),
        };
        if let Some(problem) = problem {
            self.finding(FsckFinding::new(SchemaMetadataMismatch, problem));
        }
        let problem = match sqlite::schema_fingerprint(self.connection) {
            Ok(actual) => (actual != SCHEMA_FINGERPRINT).then(|| {
                let expected = SCHEMA_FINGERPRINT.into();
                sqlite::ScmSchemaError::SchemaFingerprintMismatch { expected, actual }.to_string()
            }),
            Err(error) => Some(format!("schema fingerprint failed: {error}")),
        };
        if let Some(problem) = problem {
            self.finding(FsckFinding::new(SchemaFingerprintMismatch, problem));
        }
    }

    pub(super) fn has_required_tables(&self) -> bool {
        let tables = self
            .connection
            .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<HashSet<_>>>()
            });
        tables.is_ok_and(|tables| REQUIRED_TABLES.iter().all(|table| tables.contains(*table)))
    }

    pub(super) fn check_sqlite_integrity(&mut self) {
        self.pragma("PRAGMA integrity_check", SqliteIntegrityFailure, |row| {
            let problem: String = row.get(0)?;
            Ok((problem != "ok").then(|| FsckFinding::new(SqliteIntegrityFailure, problem)))
        });
    }

    pub(super) fn check_foreign_keys(&mut self) {
        self.pragma("PRAGMA foreign_key_check", ForeignKeyViolation, |row| {
            let (table, parent): (String, String) = (row.get(0)?, row.get(2)?);
            // A WITHOUT ROWID table reports no rowid.
            let rowid: Option<i64> = row.get(1)?;
            let rowid = rowid.map_or_else(|| "-".to_owned(), |rowid| rowid.to_string());
            let constraint: i64 = row.get(3)?;
            let message = format!("references {parent}, foreign-key index {constraint}");
            Ok(Some(
                FsckFinding::new(ForeignKeyViolation, message).entity(format!("{table}:{rowid}")),
            ))
        });
    }

    /// Runs a check of SQLite's: each row may give a finding, and a failure to
    /// run is one of `code`.
    fn pragma(
        &mut self,
        sql: &str,
        code: FsckFindingCode,
        finding: impl Fn(&rusqlite::Row) -> rusqlite::Result<Option<FsckFinding>>,
    ) {
        let connection = self.connection;
        let checked = connection.prepare(sql).and_then(|mut statement| {
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                if let Some(finding) = finding(row)? {
                    self.finding(finding);
                }
            }
            Ok(())
        });
        if let Err(error) = checked {
            self.finding(FsckFinding::new(code, error.to_string()));
        }
    }
}
