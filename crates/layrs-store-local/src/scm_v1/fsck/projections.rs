//! Manifest reconstruction, Tree closure and Product rows.
use super::*;
impl Context<'_> {
    pub(super) fn reconstruct_manifest_streaming(
        &mut self,
        manifest: &layrs_core::scm::FileManifest,
    ) -> Result<(), String> {
        if manifest.byte_length() > self.file_byte_budget_remaining {
            self.exhaust_bytes("logical File verification");
            return Err("File verification exceeds the audit byte budget".into());
        }
        self.file_byte_budget_remaining -= manifest.byte_length();
        let (cas, catalog) = self
            .catalog()
            .ok_or_else(|| String::from("registered CAS catalog cannot be read"))?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"layrs-file-v1\0");
        let mut reconstructed_length = 0_u64;
        for entry in manifest.chunks() {
            if !self.object_ids.contains_key(entry.chunk_id().as_str()) {
                return Err(format!("missing verified Chunk {}", entry.chunk_id()));
            }
            // The chunk is in the domain the manifest's recipe declares: a
            // whole manifest's chunk is a whole record, any other manifest's
            // never is. The stream below verifies the copy in that record's
            // domain, so no second hash is needed.
            if catalog.whole_record(entry.chunk_id()) != manifest.chunks_are_whole() {
                return Err(format!(
                    "Chunk {} is not named in its manifest's domain",
                    entry.chunk_id()
                ));
            }
            let chunk_length = cas
                .stream_verified_chunk(entry.chunk_id(), |part| {
                    hasher.update(part);
                })
                .map_err(|error| error.to_string())?;
            if chunk_length != entry.byte_length() {
                return Err(format!(
                    "Chunk {} length is {}, expected {}",
                    entry.chunk_id(),
                    chunk_length,
                    entry.byte_length()
                ));
            }
            reconstructed_length = reconstructed_length.saturating_add(chunk_length);
        }
        if reconstructed_length != manifest.byte_length() {
            return Err(format!(
                "reconstructed length is {reconstructed_length}, expected {}",
                manifest.byte_length()
            ));
        }
        let actual = format!("blake3:{}", hasher.finalize().to_hex());
        if actual != manifest.file_id().as_str() {
            return Err(format!(
                "reconstructed FileId is {actual}, expected {}",
                manifest.file_id()
            ));
        }
        Ok(())
    }

    /// Every object a Tree names is there, and a Product's row has its
    /// logical id.
    pub(super) fn check_tree_closure(&mut self) -> Result<(), FsckError> {
        let objects: Vec<_> = self
            .objects
            .iter()
            .map(|(id, object)| (id.clone(), object.clone()))
            .collect();
        for (source, object) in objects {
            if !self.consume_cpu(1) {
                return Ok(());
            }
            match object {
                CanonicalObject::Product(value) => {
                    let projected: Option<String> = self
                        .connection
                        .query_row(
                            "SELECT product_id FROM products WHERE product_object_id=?1",
                            [value.id().as_str()],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if projected.as_deref() != Some(value.envelope().logical_id()) {
                        self.projection_divergence(
                            "products",
                            value.id().as_str(),
                            "logical ID differs from canonical Product",
                        );
                    }
                }
                CanonicalObject::Tree(value) => {
                    for entry in value.entries() {
                        if !self.consume_cpu(1) {
                            return Ok(());
                        }
                        self.check_tree_target(&source, entry.target())?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn check_tree_target(
        &mut self,
        tree: &str,
        target: &layrs_core::scm::TreeEntryTarget,
    ) -> Result<(), FsckError> {
        let object = target
            .tree_id()
            .map(ToString::to_string)
            .or_else(|| target.conflict_id().map(ToString::to_string))
            .or_else(|| target.symlink_id().map(ToString::to_string))
            .or_else(|| target.tombstone_id().map(ToString::to_string));
        let missing = if let Some(object) = object {
            // An object an unreadable pack may hold is unknown, not missing.
            (!self.object_ids.contains_key(&object) && !self.history_unknowable(&object))
                .then(|| format!("Tree target object {object} is missing"))
        } else if let Some(file_id) = target.file_id() {
            (!self.file_present(file_id)?)
                .then(|| format!("Tree references unavailable FileId {file_id}"))
        } else {
            None
        };
        if let Some(message) = missing {
            self.finding(
                FsckFindingCode::TreeClosureBroken,
                FsckSeverity::Error,
                None,
                Some(tree.to_owned()),
                None,
                message,
            );
        }
        Ok(())
    }

    pub(super) fn projection_divergence(&mut self, table: &str, entity_id: &str, reason: &str) {
        self.finding(
            FsckFindingCode::ProjectionDivergence,
            FsckSeverity::Error,
            None,
            None,
            Some(entity_id.to_owned()),
            format!("{table}: {reason}"),
        );
        if self.report.projection_rebuild_plan.actions.len() < self.max_findings {
            self.report
                .projection_rebuild_plan
                .actions
                .push(ProjectionAction {
                    table: table.to_owned(),
                    entity_id: entity_id.to_owned(),
                    reason: reason.to_owned(),
                });
        }
    }
}
