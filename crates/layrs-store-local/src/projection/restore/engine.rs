use super::*;
use exchange::{Exchange, Moved, QUARANTINE};

const MAX_JOURNAL: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Journal {
    schema_version: String,
    pub(super) preview: RestorePreview,
    directory: String,
    directory_identity: String,
    old_identity: BTreeMap<RepoPath, String>,
    new_identity: BTreeMap<RepoPath, String>,
}
impl Journal {
    /// What it sets aside.
    fn old(&self) -> impl Iterator<Item = Moved<'_>> {
        moved(&self.preview.before, &self.old_identity, "old")
    }
    /// What it installs.
    fn new_files(&self) -> impl Iterator<Item = Moved<'_>> {
        moved(&self.preview.after, &self.new_identity, "new")
    }
}
fn moved<'a>(
    files: &'a BTreeMap<RepoPath, Option<CapturedFile>>,
    identities: &'a BTreeMap<RepoPath, String>,
    side: &'a str,
) -> impl Iterator<Item = Moved<'a>> {
    files
        .iter()
        .enumerate()
        .filter_map(move |(index, (path, file))| {
            Some(Moved {
                path: path.as_str(),
                name: format!("{side}-{index:04}"),
                file: file.clone()?,
                identity: &identities[path],
            })
        })
}

fn encode(journal: &Journal) -> Result<Vec<u8>> {
    let bytes = canonical_json(journal).map_err(invalid)?;
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid("restore journal exceeds8MiB"));
    }
    Ok(bytes)
}
fn decode(bytes: &[u8]) -> Result<Journal> {
    let journal: Journal = serde_json::from_slice(bytes).map_err(invalid)?;
    if encode(&journal)? != bytes
        || journal.schema_version != "layrs.projection-restore.v1"
        || journal.directory.len() > 200
        || !journal
            .directory
            .strip_prefix("restore-")
            .is_some_and(|suffix| {
                !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
            })
        || preview_digest(&journal.preview)? != journal.preview.digest
        || journal
            .preview
            .before
            .keys()
            .ne(journal.preview.after.keys())
    {
        return Err(invalid("restore journal identity mismatch"));
    }
    for (files, identities) in [
        (&journal.preview.before, &journal.old_identity),
        (&journal.preview.after, &journal.new_identity),
    ] {
        if files
            .iter()
            .filter(|(_, f)| f.is_some())
            .map(|(p, _)| p)
            .ne(identities.keys())
            || identities.values().any(String::is_empty)
        {
            return Err(invalid("restore file witnesses mismatch"));
        }
    }
    Ok(journal)
}
pub(super) fn apply(
    store: &ProjectionStore,
    expected: &RestorePreview,
    faults: &dyn RestoreFaults,
) -> Result<RestoreReceipt> {
    if preview_digest(expected)? != expected.digest {
        return Err(invalid("restore preview digest mismatch"));
    }
    let access = format::access(store, SessionMode::Exclusive)?;
    access.run(|c, held| {
        validate_destination(&held.store, expected)?;
        database::require_mutable(c)?;
        if let Some((journal, capture)) = history(c, held, &expected.operation_id)? {
            if journal.preview != *expected {
                return Err(invalid("restore replay differs"));
            }
            return Ok(RestoreReceipt {
                operation_id: expected.operation_id.clone(),
                capture,
            });
        }
        let state = database::current(c)?;
        let mut actual = preview(c, held, &state, &expected.source)?;
        actual.operation_id = expected.operation_id.clone();
        actual.digest = preview_digest(&actual)?;
        if actual != *expected {
            return Err(invalid("restore preview is stale"));
        }
        retention::require_no_staging(c, held)?;
        let operation = format!("restore:{}", expected.operation_id);
        let changes = expected
            .after
            .iter()
            .map(|(p, f)| (p.to_string(), f.clone()))
            .collect();
        retention::reserve_checkout(c, held, &operation, &state.snapshot, &changes)?;
        let (exchange, journal) = stage(c, held, expected, &operation)?;
        faults.check(RestorePoint::Staged)?;
        require_checkout(c, held, &state.snapshot, &expected.checkout_digest)?;
        held.validate(c)?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        for old in journal.old() {
            let pin = exchange.installed(&old)?;
            capture::storage::persist_pinned_file(&tx, held, &pin, &old.file)?;
        }
        require_checkout(&tx, held, &state.snapshot, &expected.checkout_digest)?;
        journal::create(&tx, journal::RESTORE, &encode(&journal)?)?;
        retention::accept_staging(&tx, held, &operation)?;
        retain(&tx, held, expected)?;
        tx.commit()?;
        faults.check(RestorePoint::JournalDurable)?;
        finish(c, held, &journal, faults)
    })
}

