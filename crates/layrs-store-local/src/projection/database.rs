use super::*;
use rusqlite::{Connection, OpenFlags, params};
const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// The one private schema this Layrs creates and reads. A member of a family
/// has the tables of `retention::SQL` besides those of a checkout alone.
/// Development versions of Layrs used the numbers up to 11.
pub(super) const SCHEMA_VERSION: u32 = 12;
pub(super) const SQL: &str = r#"
CREATE TABLE projection_meta(singleton INTEGER PRIMARY KEY CHECK(singleton=1),identity BLOB NOT NULL) STRICT;
CREATE TABLE projection_snapshots(generation INTEGER PRIMARY KEY CHECK(generation>=0),digest TEXT NOT NULL UNIQUE,parent_digest TEXT,payload BLOB NOT NULL CHECK(length(payload)<=67108864),FOREIGN KEY(parent_digest) REFERENCES projection_snapshots(digest) ON DELETE RESTRICT) STRICT;
CREATE TABLE projection_head(singleton INTEGER PRIMARY KEY CHECK(singleton=1),generation INTEGER NOT NULL REFERENCES projection_snapshots(generation) ON DELETE RESTRICT) STRICT;
CREATE TABLE projection_install(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=67108864)) STRICT;
CREATE TABLE projection_refresh_pending(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=67108864)) STRICT;
CREATE TABLE projection_refresh_history(generation INTEGER PRIMARY KEY REFERENCES projection_snapshots(generation) ON DELETE RESTRICT,payload BLOB NOT NULL CHECK(length(payload)<=67108864)) STRICT;
CREATE TABLE projection_capture_chunks(file_id TEXT NOT NULL CHECK(length(file_id)=71),ordinal INTEGER NOT NULL CHECK(ordinal>=0 AND ordinal<1024),chunk_id TEXT NOT NULL CHECK(length(chunk_id)=71),bytes BLOB NOT NULL CHECK(length(bytes)<=1048576),PRIMARY KEY(file_id,ordinal)) STRICT;
CREATE TABLE projection_captures(sequence INTEGER PRIMARY KEY CHECK(sequence>0),digest TEXT NOT NULL UNIQUE CHECK(length(digest)=71),projection_generation INTEGER NOT NULL REFERENCES projection_snapshots(generation) ON DELETE RESTRICT,payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
CREATE TABLE projection_publication_pending(singleton INTEGER PRIMARY KEY CHECK(singleton=1),sequence INTEGER NOT NULL UNIQUE REFERENCES projection_captures(sequence) ON DELETE RESTRICT,projection_generation INTEGER NOT NULL REFERENCES projection_snapshots(generation) ON DELETE RESTRICT,projection_digest TEXT NOT NULL CHECK(length(projection_digest)=64),capture_digest TEXT NOT NULL CHECK(length(capture_digest)=71),request_digest TEXT NOT NULL CHECK(length(request_digest)=71),request_bytes BLOB NOT NULL CHECK(length(request_bytes)<=25165824),receipt_digest TEXT CHECK(length(receipt_digest)=71),receipt_bytes BLOB CHECK(length(receipt_bytes)<=25165824),CHECK((receipt_digest IS NULL)=(receipt_bytes IS NULL))) STRICT;
CREATE TABLE projection_publications(sequence INTEGER PRIMARY KEY REFERENCES projection_captures(sequence) ON DELETE RESTRICT,request_digest TEXT NOT NULL CHECK(length(request_digest)=71),receipt_digest TEXT NOT NULL CHECK(length(receipt_digest)=71),receipt_bytes BLOB NOT NULL CHECK(length(receipt_bytes)<=25165824),next_snapshot BLOB CHECK(length(next_snapshot)<=67108864),projection_generation INTEGER NOT NULL REFERENCES projection_snapshots(generation) ON DELETE RESTRICT,projection_digest TEXT NOT NULL CHECK(length(projection_digest)=64),after_state BLOB NOT NULL CHECK(length(after_state)<=68157440)) STRICT;
CREATE TABLE projection_namespace_pending(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
CREATE TABLE projection_namespace_operations(preview_digest TEXT PRIMARY KEY CHECK(length(preview_digest)=71),capture_sequence INTEGER NOT NULL REFERENCES projection_captures(sequence) ON DELETE RESTRICT,payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
CREATE TABLE projection_restore_pending(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
CREATE TABLE projection_restore_history(operation_id TEXT PRIMARY KEY,capture_sequence INTEGER NOT NULL REFERENCES projection_captures(sequence) ON DELETE RESTRICT,payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
CREATE TABLE projection_rebase_pending(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=67108864)) STRICT;
CREATE TABLE projection_rebase_history(operation_id TEXT PRIMARY KEY,generation INTEGER NOT NULL UNIQUE REFERENCES projection_snapshots(generation) ON DELETE RESTRICT,capture_sequence INTEGER NOT NULL REFERENCES projection_captures(sequence) ON DELETE RESTRICT,payload BLOB NOT NULL CHECK(length(payload)<=67108864)) STRICT;
CREATE TABLE projection_rebase_previews(singleton INTEGER PRIMARY KEY CHECK(singleton=1),payload BLOB NOT NULL CHECK(length(payload)<=8388608)) STRICT;
"#;
fn create_schema(c: &Connection, shared: bool) -> Result<()> {
    c.execute_batch(SQL)?;
    c.execute_batch(selection::SQL)?;
    if shared {
        c.execute_batch(retention::SQL)?;
    }
    c.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}
pub(super) fn connect(path: &Path, write: bool) -> Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let c = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(2))?;
    c.execute_batch("PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF;")?;
    if write {
        c.execute_batch("PRAGMA synchronous=FULL;")?;
    }
    Ok(c)
}
pub(super) fn readonly_rollback(error: &ProjectionStoreError) -> bool {
    matches!(error, ProjectionStoreError::Database(rusqlite::Error::SqliteFailure(code,_)) if code.extended_code == rusqlite::ffi::SQLITE_READONLY_ROLLBACK)
}

/// Caller holds the validated owner's exclusive lock (and, for GC, the family
/// exclusive lifecycle). Only SQLite's typed hot-journal error permits one RW retry.
pub(super) fn read_owner_with_recovery(
    path: &Path,
    marker: &format::Marker,
    pin: &super::file::DatabasePin,
) -> Result<Connection> {
    let read = || -> Result<Connection> {
        let c = connect(path, false)?;
        validate(&c, marker)?;
        pin.verify(path)?;
        Ok(c)
    };
    match read() {
        Err(error) if readonly_rollback(&error) => {
            pin.verify(path)?;
            let c = connect(path, true)?;
            validate(&c, marker)?;
            pin.verify(path)?;
            drop(c);
            read()
        }
        result => result,
    }
}

/// Family maintenance cannot know whether an owner is ordinary until its full
/// private validation succeeds. A hot journal therefore blocks reclamation;
/// explicit ordinary recovery remains available through the existing opener.
pub(super) fn read_owner_readonly(
    path: &Path,
    marker: &format::Marker,
    pin: &super::file::DatabasePin,
) -> Result<Connection> {
    let c = connect(path, false)?;
    validate(&c, marker)?;
    pin.verify(path)?;
    Ok(c)
}
pub(super) fn schema(c: &Connection) -> Result<Vec<(String, String, String)>> {
    let (count,bytes):(u64,u64)=c.query_row("SELECT COUNT(*),COALESCE(SUM(length(sql)),0) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",[],|r|Ok((r.get(0)?,r.get(1)?)))?;
    if count > 64 || bytes > 64 * 1024 {
        return Err(invalid("projection schema exceeds validation budget"));
    }
    let mut s = c.prepare(
        "SELECT type,name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%' ORDER BY type,name",
    )?;
    Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
/// Refuse the private schema of another Layrs. Operations repeat this fence on
/// every access. Reclamation validates each owner's exact schema, so an owner
/// this build cannot interpret never looks unreferenced.
pub(super) fn require_known_schema(c: &Connection) -> Result<()> {
    let version: u32 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(invalid(
            "projection schema is newer than this Layrs; ordinary access refused",
        ));
    }
    if version != 0 && version < SCHEMA_VERSION {
        return Err(invalid(
            "projection schema is of an earlier Layrs, and nothing was changed: publish the work \
             of this partial checkout with the Layrs that made it, then make a new one with this \
             Layrs",
        ));
    }
    Ok(())
}

/// Check only the existing schema/version/bounds and exact stored FORMAT bytes.
/// Success does not validate bootstrap/history, selection, foreign keys, or
/// readiness; every caller still needs its complete validator.
pub(super) fn validate_schema_identity(c: &Connection, marker: &format::Marker) -> Result<()> {
    require_known_schema(c)?;
    let reference = Connection::open_in_memory()?;
    create_schema(&reference, marker.shared.is_some())?;
    if schema(c)? != schema(&reference)? {
        return Err(invalid(
            "projection schema mismatch: the private database is incomplete or altered",
        ));
    }
    let length: u64 = c.query_row(
        "SELECT length(identity) FROM projection_meta WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    if length > 64 * 1024 {
        return Err(invalid("projection identity exceeds limit"));
    }
    let (count, bytes): (u64, Vec<u8>) =
        c.query_row("SELECT COUNT(*),identity FROM projection_meta", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    if count != 1 || bytes != marker.bytes()? {
        return Err(invalid("projection identity differs from FORMAT"));
    }
    Ok(())
}

pub(super) fn validate(c: &Connection, marker: &format::Marker) -> Result<()> {
    validate_schema_identity(c, marker)?;
    let initial: String = c.query_row(
        "SELECT digest FROM projection_snapshots WHERE generation=0",
        [],
        |r| r.get(0),
    )?;
    if initial != marker.initial_snapshot_digest {
        return Err(invalid("initial projection differs from FORMAT"));
    }
    marker.validate_initial_selection(&selection::at(c, 0)?)?;
    let failures: u64 = c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
        r.get(0)
    })?;
    if failures != 0 {
        return Err(invalid("projection foreign key corruption"));
    }
    Ok(())
}
pub(super) fn initialize(
    c: &mut Connection,
    marker: &format::Marker,
    initial: &ProjectionSnapshot,
    selection: &layrs_core::projection::ProjectionSelection,
) -> Result<()> {
    let initial_bytes = initial.canonical_bytes()?;
    if digest(0, None, &initial_bytes) != marker.initial_snapshot_digest {
        return Err(invalid("bootstrap initial snapshot differs from FORMAT"));
    }
    c.execute_batch("PRAGMA journal_mode=DELETE;")?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    create_schema(&tx, marker.shared.is_some())?;
    tx.execute(
        "INSERT INTO projection_meta VALUES(1,?1)",
        [marker.bytes()?],
    )?;
    tx.execute(
        "INSERT INTO projection_snapshots VALUES(0,?1,NULL,?2)",
        params![digest(0, None, &initial_bytes), initial_bytes],
    )?;
    tx.execute("INSERT INTO projection_head VALUES(1,0)", [])?;
    selection::insert(&tx, 0, selection)?;
    tx.commit()?;
    Ok(())
}
pub(super) fn digest(generation: u64, parent: Option<&str>, bytes: &[u8]) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"layrs-projection-state-v1\0");
    h.update(&generation.to_be_bytes());
    h.update(parent.unwrap_or("").as_bytes());
    h.update(&[0]);
    h.update(bytes);
    h.finalize().to_hex().to_string()
}
/// Makes `snapshot` the head, one generation after `current`, in the transaction
/// that settles what brought it.
pub(super) fn advance(
    tx: &rusqlite::Transaction<'_>,
    current: &VersionedProjection,
    snapshot: &ProjectionSnapshot,
) -> Result<VersionedProjection> {
    let generation = current
        .generation
        .checked_add(1)
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(|| invalid("projection generation exhausted"))?;
    let bytes = snapshot.canonical_bytes()?;
    let digest = digest(generation, Some(&current.digest), &bytes);
    tx.execute(
        "INSERT INTO projection_snapshots VALUES(?1,?2,?3,?4)",
        params![generation, digest, current.digest, bytes],
    )?;
    tx.execute(
        "UPDATE projection_head SET generation=?1 WHERE singleton=1",
        [generation],
    )?;
    Ok(VersionedProjection {
        generation,
        digest,
        snapshot: snapshot.clone(),
    })
}
pub(super) fn current(c: &Connection) -> Result<VersionedProjection> {
    let (count,generation,max):(u64,u64,u64)=c.query_row("SELECT COUNT(*),generation,(SELECT MAX(generation) FROM projection_snapshots) FROM projection_head",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if count != 1 || generation != max {
        return Err(invalid("projection head is missing or rolled back"));
    }
    let length: u64 = c.query_row(
        "SELECT length(payload) FROM projection_snapshots WHERE generation=?1",
        [generation],
        |r| r.get(0),
    )?;
    if length > MAX_BYTES {
        return Err(invalid("projection payload too large"));
    }
    let (claimed, parent, bytes): (String, Option<String>, Vec<u8>) = c.query_row(
        "SELECT digest,parent_digest,payload FROM projection_snapshots WHERE generation=?1",
        [generation],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if (generation == 0) != parent.is_none() {
        return Err(invalid("invalid projection parent"));
    }
    if generation != 0 {
        let expected: String = c.query_row(
            "SELECT digest FROM projection_snapshots WHERE generation=?1",
            [generation - 1],
            |r| r.get(0),
        )?;
        if parent.as_ref() != Some(&expected) {
            return Err(invalid("projection ancestry changed"));
        }
    }
    if bytes.len() as u64 != length || digest(generation, parent.as_deref(), &bytes) != claimed {
        return Err(invalid("projection snapshot digest mismatch"));
    }
    let snapshot: ProjectionSnapshot = serde_json::from_slice(&bytes).map_err(invalid)?;
    if snapshot.canonical_bytes()? != bytes {
        return Err(invalid("projection snapshot is not canonical"));
    }
    selection::validate(c, &snapshot)?;
    Ok(VersionedProjection {
        generation,
        digest: claimed,
        snapshot,
    })
}

pub(super) fn require_idle_with_scope(
    c: &Connection,
    store: &ProjectionStore,
    scope: &format::ContentScope<'_>,
) -> Result<()> {
    scope.validate(c, store)?;
    require_idle(c)
}

pub(super) fn require_idle(c: &Connection) -> Result<()> {
    let pending: bool =
        c.query_row("SELECT EXISTS(SELECT 1 FROM projection_install) OR EXISTS(SELECT 1 FROM projection_namespace_pending) OR EXISTS(SELECT 1 FROM projection_refresh_pending) OR EXISTS(SELECT 1 FROM projection_restore_pending) OR EXISTS(SELECT 1 FROM projection_rebase_pending)", [], |r| {
            r.get(0)
        })?;
    if pending {
        return Err(invalid(
            "projection filesystem operation pending; explicit resume required",
        ));
    }
    Ok(())
}
pub(super) fn require_mutable(c: &Connection) -> Result<()> {
    require_idle(c)?;
    require_no_publication_pending(c)
}

pub(super) fn require_mutable_with_scope(
    c: &Connection,
    store: &ProjectionStore,
    scope: &format::ContentScope<'_>,
) -> Result<()> {
    require_idle_with_scope(c, store, scope)?;
    require_no_publication_pending(c)
}

fn require_no_publication_pending(c: &Connection) -> Result<()> {
    let pending: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_publication_pending)",
        [],
        |r| r.get(0),
    )?;
    if pending {
        return Err(invalid(
            "publication pending; retry exact durable request before local mutation",
        ));
    }
    Ok(())
}
