use super::*;
use crate::secure_fs::PinnedFile;
use exchange::{Exchange, Moved, QUARANTINE};
use layrs_core::scm::FileManifest;
use rusqlite::{Transaction, TransactionBehavior, params};

fn encode(journal: &Journal) -> Result<Vec<u8>> {
    let bytes = canonical_json(journal).map_err(invalid)?;
    if bytes.len() > MAX_JOURNAL {
        return Err(invalid("rebase journal exceeds64MiB"));
    }
    Ok(bytes)
}
pub(super) fn decode(bytes: &[u8]) -> Result<Journal> {
    let journal: Journal = serde_json::from_slice(bytes).map_err(invalid)?;
    if encode(&journal)? != bytes || journal.schema_version != JOURNAL_SCHEMA {
        return Err(invalid("rebase journal is not canonical"));
    }
    Ok(journal)
}
impl FileRecord {
    fn moved(&self) -> Moved<'_> {
        Moved {
            path: self.path.as_str(),
            name: self.name.clone(),
            file: self.file.clone(),
            identity: &self.identity,
        }
    }
}

pub(super) fn apply(
    store: &ProjectionStore,
    expected: &RebasePreview,
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
    faults: &dyn RebaseFaults,
) -> Result<CapturedPatch> {
    if expected.digest != expected.computed_digest()? {
        return Err(invalid("rebase preview digest mismatch"));
    }
    let access = format::access(store, SessionMode::Exclusive)?;
    access.run(|c, held| {
        database::require_mutable(c)?;
        if let Some(capture) = history::completed(c, held, expected)? {
            return Ok(capture);
        }
        let state = database::current(c)?;
        require_fresh(c, held, &state, expected)?;
        reserve(c, held, &state, expected)?;
        let base = base_manifests(c, held, &expected.target)?;
        let mut journal = intent(held, expected)?;
        held.validate(c)?;
        journal::create(c, journal::REBASE, &encode(&journal)?)?;
        faults.check(RebasePoint::IntentDurable)?;
        let exchange = stage(held, &mut journal, write_file)?;
        faults.check(RebasePoint::Staged)?;
        let scan = capture::scan::scan(c, held, &state.snapshot)?;
        if checkout_digest(&scan.files)? != expected.checkout_digest
            || scan.changes != capture::storage::load(c, held, expected.capture_sequence)?.changes
        {
            return Err(invalid("checkout changed while staging rebase"));
        }
        journal.ready = true;
        held.validate(c)?;
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if held.family.is_some() {
            retention::accept_claim(&tx, held, "rebase", &expected.operation_id, &base)?;
            retain(&tx, held, &exchange, &journal)?;
        }
        journal::update(&tx, journal::REBASE, &encode(&journal)?)?;
        tx.commit()?;
        faults.check(RebasePoint::JournalDurable)?;
        finish(c, held, &journal, faults)
    })
}

/// The checkout still gives the preview that was reviewed.
fn require_fresh(
    c: &Connection,
    held: &format::Held,
    state: &VersionedProjection,
    expected: &RebasePreview,
) -> Result<()> {
    if state.generation != expected.projection_generation
        || state.digest != expected.projection_digest
    {
        return Err(invalid("rebase projection changed"));
    }
    let (capture, target) = (expected.capture_sequence, &expected.target);
    let actual = preview(c, held, state, capture, target, &expected.resolutions)?;
    if actual.with_operation_id(&expected.operation_id)? != *expected {
        return Err(invalid("rebase preview is stale"));
    }
    Ok(())
}

fn reserve(
    c: &Connection,
    held: &format::Held,
    state: &VersionedProjection,
    expected: &RebasePreview,
) -> Result<()> {
    let changes = expected
        .resolutions
        .iter()
        .map(|(path, file)| (path.to_string(), file.clone()))
        .collect();
    retention::reserve_checkout_against(
        c,
        held,
        &format!("rebase:{}", expected.operation_id),
        &state.snapshot,
        &expected.target,
        &changes,
    )
}

/// The contents of the new base, which a family member must hold already.
fn base_manifests(
    c: &Connection,
    held: &format::Held,
    target: &ProjectionSnapshot,
) -> Result<Vec<FileManifest>> {
    let mut manifests = Vec::new();
    let Some(lease) = &held.family else {
        return Ok(manifests);
    };
    let protected = retention::protected(c, held)?;
    for entry in &target.entries {
        if let (EntryState::Materialized, Some(TreeEntryTarget::File { file_id })) =
            (entry.state, &entry.target)
        {
            let manifest = retention::lookup(c, held, file_id, &protected)?.ok_or_else(|| {
                invalid(format!(
                    "offline_missing_rebase_base: {} {file_id}; \
                     prepare incoming base bytes separately from resolved checkout bytes",
                    entry.path
                ))
            })?;
            lease.verify_manifest(&manifest)?;
            manifests.push(manifest);
        }
    }
    Ok(manifests)
}

