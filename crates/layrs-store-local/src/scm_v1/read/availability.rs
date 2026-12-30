//! Typed closure and bounded File availability reads.
use super::*;
impl NativeScmReader<'_> {
    pub(super) fn object_exists_typed(&self, id: &StoreObjectId) -> Result<bool> {
        match id {
            // Never read here: a chunk may be large, and its bytes are
            // verified again at every read.
            StoreObjectId::ChunkRaw(_) => self.object_present(id),
            StoreObjectId::FileManifest(id) => {
                self.get_file_manifest(id).map(|value| value.is_some())
            }
            StoreObjectId::Tree(id) => self.get_tree(id).map(|value| value.is_some()),
            StoreObjectId::Symlink(id) => self.get_symlink(id).map(|value| value.is_some()),
            StoreObjectId::Tombstone(id) => self.get_tombstone(id).map(|value| value.is_some()),
            StoreObjectId::Step(id) => self.get_step(id).map(|value| value.is_some()),
            StoreObjectId::RepositoryView(id) => {
                self.get_repository_view(id).map(|value| value.is_some())
            }
            StoreObjectId::Conflict(id) => self.get_conflict(id).map(|value| value.is_some()),
            StoreObjectId::Product(id) => self.get_product(id).map(|value| value.is_some()),
        }
    }

    pub(super) fn require_step(&self, id: &StepId, context: &str) -> Result<Step> {
        self.get_step(id)?.ok_or_else(|| {
            corruption(format!(
                "{context} references missing or unverified Step {id}"
            ))
        })
    }

    /// Whether `step` is one of `heads` or an ancestor of one. A head that is
    /// not here holds nothing.
    pub fn is_held<'h>(
        &self,
        step: &StepId,
        heads: impl IntoIterator<Item = &'h StepId>,
    ) -> Result<bool> {
        let mut known = Vec::new();
        for head in heads {
            if self.get_step(head)?.is_some() {
                known.push(head.clone());
            } else if self.positive {
                // A writer's reader cannot tell a Step it cannot read from one
                // that is not there: never "not held" from it.
                return Err(corruption(format!(
                    "Step DAG references Step {head} that cannot be read"
                )));
            }
        }
        self.steps_reach(known, step)
    }

    /// Whether `target` is one of `steps` or an ancestor of one, the nearest
    /// looked at first.
    pub(super) fn steps_reach(
        &self,
        steps: impl IntoIterator<Item = StepId>,
        target: &StepId,
    ) -> Result<bool> {
        let mut pending: VecDeque<_> = steps.into_iter().collect();
        let mut visited = BTreeSet::new();
        while let Some(candidate) = pending.pop_front() {
            if !visited.insert(candidate.clone()) {
                continue;
            }
            let step = self.require_step(&candidate, "Step DAG")?;
            if &candidate == target {
                return Ok(true);
            }
            pending.extend(step.parent_step_ids().iter().cloned());
        }
        Ok(false)
    }

    /// Resolves and verifies File availability under explicit deterministic
    /// work limits. Limits are charged before every manifest/chunk CAS read,
    /// so an adversarial FileId cannot cause an unbounded pre-admission scan.
    pub fn file_availability_with_budget(
        &self,
        id: &FileId,
        max_rows: usize,
        max_bytes: usize,
        max_manifests: usize,
        max_chunks: usize,
    ) -> Result<FileAvailability> {
        let _span = crate::perf::span("read.file_availability");
        let limits = FileAvailabilityLimits {
            rows: max_rows,
            bytes: max_bytes,
            manifests: max_manifests,
            chunks: max_chunks,
        };
        let mut consumed = FileAvailabilityConsumption::default();
        consumed.charge_rows(1, limits.rows)?;

        let Some(manifest_rows) = self.file_availability_rows(id, limits, &mut consumed)? else {
            return Ok(FileAvailability::Absent);
        };
        self.verify_file_availability(id, limits, &mut consumed, manifest_rows)
    }

    /// Reads every listed manifest and verifies its chunks, charging the
    /// budget before each read.
    fn verify_file_availability(
        &self,
        id: &FileId,
        limits: FileAvailabilityLimits,
        consumed: &mut FileAvailabilityConsumption,
        manifest_rows: Vec<FileManifestId>,
    ) -> Result<FileAvailability> {
        let mut manifests = Vec::with_capacity(manifest_rows.len());
        for manifest_id in manifest_rows {
            let manifest = self.get_file_manifest(&manifest_id)?.ok_or_else(|| {
                corruption(format!(
                    "file {id} references missing or unverified manifest {manifest_id}"
                ))
            })?;
            if manifest.file_id() != id {
                return Err(corruption(format!(
                    "manifest {manifest_id} reconstructs another FileId"
                )));
            }
            consumed.charge_rows(manifest.chunks().len(), limits.rows)?;
            consumed.charge_chunks(manifest.chunks().len(), limits.chunks)?;
            for entry in manifest.chunks() {
                let chunk_bytes = self.preflight_chunk_bytes(entry.chunk_id())?;
                if chunk_bytes > 64 * 1024 * 1024 {
                    return Err(file_budget_exceeded(
                        "individual Chunk bytes",
                        64 * 1024 * 1024,
                    ));
                }
                consumed.charge_bytes(chunk_bytes, limits.bytes)?;
                if u64::try_from(chunk_bytes).ok() != Some(entry.byte_length()) {
                    return Err(corruption(format!(
                        "registered length of Chunk {} disagrees with FileManifest {manifest_id}",
                        entry.chunk_id()
                    )));
                }
            }

            let mut verifier = manifest.verifier();
            for entry in manifest.chunks() {
                let chunk = self.get_chunk(entry.chunk_id())?.ok_or_else(|| {
                    corruption(format!(
                        "manifest {manifest_id} references missing Chunk {}",
                        entry.chunk_id()
                    ))
                })?;
                verifier.push(chunk.bytes()).map_err(core_corruption)?;
            }
            verifier.finish().map_err(core_corruption)?;
            manifests.push(manifest_id);
        }
        FileAvailability::present(id.clone(), manifests)
            .map_err(|error| corruption(error.to_string()))
    }
}
