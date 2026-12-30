//! The tables of the mutable entities: each row is the entity's canonical JSON
//! and the fields a query or a foreign key needs, in columns of their own.
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

pub(super) struct EntityTable {
    pub(super) name: &'static str,
    pub(super) id_column: &'static str,
    /// The payload field its id column repeats.
    pub(super) id_field: &'static str,
    /// The other columns, each with the payload field it repeats.
    pub(super) columns: &'static [(&'static str, &'static str)],
    pub(super) rows: Option<EntityRows>,
}

/// An array field kept as rows, one for each value in order.
pub(super) struct EntityRows {
    pub(super) table: &'static str,
    pub(super) column: &'static str,
    pub(super) field: &'static str,
}

pub(super) const SPACES: EntityTable = EntityTable {
    name: "spaces",
    id_column: "space_id",
    id_field: "spaceId",
    columns: &[],
    rows: None,
};

pub(super) const LAYERS: EntityTable = EntityTable {
    name: "layers",
    id_column: "layer_id",
    id_field: "layerId",
    columns: &[("space_id", "spaceId")],
    rows: Some(EntityRows {
        table: "layer_parents",
        column: "parent_layer_id",
        field: "parentLayerIds",
    }),
};

pub(super) const WORKTREES: EntityTable = EntityTable {
    name: "worktrees",
    id_column: "worktree_id",
    id_field: "worktreeId",
    columns: &[
        ("space_id", "spaceId"),
        ("active_operation_id", "activeOperationId"),
        ("filesystem_identity", "filesystemIdentity"),
    ],
    rows: None,
};

pub(super) const MARKERS: EntityTable = EntityTable {
    name: "markers",
    id_column: "marker_id",
    id_field: "markerId",
    columns: &[("space_id", "spaceId"), ("target_step_id", "targetStepId")],
    rows: Some(EntityRows {
        table: "marker_proofs",
        column: "proof_id",
        field: "proofIds",
    }),
};

pub(super) const RELEASES: EntityTable = EntityTable {
    name: "releases",
    id_column: "release_id",
    id_field: "releaseId",
    columns: &[("space_id", "spaceId"), ("target_step_id", "targetStepId")],
    rows: Some(EntityRows {
        table: "release_proofs",
        column: "proof_id",
        field: "proofIds",
    }),
};

pub(super) const RELEASE_PUBLICATIONS: EntityTable = EntityTable {
    name: "release_publications",
    id_column: "release_publication_id",
    id_field: "releasePublicationId",
    columns: &[("release_id", "releaseId"), ("space_id", "spaceId")],
    rows: None,
};

/// A row as stored.
pub(super) struct EntityRow {
    pub(super) payload: String,
    columns: Vec<String>,
    /// The values of `EntityTable::rows`, in order.
    listed: Vec<String>,
}

impl EntityTable {
    pub(super) fn read(
        &self,
        connection: &Connection,
        id: &str,
    ) -> rusqlite::Result<Option<EntityRow>> {
        let mut selected = String::from("payload_json");
        for (column, _) in self.columns {
            selected.push_str(", ");
            selected.push_str(column);
        }
        let row = connection
            .prepare_cached(&format!(
                "SELECT {selected} FROM {} WHERE {}=?1",
                self.name, self.id_column
            ))?
            .query_row([id], |row| {
                Ok(EntityRow {
                    payload: row.get(0)?,
                    columns: (1..=self.columns.len())
                        .map(|column| row.get(column))
                        .collect::<rusqlite::Result<_>>()?,
                    listed: Vec::new(),
                })
            })
            .optional()?;
        let Some(mut row) = row else {
            return Ok(None);
        };
        let Some(rows) = &self.rows else {
            return Ok(Some(row));
        };
        row.listed = connection
            .prepare_cached(&format!(
                "SELECT {} FROM {} WHERE {}=?1 ORDER BY ordinal",
                rows.column, rows.table, self.id_column
            ))?
            .query_map([id], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(Some(row))
    }

    /// What the row of `id` holds beside its payload that the payload does not
    /// say.
    pub(super) fn divergence(&self, id: &str, row: &EntityRow, payload: &Value) -> Option<String> {
        let says =
            |field: &str, stored: &str| payload.get(field).and_then(Value::as_str) == Some(stored);
        let repeated = std::iter::once((self.id_column, self.id_field, id)).chain(
            self.columns
                .iter()
                .zip(&row.columns)
                .map(|((column, field), stored)| (*column, *field, stored.as_str())),
        );
        for (column, field, stored) in repeated {
            if !says(field, stored) {
                return Some(format!(
                    "column {column} differs from payload field {field}"
                ));
            }
        }
        let rows = self.rows.as_ref()?;
        let listed = payload.get(rows.field).and_then(Value::as_array);
        let same = listed
            .into_iter()
            .flatten()
            .map(Value::as_str)
            .eq(row.listed.iter().map(|value| Some(value.as_str())));
        (!same).then(|| format!("{} differs from payload field {}", rows.table, rows.field))
    }
}
