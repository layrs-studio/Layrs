//! Entity payload projections and recovery separation.
use super::*;
use crate::scm_v1::entity_tables::{
    EntityTable, LAYERS, MARKERS, RELEASE_PUBLICATIONS, RELEASES, SPACES, WORKTREES,
};

const TABLES: &[EntityTable] = &[
    SPACES,
    LAYERS,
    WORKTREES,
    MARKERS,
    RELEASES,
    RELEASE_PUBLICATIONS,
];

impl Context<'_> {
    pub(super) fn check_payload_projections(&mut self) -> Result<(), FsckError> {
        let mut processed = 0_usize;
        for table in TABLES {
            let remaining = self.row_limit.saturating_sub(processed);
            let mut rows: Vec<(String, u64)> = self
                .connection
                .prepare(&format!(
                    "SELECT {id}, length(CAST(payload_json AS BLOB)) FROM {name} ORDER BY {id} LIMIT ?1",
                    id = table.id_column,
                    name = table.name,
                ))?
                .query_map([remaining.saturating_add(1) as u64], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            if rows.len() > remaining {
                rows.truncate(remaining);
                self.work_truncated = true;
                self.report.truncated_count = self.report.truncated_count.saturating_add(1);
            }
            for (id, length) in rows {
                processed += 1;
                self.report.checked_rows = self.report.checked_rows.saturating_add(1);
                let what = format!("{}.{}={id} payload_json", table.name, table.id_column);
                if !self.reserve_bytes(length, MAX_ENTITY_PAYLOAD_BYTES, &what) {
                    return Ok(());
                }
                self.check_entity(table, &id)?;
            }
            if self.work_truncated {
                return Ok(());
            }
        }
        Ok(())
    }

    fn check_entity(&mut self, table: &EntityTable, id: &str) -> Result<(), FsckError> {
        let Some(row) = table.read(self.connection, id)? else {
            return Ok(());
        };
        let value = match decode_core_projection(table.name, &row.payload) {
            Ok(value) => value,
            Err(error) => {
                // A rebuild action is safe only when Core accepted the
                // source payload and recomputed all of its invariants.
                self.finding(
                    FsckFindingCode::ProjectionDivergence,
                    FsckSeverity::Error,
                    None,
                    None,
                    Some(id.to_owned()),
                    format!("{}: payload rejected by Core: {error}", table.name),
                );
                return Ok(());
            }
        };
        let canonical =
            canonical_json(&value).map_err(|error| FsckError::Native(error.to_string()))?;
        if canonical != row.payload.as_bytes() {
            self.projection_divergence(table.name, id, "payload_json is not exact JCS");
        }
        if let Some(divergence) = table.divergence(id, &row, &value) {
            self.projection_divergence(table.name, id, &divergence);
        }
        Ok(())
    }

    pub(super) fn check_recovery_separation(&mut self) -> Result<(), FsckError> {
        let mixed = query_strings_no_param(
            self.connection,
            "SELECT r.recovery_operation_id FROM recovery_operations r \
             JOIN operations o ON o.operation_id=r.recovery_operation_id",
        )?;
        for id in mixed {
            self.error(
                FsckFindingCode::RecoveryOperationMixing,
                Some(id),
                "technical RecoveryOperation identity is also a user-visible Operation",
            );
        }
        Ok(())
    }
}
