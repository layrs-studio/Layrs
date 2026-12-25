use super::*;
use rusqlite::params;

pub(in crate::projection) fn resume_with_access(
    access: format::Access,
) -> Result<VersionedProjection> {
    access.run(|c, held| {
        let Some(bytes) = journal::read(c, journal::REFRESH, MAX_JOURNAL)? else {
            database::require_idle(c)?;
            return database::current(c);
        };
        let journal: Journal = serde_json::from_slice(&bytes).map_err(invalid)?;
        if encode(&journal)? != bytes {
            return Err(invalid("refresh journal is not canonical"));
        }
        if journal.ready {
            return finish(c, held, &journal, &NoRefreshFaults);
        }
        // Nothing moved in the checkout yet. What was staged stays private; a new
        // refresh asks for the bytes again.
        let current = validate(c, &journal)?;
        held.validate(c)?;
        journal::remove(c, journal::REFRESH)?;
        Ok(current)
    })
}

fn validate(c: &rusqlite::Connection, journal: &Journal) -> Result<VersionedProjection> {
    let current = database::current(c)?;
    selection::verify_target(c, &journal.target)?;
    validate_snapshot(&current, journal)?;
    journal::require_alone(c, journal::REFRESH)?;
    Ok(current)
}

pub(super) fn validate_snapshot(current: &VersionedProjection, journal: &Journal) -> Result<()> {
    let suffix = journal.directory.strip_prefix("refresh-").unwrap_or("");
    if journal.schema_version != "layrs.projection-refresh.v1"
        || journal.expected_generation != current.generation
        || journal.expected_digest != current.digest
        || suffix.is_empty()
        || journal.directory.len() > 96
        || !suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err(invalid("refresh journal identity or generation mismatch"));
    }
    if plan::normalize(&current.snapshot, &journal.target)? != journal.target {
        return Err(invalid("refresh journal target is not normalized"));
    }
    let old: Vec<_> = current
        .snapshot
        .entries
        .iter()
        .filter(|e| plan::materialized_file(e))
        .collect();
    if old.len() != journal.old.len() {
        return Err(invalid("refresh old files mismatch"));
    }
    let mut total = 0u64;
    for (index, (entry, record)) in old.iter().zip(&journal.old).enumerate() {
        if record.path != entry.path.as_str()
            || record.name != format!("old-{index:08}")
            || entry.target != Some(TreeEntryTarget::file(record.file_id.clone()))
            || record.executable != entry.executable
            || record.bytes > MAX_FILE
            || record.identity.is_empty()
        {
            return Err(invalid("refresh old file journal mismatch"));
        }
        total = total
            .checked_add(record.bytes)
            .filter(|n| *n <= MAX_TOTAL)
            .ok_or_else(|| invalid("refresh old files exceed4GiB"))?;
    }
    if journal.ready {
        let (_, install) = plan::operations(&current.snapshot, &journal.target);
        if install.len() != journal.new.len() || journal.directory_identity.is_none() {
            return Err(invalid("refresh staged files mismatch"));
        }
        let target: BTreeMap<_, _> = journal
            .target
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e))
            .collect();
        let mut total = 0u64;
        for (index, (path, record)) in install.iter().zip(&journal.new).enumerate() {
            let entry = target[path.as_str()];
            if record.path != *path
                || record.name != format!("new-{index:08}")
                || record.bytes > MAX_FILE
                || entry.target != Some(TreeEntryTarget::file(record.file_id.clone()))
                || entry.executable != record.executable
                || record.identity.is_empty()
            {
                return Err(invalid("refresh new file journal mismatch"));
            }
            total = total
                .checked_add(record.bytes)
                .filter(|n| *n <= MAX_TOTAL)
                .ok_or_else(|| invalid("refresh staged files exceed4GiB"))?;
        }
    } else if !journal.new.is_empty() || journal.directory_identity.is_some() {
        return Err(invalid("incomplete refresh intent changed"));
    }
    Ok(())
}

