//! Entity records and the columns and rows SQLite keeps beside them.
use super::*;

impl NativeScmReader<'_> {
    pub(super) fn validate_layer_projection(&self, layer: &Layer) -> Result<()> {
        self.validate_scalar_projections(
            "layers",
            "layer_id",
            layer.id().as_str(),
            layer,
            &[
                ("layer_id", "layerId"),
                ("space_id", "spaceId"),
                ("layer_kind", "kind"),
                ("layer_status", "status"),
            ],
        )?;
        let parents = self.ordered_strings(
            "SELECT ordinal, parent_layer_id FROM layer_parents WHERE layer_id = ?1 ORDER BY ordinal",
            layer.id().as_str(),
        )?;
        if parents
            != layer
                .parent_layer_ids()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        {
            return Err(corruption(format!(
                "layer_parents projection for {} disagrees with payload",
                layer.id()
            )));
        }
        Ok(())
    }

    pub(super) fn validate_proofs(
        &self,
        table: &'static str,
        id_column: &'static str,
        id: &str,
        expected: impl Iterator<Item = String>,
    ) -> Result<()> {
        let sql = format!(
            "SELECT ordinal, proof_id FROM {table} WHERE {id_column} = ?1 ORDER BY ordinal"
        );
        if self.ordered_strings(&sql, id)? != expected.collect::<Vec<_>>() {
            return Err(corruption(format!(
                "{table} projection for {id} disagrees with payload"
            )));
        }
        Ok(())
    }
}