/// The rebase before it stages anything, with the files it will replace.
fn intent(held: &format::Held, expected: &RebasePreview) -> Result<Journal> {
    let root = PinnedDirectory::open(&held.store.root)?;
    let mut old = Vec::new();
    for (path, before) in &expected.before {
        if before == &expected.resolutions[path] {
            continue;
        }
        if let Some(file) = before {
            let pin = root.open_relative_file(Path::new(path.as_str()))?;
            let identity = file::identity(pin.file())?;
            file::verified(&root, path.as_str(), file, &identity)?;
            old.push(FileRecord {
                path: path.clone(),
                file: file.clone(),
                identity,
                name: format!("old-{:08}", old.len()),
            });
        } else {
            install::files::destination_absent(&root, &held.store.root, path.as_str())?;
        }
    }
    root.verify_path_identity()?;
    Ok(Journal {
        schema_version: JOURNAL_SCHEMA.into(),
        preview: expected.clone(),
        directory: format!("rebase-{}-{}", &expected.digest[7..23], unique_id()?),
        directory_identity: None,
        ready: false,
        old,
        new: Vec::new(),
    })
}

/// Writes the resolved files in the private directory of the rebase.
fn stage<'a>(
    held: &'a format::Held,
    journal: &mut Journal,
    write_file: &mut dyn FnMut(&str, &mut dyn Write) -> io::Result<()>,
) -> Result<Exchange<'a>> {
    let exchange = Exchange::create(held, QUARANTINE, &journal.directory)?;
    journal.directory_identity = Some(exchange.directory.identity_token());
    let mut total = 0u64;
    for (path, resolved) in &journal.preview.resolutions {
        let Some(expected) = resolved else {
            continue;
        };
        if &journal.preview.before[path] == resolved {
            continue;
        }
        let name = format!("new-{:08}", journal.new.len());
        let content = expected.content();
        let (file, identity) = exchange.stage(&name, content, expected.bytes, |out| {
            Ok(write_file(path.as_str(), out)?)
        })?;
        if file != *expected {
            return Err(invalid("rebase staged file length differs"));
        }
        total = total
            .checked_add(file.bytes)
            .filter(|n| *n <= MAX_CAPTURE_BYTES)
            .ok_or_else(|| invalid("rebase staged bytes exceed4GiB"))?;
        journal.new.push(FileRecord {
            path: path.clone(),
            file,
            identity,
            name,
        });
    }
    exchange.directory.sync()?;
    Ok(exchange)
}

/// Keeps in the family what the rebase replaces and what it installs.
fn retain(
    tx: &Transaction,
    held: &format::Held,
    exchange: &Exchange,
    journal: &Journal,
) -> Result<()> {
    let id = &journal.preview.operation_id;
    let protected = retention::protected(tx, held)?;
    let retain = |pin: &PinnedFile, file: &CapturedFile| {
        retention::retain_pinned(tx, held, &protected, pin, file, "rebase", id)
    };
    for old in &journal.old {
        let path = Path::new(old.path.as_str());
        let pin = exchange.checkout.open_relative_file(path)?;
        retain(&pin, &old.file)?;
    }
    for new in &journal.new {
        let pin = exchange.directory.open_file(new.name.as_ref())?;
        retain(&pin, &new.file)?;
    }
    Ok(())
}

pub(in crate::projection) fn resume_with_access(access: format::Access) -> Result<CapturedPatch> {
    access.run(|c, held| {
        journal::require_alone(c, journal::REBASE)?;
        let journal = decode(&journal::require(c, journal::REBASE, MAX_JOURNAL)?)?;
        if journal.ready {
            return finish(c, held, &journal, &NoRebaseFaults);
        }
        let current = database::current(c)?;
        validate_journal(c, held, &current, &journal)?;
        let scan = capture::scan::scan(c, held, &current.snapshot)?;
        if checkout_digest(&scan.files)? != journal.preview.checkout_digest {
            return Err(invalid("incomplete rebase staging changed checkout"));
        }
        let root = PinnedDirectory::open(&held.store.root)?;
        for old in &journal.old {
            file::verified(&root, old.path.as_str(), &old.file, &old.identity)?;
        }
        held.validate(c)?;
        journal::remove(c, journal::REBASE)?;
        Err(invalid(
            "rebase staging incomplete; retry with prepared bytes",
        ))
    })
}