pub(super) fn finish(
    c: &mut rusqlite::Connection,
    held: &format::Held,
    journal: &Journal,
    faults: &dyn RefreshFaults,
) -> Result<VersionedProjection> {
    let current = validate(c, journal)?;
    let identity = journal.directory_identity.as_deref();
    let exchange = Exchange::open(held, QUARANTINE, &journal.directory, identity)?;
    let (removed, _) = plan::operations(&current.snapshot, &journal.target);
    require_movable(held, &exchange, journal, &removed)?;
    for old in journal.old.iter().filter(|r| removed.contains(&r.path)) {
        exchange.set_aside(&old.moved())?;
        faults.check(RefreshPoint::PathQuarantined)?;
    }
    for new in &journal.new {
        require_unaliased(held, journal, &new.path)?;
        exchange.install(&new.moved())?;
        faults.check(RefreshPoint::PathInstalled)?;
    }
    faults.check(RefreshPoint::BeforeCommit)?;
    verify_moved(held, &exchange, journal, &removed)?;
    held.validate(c)?;
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let after = database::advance(&tx, &current, &journal.target)?;
    tx.execute(
        "INSERT INTO projection_refresh_history VALUES(?1,?2)",
        params![after.generation, encode(journal)?],
    )?;
    journal::remove(&tx, journal::REFRESH)?;
    // The files that go were the base of the generation before, not local ones:
    // they stay with it, so that its retirement releases them.
    let directory = &journal.directory;
    for (kind, generation) in [("refresh", &after), ("refresh-old-base", &current)] {
        let digest = &generation.digest;
        retention::transfer(&tx, held, kind, directory, "generation", digest)?;
    }
    retention::finish_budget(&tx, held)?;
    tx.commit()?;
    faults.check(RefreshPoint::AfterCommit)?;
    Ok(after)
}

fn require_unaliased(held: &format::Held, journal: &Journal, path: &str) -> Result<()> {
    install::files::reject_aliases(&held.store.root, path, journal.target.path_semantics)
}

/// Every file is intact, and every new one has its place, before any moves.
fn require_movable(
    held: &format::Held,
    exchange: &Exchange,
    journal: &Journal,
    removed: &BTreeSet<String>,
) -> Result<()> {
    for old in &journal.old {
        if removed.contains(&old.path) {
            exchange.verify(&old.moved())?;
        } else {
            exchange.installed(&old.moved())?;
        }
    }
    let leaving = removed.iter().map(String::as_str).collect();
    for new in &journal.new {
        require_unaliased(held, journal, &new.path)?;
        let moved = new.moved();
        exchange.verify(&moved)?;
        if exchange.holds(&moved)? {
            files::destination(&held.store, &new.path, &leaving)?;
        }
    }
    Ok(())
}

/// Every file is where the refresh puts it, and no path it removed is back.
fn verify_moved(
    held: &format::Held,
    exchange: &Exchange,
    journal: &Journal,
    removed: &BTreeSet<String>,
) -> Result<()> {
    for old in &journal.old {
        if removed.contains(&old.path) {
            exchange.aside(&old.moved())?;
        } else {
            exchange.installed(&old.moved())?;
        }
    }
    for new in &journal.new {
        require_unaliased(held, journal, &new.path)?;
        exchange.installed(&new.moved())?;
    }
    let arrived: BTreeSet<_> = journal.new.iter().map(|new| new.path.as_str()).collect();
    for path in removed {
        let below = format!("{path}/");
        let next = arrived.range(below.as_str()..).next();
        let replaced =
            arrived.contains(path.as_str()) || next.is_some_and(|new| new.starts_with(&below));
        if !replaced && file::present(&held.store.root.join(path))? {
            return Err(invalid("revoked path reappeared during refresh"));
        }
    }
    Ok(())
}