/// Writes the restored files in a private directory. Each attempt has its own,
/// and never deletes or adopts what an interrupted one left.
fn stage<'a>(
    c: &Connection,
    held: &'a format::Held,
    expected: &RestorePreview,
    operation: &str,
) -> Result<(Exchange<'a>, Journal)> {
    let name = format!("restore-{}-{}", expected.operation_id, unique_id()?);
    let exchange = Exchange::create(held, QUARANTINE, &name)?;
    let files = expected.after.values().enumerate();
    retention::track_directory(
        c,
        held,
        operation,
        &format!(".layrs/{QUARANTINE}/{name}"),
        &exchange.directory,
        files
            .filter_map(|(index, file)| file.as_ref().map(|_| format!("new-{index:04}")))
            .collect(),
    )?;
    let mut journal = Journal {
        schema_version: "layrs.projection-restore.v1".into(),
        preview: expected.clone(),
        directory: name,
        directory_identity: exchange.directory.identity_token(),
        old_identity: BTreeMap::new(),
        new_identity: BTreeMap::new(),
    };
    for (index, (path, old)) in expected.before.iter().enumerate() {
        if let Some(old) = old {
            let pin = exchange
                .checkout
                .open_relative_file(Path::new(path.as_str()))?;
            let identity = file::identity(pin.file())?;
            file::verified(&exchange.checkout, path.as_str(), old, &identity)?;
            journal.old_identity.insert(path.clone(), identity);
        }
        if let Some(new) = &expected.after[path] {
            let content = (&new.file_id, new.executable);
            let (_, identity) =
                exchange.stage(&format!("new-{index:04}"), content, new.bytes, |out| {
                    capture::storage::stream_file(c, held, new, out)
                })?;
            journal.new_identity.insert(path.clone(), identity);
        }
    }
    exchange.directory.sync()?;
    Ok((exchange, journal))
}

/// Keeps in the family what the restore replaces and what it installs.
fn retain(c: &Connection, held: &format::Held, expected: &RestorePreview) -> Result<()> {
    if held.family.is_none() {
        return Ok(());
    }
    let manifests = expected
        .before
        .values()
        .chain(expected.after.values())
        .flatten()
        .map(|file| retention::manifest(c, held, file))
        .collect::<Result<Vec<_>>>()?;
    retention::accept_claim(c, held, "restore", &expected.operation_id, &manifests)?;
    Ok(())
}

/// The checkout holds the files of `digest`, as this scan sees them.
fn require_checkout(
    c: &Connection,
    held: &format::Held,
    snapshot: &ProjectionSnapshot,
    digest: &str,
) -> Result<capture::scan::Scan> {
    let scan = capture::scan::scan(c, held, snapshot)?;
    if checkout_digest(&scan.files)? != digest {
        return Err(invalid("checkout changed during the restore"));
    }
    Ok(scan)
}

pub(in crate::projection) fn resume_with_access(access: format::Access) -> Result<RestoreReceipt> {
    access.run(|c, held| {
        let journal = decode(&journal::require(c, journal::RESTORE, MAX_JOURNAL)?)?;
        finish(c, held, &journal, &NoRestoreFaults)
    })
}

fn finish(
    c: &mut Connection,
    held: &format::Held,
    journal: &Journal,
    faults: &dyn RestoreFaults,
) -> Result<RestoreReceipt> {
    journal::require_alone(c, journal::RESTORE)?;
    let state = database::current(c)?;
    let expected = &journal.preview;
    validate_destination(&held.store, expected)?;
    if state.generation != expected.projection_generation
        || state.digest != expected.projection_digest
        || targets(c, held, &expected.source)? != expected.after
    {
        return Err(invalid("restore base or source changed"));
    }
    validate_paths(&state.snapshot, &expected.before)?;
    validate_paths(&state.snapshot, &expected.after)?;
    let identity = Some(journal.directory_identity.as_str());
    let exchange = Exchange::open(held, QUARANTINE, &journal.directory, identity)?;
    // Everything is verified before any path is touched.
    for moved in journal.old().chain(journal.new_files()) {
        exchange.verify(&moved)?;
    }
    for old in journal.old() {
        exchange.set_aside(&old)?;
        faults.check(RestorePoint::PathQuarantined)?;
    }
    for new in journal.new_files() {
        exchange.install(&new)?;
        faults.check(RestorePoint::PathInstalled)?;
    }
    let scan = require_checkout(c, held, &state.snapshot, &expected.after_checkout_digest)?;
    verify_installed(&exchange, journal)?;
    held.validate(c)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let capture = capture::storage::persist_restore_in_transaction(&tx, held, &state, scan)?;
    tx.execute(
        "INSERT INTO projection_restore_history VALUES(?1,?2,?3)",
        params![expected.operation_id, capture.sequence, encode(journal)?],
    )?;
    journal::remove(&tx, journal::RESTORE)?;
    retention::transfer(
        &tx,
        held,
        "restore",
        &expected.operation_id,
        "restore-history",
        &expected.operation_id,
    )?;
    faults.check(RestorePoint::BeforeCommit)?;
    verify_installed(&exchange, journal)?;
    tx.commit()?;
    faults.check(RestorePoint::AfterCommit)?;
    Ok(RestoreReceipt {
        operation_id: expected.operation_id.clone(),
        capture,
    })
}