fn finish(
    c: &mut Connection,
    held: &format::Held,
    journal: &Journal,
    faults: &dyn RebaseFaults,
) -> Result<CapturedPatch> {
    let current = database::current(c)?;
    validate_journal(c, held, &current, journal)?;
    let identity = journal.directory_identity.as_deref();
    let exchange = Exchange::open(held, QUARANTINE, &journal.directory, identity)?;
    move_files(&exchange, journal, faults)?;
    let preview = &journal.preview;
    let scan = require_result(c, held, &preview.target, preview)?;
    held.validate(c)?;
    let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let protected = retention::protected(&tx, held)?;
    for old in &journal.old {
        let pin = exchange.aside(&old.moved())?;
        capture::storage::persist_pinned_file(&tx, held, &protected, &pin, &old.file)?;
    }
    let state = database::advance(&tx, &current, &preview.target)?;
    let captured = capture::storage::persist_in_transaction(&tx, held, &state, scan)?;
    tx.execute(
        "INSERT INTO projection_rebase_history VALUES(?1,?2,?3,?4)",
        params![
            preview.operation_id,
            state.generation,
            captured.sequence,
            encode(journal)?
        ],
    )?;
    journal::remove(&tx, journal::REBASE)?;
    retention::transfer(
        &tx,
        held,
        "rebase",
        &preview.operation_id,
        "rebase-history",
        &state.digest,
    )?;
    faults.check(RebasePoint::BeforeCommit)?;
    // An editor may race the commit until here: a file it put back belongs to
    // it, even with the same bytes, and this rebase must not adopt it.
    verify_moved(&exchange, journal)?;
    require_result(&tx, held, &state.snapshot, preview)?;
    exchange.checkout.verify_path_identity()?;
    held.verify()?;
    tx.commit()?;
    faults.check(RebasePoint::AfterCommit)?;
    Ok(captured)
}

/// Moves the files of a rebase, or those that an interruption left to move.
fn move_files(exchange: &Exchange, journal: &Journal, faults: &dyn RebaseFaults) -> Result<()> {
    for old in &journal.old {
        exchange.verify(&old.moved())?;
    }
    for new in &journal.new {
        let moved = new.moved();
        exchange.verify(&moved)?;
        if exchange.holds(&moved)? && !journal.old.iter().any(|old| old.path == new.path) {
            exchange.require_absent(moved.path)?;
        }
    }
    for old in &journal.old {
        exchange.set_aside(&old.moved())?;
        faults.check(RebasePoint::PathQuarantined)?;
    }
    for new in &journal.new {
        exchange.install(&new.moved())?;
        faults.check(RebasePoint::PathInstalled)?;
    }
    verify_moved(exchange, journal)
}

/// Each file is where the rebase puts it, and the deleted ones are gone.
fn verify_moved(exchange: &Exchange, journal: &Journal) -> Result<()> {
    for old in &journal.old {
        exchange.aside(&old.moved())?;
    }
    for new in &journal.new {
        exchange.installed(&new.moved())?;
    }
    for (path, resolved) in &journal.preview.resolutions {
        if resolved.is_none() {
            exchange.require_absent(path.as_str())?;
        }
    }
    Ok(())
}

/// The checkout is the one the preview announced.
fn require_result(
    c: &Connection,
    held: &format::Held,
    snapshot: &ProjectionSnapshot,
    preview: &RebasePreview,
) -> Result<capture::scan::Scan> {
    let scan = capture::scan::scan(c, held, snapshot)?;
    if checkout_digest(&scan.files)? != preview.after_checkout_digest {
        return Err(invalid("rebase resulting checkout differs from preview"));
    }
    Ok(scan)
}

/// The rebase still applies to this checkout.
fn validate_journal(
    c: &Connection,
    held: &format::Held,
    current: &VersionedProjection,
    journal: &Journal,
) -> Result<()> {
    journal.validate()?;
    let expected = &journal.preview;
    if expected.projection_generation != current.generation
        || expected.projection_digest != current.digest
    {
        return Err(invalid("rebase journal identity mismatch"));
    }
    validate_target(&current.snapshot, &expected.target, &selection::current(c)?)?;
    selection::verify_target(c, &expected.target)?;
    let capture = latest_capture(c, held, current, expected.capture_sequence)?;
    if capture.digest != expected.capture_digest {
        return Err(invalid("rebase source capture changed"));
    }
    Ok(())
}
