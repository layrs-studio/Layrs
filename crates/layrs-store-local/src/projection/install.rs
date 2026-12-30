//! Selective hydration: verified newly readable files, absent destinations only.
pub(super) mod files;
use super::*;
use crate::secure_fs::PinnedDirectory;
use exchange::{Exchange, Moved, STAGING};
use layrs_core::{
    projection::{EntryState, ReservedPaths},
    scm::{FileId, TreeEntryTarget},
};
use std::{collections::BTreeMap, fs, io::Write};
const MAX_FILE: u64 = 1024 * 1024 * 1024;
const MAX_TOTAL: u64 = 4 * MAX_FILE;
const MAX_JOURNAL: usize = 64 * 1024 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallPoint {
    Staged,
    JournalDurable,
    PathInstalled,
    BeforeCommit,
    AfterCommit,
}
pub trait InstallFaults {
    fn check(&self, point: InstallPoint) -> io::Result<()>;
}
pub struct NoInstallFaults;
impl InstallFaults for NoInstallFaults {
    fn check(&self, _: InstallPoint) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FileRecord {
    path: String,
    file_id: FileId,
    stage_name: String,
    identity: String,
    bytes: u64,
    executable: bool,
}
impl FileRecord {
    fn moved(&self) -> Moved<'_> {
        Moved {
            path: &self.path,
            name: self.stage_name.clone(),
            file: CapturedFile {
                file_id: self.file_id.clone(),
                executable: self.executable,
                bytes: self.bytes,
            },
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
    stage_directory: String,
    target: ProjectionSnapshot,
    files: Vec<FileRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selection: Option<layrs_core::projection::ProjectionSelection>,
}

pub(super) fn install(
    store: &ProjectionStore,
    expected: u64,
    target: &ProjectionSnapshot,
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
    faults: &dyn InstallFaults,
) -> Result<VersionedProjection> {
    install_selected(store, expected, target, None, write_file, faults)
}

pub(super) fn install_selected(
    store: &ProjectionStore,
    expected: u64,
    target: &ProjectionSnapshot,
    expanded: Option<&layrs_core::projection::ProjectionSelection>,
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
    faults: &dyn InstallFaults,
) -> Result<VersionedProjection> {
    target.canonical_bytes()?;
    let access = format::access(store, SessionMode::Exclusive)?;
    access.run(|c, held| {
        database::require_mutable(c)?;
        let current = database::current(c)?;
        let before_selection = selection::current(c)?;
        let after_selection = expanded.unwrap_or(&before_selection);
        if !after_selection.is_expansion_of(&before_selection) {
            return Err(invalid(
                "selection shrink requires a separate eviction operation",
            ));
        }
        after_selection.validate_snapshot(target)?;
        if current.generation == expected.saturating_add(1)
            && current.snapshot == *target
            && after_selection == &before_selection
        {
            return Ok(current);
        }
        if current.generation != expected {
            return Err(ProjectionStoreError::Stale {
                expected,
                actual: current.generation,
            });
        }
        let paths = validate_transition(&current.snapshot, target)?;
        if paths.is_empty() && after_selection == &before_selection {
            return Ok(current);
        }
        let root = PinnedDirectory::open(&held.store.root)?;
        for path in &paths {
            files::destination_selected_absent(
                &root,
                &held.store.root,
                path,
                target.path_semantics,
            )?;
        }
        retention::require_no_staging(c, held)?;
        let operation = format!("install:{}", shared::digest(target)?);
        let (exchange, stage_directory) = stage_directory(c, held, &operation, paths.len())?;
        let files = stage(&exchange, target, &paths, write_file)?;
        faults.check(InstallPoint::Staged)?;
        let journal = Journal {
            schema_version: "layrs.projection-install.v1".into(),
            expected_generation: expected,
            expected_digest: current.digest,
            stage_directory,
            target: target.clone(),
            files,
            selection: expanded.cloned(),
        };
        let bytes = layrs_core::scm::canonical_json(&journal).map_err(invalid)?;
        if bytes.len() > MAX_JOURNAL {
            return Err(invalid("projection install journal exceeds64MiB"));
        }
        held.validate(c)?;
        let staged = journal.files.iter().map(|record| record.moved().file);
        retention::reserve(
            c,
            held,
            &operation,
            &journal.expected_digest,
            &staged.collect::<Vec<_>>(),
            bytes.len() as u64,
        )?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if held.family.is_some() {
            let protected = retention::protected(&tx, held)?;
            for record in &journal.files {
                let pin = exchange.directory.open_file(record.stage_name.as_ref())?;
                let (file, owner) = (record.moved().file, &journal.stage_directory);
                retention::retain_pinned(&tx, held, &protected, &pin, &file, "install", owner)?;
            }
        }
        journal::create(&tx, journal::INSTALL, &bytes)?;
        retention::accept_staging(&tx, held, &operation)?;
        tx.commit()?;
        faults.check(InstallPoint::JournalDurable)?;
        finish(c, held, &journal, faults)
    })
}

/// Makes the private directory where `count` files wait for their journal.
fn stage_directory<'a>(
    c: &rusqlite::Connection,
    held: &'a format::Held,
    operation: &str,
    count: usize,
) -> Result<(Exchange<'a>, String)> {
    let name = format!("install-{}", unique_id()?);
    let exchange = Exchange::create(held, STAGING, &name)?;
    retention::track_directory(
        c,
        held,
        operation,
        &format!(".layrs/{STAGING}/{name}"),
        &exchange.directory,
        (0..count).map(stage_name).collect(),
    )?;
    Ok((exchange, name))
}
fn stage_name(index: usize) -> String {
    format!("{index:08}")
}

fn stage(
    exchange: &Exchange,
    target: &ProjectionSnapshot,
    paths: &[String],
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
) -> Result<Vec<FileRecord>> {
    let entries = target.entries.iter();
    let entries: BTreeMap<_, _> = entries.map(|e| (e.path.as_str(), e)).collect();
    let mut records = Vec::new();
    let mut total = 0u64;
    for (index, path) in paths.iter().enumerate() {
        let entry = entries[path.as_str()];
        let Some(TreeEntryTarget::File { file_id }) = &entry.target else {
            return Err(invalid(
                "initial projection hydration supports regular files only",
            ));
        };
        if cfg!(windows) && entry.executable {
            return Err(invalid(
                "Windows cannot faithfully materialize executable mode",
            ));
        }
        let stage_name = stage_name(index);
        let limit = MAX_FILE.min(MAX_TOTAL - total);
        let content = (file_id, entry.executable);
        let (file, identity) = exchange.stage(&stage_name, content, limit, |out| {
            Ok(write_file(path, out)?)
        })?;
        total += file.bytes;
        records.push(FileRecord {
            path: path.clone(),
            file_id: file.file_id,
            stage_name,
            identity,
            bytes: file.bytes,
            executable: file.executable,
        });
    }
    exchange.directory.sync()?;
    Ok(records)
}

fn validate_transition(
    before: &ProjectionSnapshot,
    after: &ProjectionSnapshot,
) -> Result<Vec<String>> {
    before.validate()?;
    after.validate()?;
    if before.base_step_id != after.base_step_id
        || before.base_root_tree_id != after.base_root_tree_id
        || before.observed_policy_set_id != after.observed_policy_set_id
        || before.observed_authorization_epoch != after.observed_authorization_epoch
        || before.path_semantics != after.path_semantics
        || before.entries.len() != after.entries.len()
    {
        return Err(invalid(
            "hydration must keep the exact observed base and authority",
        ));
    }
    let mut changed = Vec::new();
    for (old, new) in before.entries.iter().zip(&after.entries) {
        let mut expected = old.clone();
        if old.state == EntryState::Unavailable && new.state == EntryState::Materialized {
            expected.state = EntryState::Materialized;
            changed.push(old.path.as_str().to_owned());
        }
        if expected != *new {
            return Err(invalid(
                "hydration cannot mutate targets, permissions or reserved entries",
            ));
        }
    }
    let fences = ReservedPaths::new(
        before
            .entries
            .iter()
            .filter(|e| e.state == EntryState::Reserved)
            .map(|e| e.path.as_str()),
        before.path_semantics,
    )?;
    for path in &changed {
        fences.check_path(path)?;
    }
    Ok(changed)
}

pub(in crate::projection) fn resume_with_access(
    access: format::Access,
) -> Result<VersionedProjection> {
    access.run(|c, held| {
        let bytes = journal::require(c, journal::INSTALL, MAX_JOURNAL)?;
        let journal: Journal = serde_json::from_slice(&bytes).map_err(invalid)?;
        if layrs_core::scm::canonical_json(&journal).map_err(invalid)? != bytes {
            return Err(invalid("installation journal is not canonical"));
        }
        finish(c, held, &journal, &NoInstallFaults)
    })
}

fn finish(
    c: &mut rusqlite::Connection,
    held: &format::Held,
    journal: &Journal,
    faults: &dyn InstallFaults,
) -> Result<VersionedProjection> {
    journal::require_alone(c, journal::INSTALL)?;
    let current = database::current(c)?;
    let before_selection = selection::current(c)?;
    let after_selection = journal.selection.as_ref().unwrap_or(&before_selection);
    if !after_selection.is_expansion_of(&before_selection) {
        return Err(invalid("installation cannot shrink selection"));
    }
    after_selection.validate_snapshot(&journal.target)?;
    validate_journal(&current, journal)?;
    let exchange = Exchange::open(held, STAGING, &journal.stage_directory, None)?;
    let unaliased =
        |path: &str| files::reject_aliases(&held.store.root, path, journal.target.path_semantics);
    // Everything is verified before any path is touched.
    for record in &journal.files {
        let moved = record.moved();
        exchange.verify(&moved)?;
        if exchange.holds(&moved)? {
            unaliased(&record.path)?;
            exchange.require_absent(&record.path)?;
        }
    }
    for record in &journal.files {
        unaliased(&record.path)?;
        exchange.install(&record.moved())?;
        faults.check(InstallPoint::PathInstalled)?;
    }
    faults.check(InstallPoint::BeforeCommit)?;
    for record in &journal.files {
        unaliased(&record.path)?;
        exchange.installed(&record.moved())?;
    }
    held.validate(c)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let after = database::advance(&tx, &current, &journal.target)?;
    if after_selection != &before_selection {
        selection::insert(&tx, after.generation, after_selection)?;
    }
    journal::remove(&tx, journal::INSTALL)?;
    retention::transfer(
        &tx,
        held,
        "install",
        &journal.stage_directory,
        "generation",
        &after.digest,
    )?;
    retention::finish_budget(&tx, held)?;
    tx.commit()?;
    faults.check(InstallPoint::AfterCommit)?;
    Ok(after)
}

/// The journal installs exactly the files its target adds to `current`.
fn validate_journal(current: &VersionedProjection, journal: &Journal) -> Result<()> {
    if journal.schema_version != "layrs.projection-install.v1"
        || journal.expected_generation != current.generation
        || journal.expected_digest != current.digest
    {
        return Err(invalid("installation journal has a stale or invalid base"));
    }
    let changed = validate_transition(&current.snapshot, &journal.target)?;
    let suffix = journal.stage_directory.strip_prefix("install-");
    let suffix = suffix.unwrap_or("").as_bytes();
    if changed.len() != journal.files.len()
        || suffix.is_empty()
        || journal.stage_directory.len() > 96
        || !suffix.iter().all(|b| b.is_ascii_digit() || *b == b'-')
    {
        return Err(invalid("invalid installation journal paths"));
    }
    let entries = journal.target.entries.iter();
    let targets: BTreeMap<_, _> = entries.map(|e| (e.path.as_str(), e)).collect();
    let mut total = 0u64;
    for (index, (path, record)) in changed.iter().zip(&journal.files).enumerate() {
        let target = targets[path.as_str()];
        if *path != record.path
            || record.stage_name != stage_name(index)
            || record.bytes > MAX_FILE
            || target.target != Some(TreeEntryTarget::file(record.file_id.clone()))
            || target.executable != record.executable
        {
            return Err(invalid(
                "installation journal does not match its target paths",
            ));
        }
        total = total
            .checked_add(record.bytes)
            .filter(|n| *n <= MAX_TOTAL)
            .ok_or_else(|| invalid("installation exceeds4GiB"))?;
    }
    Ok(())
}
