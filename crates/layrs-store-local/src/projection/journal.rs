//! What an operation on files writes down before it touches them, and deletes
//! once it is finished. At most one is pending in a checkout.
use super::*;
use rusqlite::{Connection, OptionalExtension};

pub(super) const INSTALL: &str = "projection_install";
pub(super) const NAMESPACE: &str = "projection_namespace_pending";
pub(super) const REFRESH: &str = "projection_refresh_pending";
pub(super) const RESTORE: &str = "projection_restore_pending";
pub(super) const REBASE: &str = "projection_rebase_pending";
const PUBLICATION: &str = "projection_publication_pending";
const FILES: [&str; 5] = [INSTALL, NAMESPACE, REFRESH, RESTORE, REBASE];

fn any(c: &Connection, journals: impl Iterator<Item = &'static str>) -> Result<bool> {
    let pending = journals.map(|journal| format!("EXISTS(SELECT 1 FROM {journal})"));
    let query = format!("SELECT {}", pending.collect::<Vec<_>>().join(" OR "));
    Ok(c.query_row(&query, [], |r| r.get(0))?)
}

pub(super) fn files_pending(c: &Connection) -> Result<bool> {
    any(c, FILES.into_iter())
}

pub(super) fn publication_pending(c: &Connection) -> Result<bool> {
    any(c, std::iter::once(PUBLICATION))
}

/// An interrupted operation goes on only if nothing else is pending.
pub(super) fn require_alone(c: &Connection, journal: &str) -> Result<()> {
    let others = FILES.into_iter().chain([PUBLICATION]);
    if any(c, others.filter(|other| *other != journal))? {
        return Err(invalid("another pending operation blocks this recovery"));
    }
    Ok(())
}

/// The journal an interrupted operation left, of at most `limit` bytes.
pub(super) fn read(c: &Connection, journal: &str, limit: usize) -> Result<Option<Vec<u8>>> {
    let length: Option<u64> = c
        .query_row(
            &format!("SELECT length(payload) FROM {journal} WHERE singleton=1"),
            [],
            |r| r.get(0),
        )
        .optional()?;
    if length.is_some_and(|length| length > limit as u64) {
        return Err(invalid(
            "the journal of a pending operation exceeds its limit",
        ));
    }
    let payload = format!("SELECT payload FROM {journal} WHERE singleton=1");
    Ok(c.query_row(&payload, [], |r| r.get(0)).optional()?)
}

/// `read`, for the operation that must have left one.
pub(super) fn require(c: &Connection, journal: &str, limit: usize) -> Result<Vec<u8>> {
    read(c, journal, limit)?.ok_or_else(|| invalid("no such operation is pending"))
}

pub(super) fn create(c: &Connection, journal: &str, payload: &[u8]) -> Result<()> {
    c.execute(&format!("INSERT INTO {journal} VALUES(1,?1)"), [payload])?;
    Ok(())
}

pub(super) fn update(c: &Connection, journal: &str, payload: &[u8]) -> Result<()> {
    let update = format!("UPDATE {journal} SET payload=?1 WHERE singleton=1");
    c.execute(&update, [payload])?;
    Ok(())
}

/// The operation is finished, or gives up.
pub(super) fn remove(c: &Connection, journal: &str) -> Result<()> {
    c.execute(&format!("DELETE FROM {journal} WHERE singleton=1"), [])?;
    Ok(())
}
