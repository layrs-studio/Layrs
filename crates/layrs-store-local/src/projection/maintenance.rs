//! Read-only verification and bounded history of the distinct partial Store.
use super::*;
use layrs_core::{projection::ProjectionSelection, scm::FileId};
use rusqlite::Connection;
use std::collections::BTreeMap;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionCheck {
    pub snapshots: u64,
    pub captures: u64,
    pub captured_files: u64,
    pub captured_bytes: u64,
    pub completed_publications: u64,
    pub publication_pending: bool,
    pub namespace_operations: u64,
    pub refresh_operations: u64,
    pub restore_operations: u64,
    pub rebase_operations: u64,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectionHistoryPage {
    pub captures: Vec<CapturedPatch>,
    pub next_before: Option<u64>,
}
impl ProjectionStore {
    /// Check all immutable history. Does not alter or validate live checkout edits.
    pub fn fsck(&self) -> Result<ProjectionCheck> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            retention::fsck(c, held)?;
            let integrity: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            if integrity != "ok" {
                return Err(invalid("projection SQLite integrity failure"));
            }
            let snapshots = check_generations(c)?;
            let captures: u64 =
                c.query_row("SELECT COUNT(*) FROM projection_captures", [], |r| r.get(0))?;
            let mut completed_publications = 0;
            let mut files = private_files(c, held)?;
            for sequence in 1..=captures {
                let patch = capture::storage::load(c, held, sequence)?;
                for file in patch.changes.into_iter().filter_map(|v| v.replacement) {
                    let known = files.insert(file.file_id, file.bytes);
                    if known.is_some_and(|bytes| bytes != file.bytes) {
                        return Err(invalid("capture length mismatch"));
                    }
                }
                if publication::storage::completed_record(c, held, sequence)?.is_some() {
                    completed_publications += 1;
                }
            }
            let captured_bytes = files
                .values()
                .try_fold(0u64, |n, bytes| n.checked_add(*bytes))
                .ok_or_else(|| invalid("capture size overflow"))?;
            let check = ProjectionCheck {
                snapshots,
                captures,
                captured_files: files.len() as u64,
                captured_bytes,
                completed_publications,
                publication_pending: publication::storage::pending(c, held)?.is_some(),
                namespace_operations: namespace::verify_history(c, held)?,
                refresh_operations: refresh::verify_history(c)?,
                restore_operations: restore::verify_history(c, held)?,
                rebase_operations: rebase::verify_history(c, held)?,
            };
            rebase_preview::verify(c, held)?;
            Ok(check)
        })
    }
    /// Descending immutable local captures; the exclusive cursor is a sequence.
    pub fn capture_history(
        &self,
        before: Option<u64>,
        limit: u16,
    ) -> Result<ProjectionHistoryPage> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("capture history limit must be 1..100"));
        }
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            database::require_idle(c)?;
            let mut statement=c.prepare(
                "SELECT sequence FROM projection_captures WHERE sequence<?1 ORDER BY sequence DESC LIMIT ?2")?;
            let sequences = statement
                .query_map(
                    rusqlite::params![before.unwrap_or(i64::MAX as u64), u64::from(limit) + 1],
                    |r| r.get::<_, u64>(0),
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let next_before =
                (sequences.len() > usize::from(limit)).then(|| sequences[usize::from(limit) - 1]);
            let mut captures = Vec::new();
            drop(statement);
            for sequence in sequences.into_iter().take(usize::from(limit)) {
                captures.push(capture::storage::load(c, held, sequence)?);
        }
        Ok(ProjectionHistoryPage {
            captures,
            next_before,
        })
        })
    }
}

/// Every generation is there and names the one before. Returns their number.
fn check_generations(c: &Connection) -> Result<u64> {
    let current = database::current(c)?.generation;
    let (count, max): (u64, u64) = c.query_row(
        "SELECT COUNT(*),MAX(generation) FROM projection_snapshots",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if current.checked_add(1) != Some(count) || max != current {
        return Err(invalid(
            "projection snapshot history has gaps or detached rows",
        ));
    }
    let mut previous: Option<(String, ProjectionSelection)> = None;
    for generation in 0..count {
        let state = offline::snapshot_at(c, generation, None)?;
        let parent: Option<String> = c.query_row(
            "SELECT parent_digest FROM projection_snapshots WHERE generation=?1",
            [generation],
            |r| r.get(0),
        )?;
        let selection = selection::at(c, generation)?;
        selection.validate_snapshot(&state.snapshot)?;
        if parent.as_ref() != previous.as_ref().map(|(digest, _)| digest) {
            return Err(invalid("historical projection corruption"));
        }
        if previous.is_some_and(|(_, old)| !selection.is_expansion_of(&old)) {
            return Err(invalid("historical selection shrank"));
        }
        previous = Some((state.digest, selection));
    }
    Ok(count)
}

/// The captured files whose bytes this checkout keeps itself, with their length.
fn private_files(c: &Connection, held: &format::Held) -> Result<BTreeMap<FileId, u64>> {
    let mut query = c.prepare(
        "SELECT file_id,SUM(length(bytes)) FROM projection_capture_chunks GROUP BY file_id ORDER BY file_id",
    )?;
    let mut files = BTreeMap::new();
    for row in query.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))? {
        let (id, bytes) = row?;
        let file = CapturedFile {
            file_id: FileId::parse(id).map_err(invalid)?,
            executable: false,
            bytes,
        };
        capture::storage::file_manifest(c, held, &file)?;
        files.insert(file.file_id, bytes);
    }
    Ok(files)
}
