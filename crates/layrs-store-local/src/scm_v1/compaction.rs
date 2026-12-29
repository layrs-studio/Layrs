//! Physical SQLite compaction. Every logical row and every CAS object is retained.
//! Publication uses an independently validated copy; a durable journal fences
//! all normal Store opens until completion or explicit resume.
mod database;
mod journal;

use super::worktree_audit::AuditedWorktreeStore;
use super::{NativeStoreInspection, inspect, sqlite};
use crate::{
    layout::sync_directory,
    lock::{SessionMode, StoreLock},
};
use layrs_core::scm::StoreId;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub type CompactionResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub(crate) const ACTIVE: &str = "metadata-compaction.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetadataCompactionReport {
    pub schema_version: String,
    pub store_id: StoreId,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub logical_digest: String,
    pub retained_rows: u64,
    pub backup_directory: PathBuf,
    pub history_deleted: bool,
    /// Always false: history cursors are sequences, which a compaction keeps.
    pub restart_history_traversal: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionFaultPoint {
    CandidateReady,
    JournalDurable,
    DatabasePublished,
    CompletionDurable,
}
pub trait CompactionFaults {
    fn check(&self, point: CompactionFaultPoint) -> CompactionResult<()>;
}
pub(super) struct NoFaults;
impl CompactionFaults for NoFaults {
    fn check(&self, _: CompactionFaultPoint) -> CompactionResult<()> {
        Ok(())
    }
}

/// Operator-triggered physical maintenance of the Store `audit` identified;
/// refuses unfinished recovery in any Worktree. Backup files remain available
/// and are never automatically deleted.
pub(super) fn compact(
    audit: &AuditedWorktreeStore,
    faults: &dyn CompactionFaults,
) -> CompactionResult<MetadataCompactionReport> {
    let store = super::open_exclusive(audit.store_root())?;
    let layout = store.layout();
    audit.validate(layout, store.store_id())?;
    database::require_empty_sidecars(layout.sqlite_path())?;
    let before_hash = journal::file_hash(layout.sqlite_path())?;
    let source = sqlite::open_read_only(layout.sqlite_path(), Duration::from_secs(2))?;
    database::require_idle(&source)?;
    let original = database::snapshot(&source)?;
    let directory = journal::create_directory(layout)?;
    let backup = directory.join("before.sqlite3");
    journal::copy_new(layout.sqlite_path(), &backup)?;
    if journal::file_hash(&backup)? != before_hash {
        return Err("compaction backup changed".into());
    }
    let candidate = directory.join("compacted.sqlite3");
    // VACUUM INTO writes only its independent destination, not the immutable source.
    drop(crate::layout::create_new_file_no_follow(&candidate)?);
    source.execute(
        "VACUUM INTO ?1",
        [candidate.to_str().ok_or("non-UTF8 compaction path")?],
    )?;
    drop(source);
    database::prepare_candidate(&candidate)?;
    let after_hash = journal::file_hash(&candidate)?;
    let reader = sqlite::open_read_only(&candidate, Duration::from_secs(2))?;
    sqlite::validate_store_identity(&reader, store.store_id())?;
    if database::snapshot(&reader)? != original {
        return Err("compaction changed logical rows".into());
    }
    drop(reader);
    let report = MetadataCompactionReport {
        schema_version: "layrs.metadata-compaction.v1".into(),
        store_id: store.store_id().clone(),
        before_bytes: fs::metadata(&backup)?.len(),
        after_bytes: fs::metadata(&candidate)?.len(),
        logical_digest: original.0,
        retained_rows: original.1,
        backup_directory: directory.clone(),
        history_deleted: false,
        // Observations are ordered by their history sequence, which no
        // maintenance changes: cursors stay valid.
        restart_history_traversal: false,
    };
    faults.check(CompactionFaultPoint::CandidateReady)?;
    audit.validate(layout, store.store_id())?;
    let record = journal::Journal {
        report,
        before_hash,
        after_hash,
    };
    journal::publish(layout, &record)?;
    faults.check(CompactionFaultPoint::JournalDurable)?;
    finish(layout, &record, faults, audit, true)
}

/// Resumes a journaled physical replacement. An altered database, backup or
/// candidate is refused; this API never guesses which logical state is correct.
pub(super) fn resume(audit: &AuditedWorktreeStore) -> CompactionResult<MetadataCompactionReport> {
    let initial = inspect(audit.store_root())?;
    let (layout, id) = match initial {
        NativeStoreInspection::NativeReady { layout, marker } => {
            (layout, marker.store_id().clone())
        }
        _ => return Err("compaction requires a Ready native Store".into()),
    };
    let _lock = StoreLock::acquire_existing(layout.lock_path(), SessionMode::Exclusive)?;
    audit.validate(&layout, &id)?;
    match inspect(layout.root())? {
        NativeStoreInspection::NativeReady { marker, .. } if marker.store_id() == &id => (),
        _ => return Err("compaction Store identity changed".into()),
    }
    let record = journal::read(&layout)?;
    if record.report.store_id != id {
        return Err("compaction journal belongs to another Store".into());
    }
    finish(&layout, &record, &NoFaults, audit, false)
}

/// `checked`: this call read every row of the source and of the candidate,
/// each hashed before that. The BLAKE3 of the backup, of the candidate and of
/// the published file, all compared below, then prove theirs; a resumed
/// compaction reads the rows of each again.
fn finish(
    layout: &super::NativeStoreLayout,
    record: &journal::Journal,
    faults: &dyn CompactionFaults,
    audit: &AuditedWorktreeStore,
    checked: bool,
) -> CompactionResult<MetadataCompactionReport> {
    let verify_rows = |path: &Path| {
        if checked {
            return Ok(());
        }
        database::verify(path, &record.report)
    };
    audit.validate(layout, &record.report.store_id)?;
    journal::validate(layout, record)?;
    let backup = record.report.backup_directory.join("before.sqlite3");
    verify_rows(&backup)?;
    let current = journal::file_hash(layout.sqlite_path())?;
    if current != record.after_hash && current == record.before_hash {
        let candidate = record.report.backup_directory.join("compacted.sqlite3");
        if journal::file_hash(&candidate)? != record.after_hash {
            return Err("compaction candidate hash changed".into());
        }
        verify_rows(&candidate)?;
        database::require_empty_sidecars(layout.sqlite_path())?;
        crate::rename::atomic_replace(&candidate, layout.sqlite_path())?;
        sync_directory(record.report.backup_directory.as_path())?;
        sync_directory(layout.metadata_dir())?;
    } else if current != record.after_hash {
        return Err("compaction live database changed; preserve backup and journal".into());
    }
    faults.check(CompactionFaultPoint::DatabasePublished)?;
    audit.validate(layout, &record.report.store_id)?;
    if journal::file_hash(layout.sqlite_path())? != record.after_hash {
        return Err("compaction published database differs".into());
    }
    verify_rows(layout.sqlite_path())?;
    journal::complete(record)?;
    faults.check(CompactionFaultPoint::CompletionDurable)?;
    audit.validate(layout, &record.report.store_id)?;
    fs::remove_file(layout.metadata_dir().join(ACTIVE))?;
    sync_directory(layout.metadata_dir())?;
    Ok(record.report.clone())
}

pub(crate) fn refuse_active(layout: &super::NativeStoreLayout) -> std::io::Result<()> {
    match fs::symlink_metadata(layout.metadata_dir().join(ACTIVE)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(std::io::Error::other(
            "metadata compaction incomplete; run explicit compaction resume",
        )),
    }
}
