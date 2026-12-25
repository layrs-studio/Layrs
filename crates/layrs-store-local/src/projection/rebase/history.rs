use super::*;
use layrs_core::scm::TreeEntryTarget;
use rusqlite::OptionalExtension;

pub(super) fn completed(
    c: &Connection,
    held: &format::Held,
    preview: &RebasePreview,
) -> Result<Option<CapturedPatch>> {
    let Some((journal, captured)) = record(c, held, &preview.operation_id)? else {
        return Ok(None);
    };
    if journal.preview != *preview {
        return Err(invalid("completed rebase differs from preview"));
    }
    Ok(Some(captured))
}

pub(super) fn completed_id(
    c: &Connection,
    held: &format::Held,
    operation_id: &str,
) -> Result<Option<CapturedPatch>> {
    if operation_id.is_empty()
        || operation_id.len() > 128
        || !operation_id
            .bytes()
            .all(|b| b.is_ascii_digit() || b == b'-')
    {
        return Err(invalid("invalid rebase operation identity"));
    }
    Ok(record(c, held, operation_id)?.map(|(_, captured)| captured))
}

pub(in crate::projection) fn verify_history(c: &Connection, held: &format::Held) -> Result<u64> {
    let mut statement =
        c.prepare("SELECT operation_id FROM projection_rebase_history ORDER BY generation")?;
    let ids = statement
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if ids.len() > 100_000 {
        return Err(invalid("rebase history exceeds validation budget"));
    }
    for id in &ids {
        record(c, held, id)?.ok_or_else(|| invalid("rebase history disappeared"))?;
    }
    Ok(ids.len() as u64)
}

/// A finished rebase, with everything it says verified again.
fn record(
    c: &Connection,
    held: &format::Held,
    operation_id: &str,
) -> Result<Option<(Journal, CapturedPatch)>> {
    let Some((generation, sequence, journal)) = load(c, operation_id)? else {
        return Ok(None);
    };
    let p = &journal.preview;
    if !journal.ready
        || p.operation_id != operation_id
        || Some(generation) != p.projection_generation.checked_add(1)
    {
        return Err(invalid("rebase history identity mismatch"));
    }
    journal.validate()?;
    let base = offline::snapshot_at(c, p.projection_generation, Some(&p.projection_digest))?;
    let selection = selection::at(c, p.projection_generation)?;
    selection.validate_snapshot(&p.target)?;
    validate_target(&base.snapshot, &p.target, &selection)?;
    let target = p.target.canonical_bytes()?;
    let digest = database::digest(generation, Some(&base.digest), &target);
    offline::snapshot_at(c, generation, Some(&digest))?;
    let source = capture::storage::load(c, held, p.capture_sequence)?;
    require_source(p, &base.snapshot, &source)?;
    for old in &journal.old {
        capture::storage::file_manifest(c, held, &old.file)?;
    }
    let captured = capture::storage::load(c, held, sequence)?;
    if captured.projection_generation != generation
        || captured.projection_digest != digest
        || Some(captured.sequence) != p.capture_sequence.checked_add(1)
        || captured.previous_patch_digest.as_deref() != Some(&p.capture_digest)
        || captured.changes != resolved_changes(p)?
    {
        return Err(invalid("rebase capture differs from its resolutions"));
    }
    Ok(Some((journal, captured)))
}

/// Its generation, its capture and its journal.
fn load(c: &Connection, operation_id: &str) -> Result<Option<(u64, u64, Journal)>> {
    let row: Option<(u64, u64, u64)> = c
        .query_row(
            "SELECT generation,capture_sequence,length(payload) FROM projection_rebase_history WHERE operation_id=?1",
            [operation_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((generation, sequence, length)) = row else {
        return Ok(None);
    };
    if length > MAX_JOURNAL as u64 {
        return Err(invalid("rebase history exceeds64MiB"));
    }
    let bytes: Vec<u8> = c.query_row(
        "SELECT payload FROM projection_rebase_history WHERE operation_id=?1",
        [operation_id],
        |r| r.get(0),
    )?;
    Ok(Some((generation, sequence, engine::decode(&bytes)?)))
}

/// The values it replaced are the ones its capture recorded on its base.
fn require_source(
    p: &RebasePreview,
    base: &ProjectionSnapshot,
    source: &CapturedPatch,
) -> Result<()> {
    if source.projection_generation != p.projection_generation
        || source.projection_digest != p.projection_digest
        || source.digest != p.capture_digest
    {
        return Err(invalid("rebase source capture differs"));
    }
    let changes: BTreeMap<_, _> = source
        .changes
        .iter()
        .map(|change| (&change.path, &change.replacement))
        .collect();
    let entries: BTreeMap<_, _> = base.entries.iter().map(|e| (&e.path, e)).collect();
    for (path, before) in &p.before {
        let found = before.as_ref().map(|f| (&f.file_id, f.executable));
        let same = match (changes.get(path), entries.get(path)) {
            (Some(replacement), _) => *replacement == before,
            (None, None) => before.is_none(),
            (None, Some(entry)) => match &entry.target {
                Some(TreeEntryTarget::File { file_id }) => {
                    found == Some((file_id, entry.executable))
                }
                None => before.is_none(),
                _ => false,
            },
        };
        if !same {
            return Err(invalid("rebase source value differs from its capture"));
        }
    }
    Ok(())
}

/// What the capture of a rebase says: its resolutions, against its target.
fn resolved_changes(p: &RebasePreview) -> Result<Vec<CapturedChange>> {
    let mut changes = Vec::new();
    for entry in p.target.entries.iter().filter(|e| e.writable && regular(e)) {
        let expected = match &entry.target {
            Some(TreeEntryTarget::File { file_id }) => Some(CapturedTarget {
                file_id: file_id.clone(),
                executable: entry.executable,
            }),
            None => None,
            _ => return Err(invalid("rebase history target changed")),
        };
        let replacement = &p.resolutions[&entry.path];
        if replacement.as_ref().map(|f| (&f.file_id, f.executable))
            != expected.as_ref().map(|f| (&f.file_id, f.executable))
        {
            changes.push(CapturedChange {
                path: entry.path.clone(),
                expected,
                replacement: replacement.clone(),
            });
        }
    }
    Ok(changes)
}
