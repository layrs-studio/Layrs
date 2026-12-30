//! Journaled receive/reauthorization. Revoked bytes are quarantined, not erased.
mod files;
mod history;
mod plan;
mod recovery;
use super::*;
use crate::secure_fs::{PinnedDirectory, PinnedFile};
use exchange::{Exchange, Moved, QUARANTINE};
pub(super) use history::verify_history;
use layrs_core::{
    projection::{EntryState, ProjectionEntry},
    scm::{FileId, TreeEntryTarget},
};
pub(super) use recovery::resume_with_access;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
};
const MAX_FILE: u64 = 1024 * 1024 * 1024;
const MAX_TOTAL: u64 = 4 * MAX_FILE;
const MAX_JOURNAL: usize = 64 * 1024 * 1024;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshPoint {
    IntentDurable,
    Staged,
    JournalDurable,
    PathQuarantined,
    PathInstalled,
    BeforeCommit,
    AfterCommit,
}
pub trait RefreshFaults {
    fn check(&self, point: RefreshPoint) -> io::Result<()>;
}
pub struct NoRefreshFaults;
impl RefreshFaults for NoRefreshFaults {
    fn check(&self, _: RefreshPoint) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    path: String,
    file_id: FileId,
    executable: bool,
    bytes: u64,
    identity: String,
    name: String,
}
impl Record {
    fn file(&self) -> CapturedFile {
        CapturedFile {
            file_id: self.file_id.clone(),
            executable: self.executable,
            bytes: self.bytes,
        }
    }
    fn moved(&self) -> Moved<'_> {
        Moved {
            path: &self.path,
            name: self.name.clone(),
            file: self.file(),
            identity: &self.identity,
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Journal {
    schema_version: String,
    expected_generation: u64,
    expected_digest: String,
    directory: String,
    directory_identity: Option<String>,
    ready: bool,
    target: ProjectionSnapshot,
    old: Vec<Record>,
    new: Vec<Record>,
}
impl ProjectionStore {
    pub fn refresh_projection(
        &self,
        expected_generation: u64,
        target: &ProjectionSnapshot,
        write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
    ) -> Result<VersionedProjection> {
        self.refresh_projection_with_faults(
            expected_generation,
            target,
            write_file,
            &NoRefreshFaults,
        )
    }
    pub fn refresh_projection_with_faults(
        &self,
        expected_generation: u64,
        target: &ProjectionSnapshot,
        write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
        faults: &dyn RefreshFaults,
    ) -> Result<VersionedProjection> {
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, held| {
            database::require_mutable(c)?;
            let current = database::current(c)?;
            selection::verify_target(c, target)?;
            if current.generation != expected_generation {
                return Err(ProjectionStoreError::Stale {
                    expected: expected_generation,
                    actual: current.generation,
                });
            }
            let planned = plan::prepare(&held.store, &current.snapshot, target)?;
            if planned.target == current.snapshot {
                return Ok(current);
            }
            let mut journal = Journal {
                schema_version: "layrs.projection-refresh.v1".into(),
                expected_generation,
                expected_digest: current.digest,
                directory: format!("refresh-{}", unique_id()?),
                directory_identity: None,
                ready: false,
                target: planned.target,
                old: planned.old,
                new: vec![],
            };
            held.validate(c)?;
            journal::create(c, journal::REFRESH, &encode(&journal)?)?;
            faults.check(RefreshPoint::IntentDurable)?;
            let exchange = stage(held, &mut journal, &planned.install, write_file)?;
            faults.check(RefreshPoint::Staged)?;
            journal.ready = true;
            held.validate(c)?;
            let payload = encode(&journal)?;
            let files = journal.old.iter().chain(&journal.new);
            retention::reserve(
                c,
                held,
                &format!("refresh:{}", journal.expected_digest),
                &journal.expected_digest,
                &files.map(Record::file).collect::<Vec<_>>(),
                payload.len() as u64,
            )?;
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            if held.family.is_some() {
                retain(&tx, held, &exchange, &journal)?;
            }
            journal::update(&tx, journal::REFRESH, &payload)?;
            tx.commit()?;
            faults.check(RefreshPoint::JournalDurable)?;
            recovery::finish(c, held, &journal, faults)
        })
    }
}

/// Writes the files to `install` in the private directory of the refresh.
fn stage<'a>(
    held: &'a format::Held,
    journal: &mut Journal,
    install: &[String],
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
) -> Result<Exchange<'a>> {
    let exchange = Exchange::create(held, QUARANTINE, &journal.directory)?;
    journal.directory_identity = Some(exchange.directory.identity_token());
    let entries = journal.target.entries.iter();
    let targets: BTreeMap<_, _> = entries.map(|e| (e.path.as_str(), e)).collect();
    let mut total = 0;
    for (index, path) in install.iter().enumerate() {
        let entry = targets[path.as_str()];
        let Some(TreeEntryTarget::File { file_id }) = &entry.target else {
            return Err(invalid("refresh file target missing"));
        };
        let name = format!("new-{index:08}");
        let limit = MAX_FILE.min(MAX_TOTAL - total);
        let (file, identity) =
            exchange.stage(&name, (file_id, entry.executable), limit, |out| {
                Ok(write_file(path, out)?)
            })?;
        total += file.bytes;
        journal.new.push(Record {
            path: path.clone(),
            file_id: file.file_id,
            executable: file.executable,
            bytes: file.bytes,
            identity,
            name,
        });
    }
    exchange.directory.sync()?;
    Ok(exchange)
}

/// Keeps in the family the files of the base it leaves, and the new ones.
fn retain(
    c: &rusqlite::Connection,
    held: &format::Held,
    exchange: &Exchange,
    journal: &Journal,
) -> Result<()> {
    let owner = &journal.directory;
    let protected = retention::protected(c, held)?;
    let retain = |pin: &PinnedFile, file: &CapturedFile, kind: &str| {
        retention::retain_pinned(c, held, &protected, pin, file, kind, owner)
    };
    for old in &journal.old {
        let pin = exchange.checkout.open_relative_file(Path::new(&old.path))?;
        retain(&pin, &old.file(), "refresh-old-base")?;
    }
    for new in &journal.new {
        let pin = exchange.directory.open_file(new.name.as_ref())?;
        retain(&pin, &new.file(), "refresh")?;
    }
    Ok(())
}
fn encode(journal: &Journal) -> Result<Vec<u8>> {
    let bytes = layrs_core::scm::canonical_json(journal).map_err(invalid)?;
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid("refresh journal exceeds64MiB"));
    }
    Ok(bytes)
}