/// Each restored file is at its path, and nothing is where it deletes one.
fn verify_installed(exchange: &Exchange, journal: &Journal) -> Result<()> {
    for new in journal.new_files() {
        exchange.installed(&new)?;
    }
    for (path, file) in &journal.preview.after {
        if file.is_none() {
            exchange.require_absent(path.as_str())?;
        }
    }
    Ok(())
}

pub(super) fn history(
    c: &Connection,
    held: &format::Held,
    id: &str,
) -> Result<Option<(Journal, CapturedPatch)>> {
    let length: Option<u64> = c
        .query_row(
            "SELECT length(payload) FROM projection_restore_history WHERE operation_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(length) = length else {
        return Ok(None);
    };
    if length > MAX_JOURNAL as u64 {
        return Err(invalid("restore history exceeds8MiB"));
    }
    let (sequence, bytes): (u64, Vec<u8>) = c.query_row(
        "SELECT capture_sequence,payload FROM projection_restore_history WHERE operation_id=?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let journal = decode(&bytes)?;
    let capture = capture::storage::load(c, held, sequence)?;
    // An imported operation keeps the destination it was reviewed for, the
    // source checkout. Applying it again needs a new preview.
    let marker = if capture.identity == *held.store.identity() {
        held.store.marker.clone()
    } else {
        let import = conversion::provenance(c, &held.store)?
            .ok_or_else(|| invalid("restore history has no import provenance"))?;
        serde_json::from_slice::<format::Marker>(&import.source_marker).map_err(invalid)?
    };
    let bound = &journal.preview.destination;
    if bound.identity != capture.identity
        || bound.identity != marker.identity
        || bound.checkout_identity != marker.checkout_identity()
    {
        return Err(invalid(
            "restore history destination differs from capture provenance",
        ));
    }
    let bytes: Vec<u8> = c.query_row(
        "SELECT payload FROM projection_snapshots WHERE generation=?1",
        [capture.projection_generation],
        |r| r.get(0),
    )?;
    let base: ProjectionSnapshot = serde_json::from_slice(&bytes).map_err(invalid)?;
    validate_history_preview(&journal, id, &capture, &base)?;
    for file in journal
        .preview
        .before
        .values()
        .chain(journal.preview.after.values())
        .flatten()
    {
        capture::storage::file_manifest(c, held, file)?;
    }
    Ok(Some((journal, capture)))
}

fn validate_history_preview(
    journal: &Journal,
    id: &str,
    capture: &CapturedPatch,
    base: &ProjectionSnapshot,
) -> Result<()> {
    if journal.preview.operation_id != id
        || capture.projection_generation != journal.preview.projection_generation
        || capture.projection_digest != journal.preview.projection_digest
    {
        return Err(invalid("restore history capture mismatch"));
    }
    validate_paths(base, &journal.preview.before)?;
    validate_paths(base, &journal.preview.after)?;
    for (path, expected) in &journal.preview.after {
        let actual = if let Some(change) = capture.changes.iter().find(|ch| &ch.path == path) {
            change
                .replacement
                .as_ref()
                .map(|f| (&f.file_id, f.executable))
        } else {
            let entry = base
                .entries
                .iter()
                .find(|e| &e.path == path)
                .ok_or_else(|| invalid("restore path vanished"))?;
            match &entry.target {
                Some(layrs_core::scm::TreeEntryTarget::File { file_id }) => {
                    Some((file_id, entry.executable))
                }
                _ => None,
            }
        };
        if actual != expected.as_ref().map(|f| (&f.file_id, f.executable)) {
            return Err(invalid("restore capture result mismatch"));
        }
    }
    Ok(())
}
pub(in crate::projection) fn verify_history(c: &Connection, held: &format::Held) -> Result<u64> {
    let mut statement =
        c.prepare("SELECT operation_id FROM projection_restore_history ORDER BY operation_id")?;
    let mut rows = statement.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        history(c, held, &id)?.ok_or_else(|| invalid("restore history missing"))?;
        count += 1;
    }
    Ok(count)
}
