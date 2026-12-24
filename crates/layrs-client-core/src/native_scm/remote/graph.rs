//! Bounded transfer graph; all cached data lives within this one verified closure.
use super::*;
use layrs_store_local::scm_v1::checkout::{
    projection_tree_id, CheckoutProjectionContent, CheckoutProjectionEntry,
};

#[derive(Default)]
pub(super) struct GraphObjects {
    pub(super) objects: BTreeMap<StoreObjectId, CanonicalObject>,
    pub(super) steps: BTreeMap<StepId, Step>,
    manifests: BTreeMap<FileId, FileManifestId>,
    chunks: chunk_spool::ChunkSpool,
    pub(super) metadata_bytes: usize,
}
impl GraphObjects {
    pub(super) fn has_conflicts(&self, step: &StepId) -> RemoteResult<bool> {
        let step = self
            .steps
            .get(step)
            .ok_or(NativeRemoteError::Invalid("missing Step"))?;
        let mut pending = vec![step.root_tree_id().clone()];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let Some(CanonicalObject::Tree(tree)) = self.objects.get(&StoreObjectId::Tree(id))
            else {
                return Err(NativeRemoteError::Invalid("missing Tree"));
            };
            for entry in tree.entries() {
                match entry.target() {
                    TreeEntryTarget::Conflict { .. } => return Ok(true),
                    TreeEntryTarget::Tree { tree_id } => pending.push(tree_id.clone()),
                    _ => (),
                }
            }
        }
        Ok(false)
    }
    pub(super) fn file_bytes(&self, id: &FileId) -> RemoteResult<Vec<u8>> {
        let manifest = self.manifest(id)?;
        if manifest.byte_length() > MAX_OBJECT {
            return Err(NativeRemoteError::Invalid("file exceeds limit"));
        }
        Ok(manifest
            .reconstruct(|id| self.chunks.get(id).ok().map(|chunk| chunk.bytes().to_vec()))?)
    }
    pub(super) fn manifest(&self, id: &FileId) -> RemoteResult<&FileManifest> {
        let manifest_id = self
            .manifests
            .get(id)
            .ok_or(NativeRemoteError::Invalid("missing File manifest"))?;
        let Some(CanonicalObject::FileManifest(manifest)) = self
            .objects
            .get(&StoreObjectId::FileManifest(manifest_id.clone()))
        else {
            return Err(NativeRemoteError::Invalid("missing File manifest"));
        };
        Ok(manifest)
    }
    /// Refuses a Conflict whose payload does not reconstruct its origins.
    pub(super) fn verify_conflict_payload(&self, id: &ConflictId) -> RemoteResult<()> {
        let Some(CanonicalObject::Conflict(conflict)) =
            self.objects.get(&StoreObjectId::Conflict(id.clone()))
        else {
            return Err(NativeRemoteError::Invalid("missing fetched Conflict"));
        };
        let parsed = layrs_weave::graph_merge::PlannedConflict::from_canonical_bytes(
            conflict.canonical_json(),
        )
        .map_err(|_| NativeRemoteError::Invalid("invalid Conflict"))?;
        if parsed
            .payload_file_ids()
            .map_err(|_| NativeRemoteError::Invalid("invalid Conflict payload"))?
            .is_empty()
        {
            return Ok(());
        }
        let mut payload = BTreeMap::new();
        let mut total = 0u64;
        for id in conflict_references(conflict)?
            .1
            .iter()
            .filter_map(TreeEntryTarget::file_id)
        {
            if payload.contains_key(id) {
                continue;
            }
            total = total
                .checked_add(self.manifest(id)?.byte_length())
                .filter(|total| *total <= MAX_TOTAL as u64)
                .ok_or(NativeRemoteError::Invalid("Conflict payload limit"))?;
            payload.insert(id.clone(), self.file_bytes(id)?);
        }
        parsed.validate_payload(&payload, None).map_err(|_| {
            NativeRemoteError::Invalid("Conflict payload does not reconstruct its origins")
        })
    }
    pub(super) fn write_file(
        &self,
        id: &FileId,
        output: &mut (impl Write + ?Sized),
    ) -> RemoteResult<u64> {
        let manifest = self.manifest(id)?;
        if manifest.chunks().len() > MAX_FILE_CHUNKS {
            return Err(NativeRemoteError::Invalid("file exceeds limit"));
        }
        let mut verifier = manifest.verifier();
        for reference in manifest.chunks() {
            let chunk = self.chunks.get(reference.chunk_id())?;
            verifier.push(chunk.bytes())?;
            output.write_all(chunk.bytes())?;
        }
        verifier.finish()?;
        Ok(manifest.byte_length())
    }
    pub(super) fn verify_file(&self, manifest: &FileManifest) -> RemoteResult<()> {
        if manifest.chunks().len() > MAX_FILE_CHUNKS {
            return Err(NativeRemoteError::Invalid("file exceeds limit"));
        }
        let mut verifier = manifest.verifier();
        for reference in manifest.chunks() {
            let chunk = self.chunks.get(reference.chunk_id())?;
            verifier.push(chunk.bytes())?;
        }
        Ok(verifier.finish()?)
    }
    pub(super) fn verify_all_files(
        &self,
        mut check: impl FnMut() -> RemoteResult<()>,
    ) -> RemoteResult<()> {
        // Verification streams one chunk at a time: its work is the closure's
        // logical size, which is unbounded like the files (ADR 0027).
        for object in self.objects.values() {
            check()?;
            if let CanonicalObject::FileManifest(manifest) = object {
                self.verify_file(manifest)?;
            }
        }
        Ok(())
    }
    /// Runner inputs contain leaves only, so every named directory must have a
    /// representable descendant. The already verified closure supplies metadata;
    /// this check neither reads file content nor grants any additional authority.
    pub(super) fn validate_runner_namespace(&self, step: &StepId) -> RemoteResult<()> {
        let step = self
            .steps
            .get(step)
            .ok_or(NativeRemoteError::Invalid("missing target Step"))?;
        let mut pending = vec![(step.root_tree_id(), 0usize)];
        let mut logical_entries = 0usize;
        while let Some((id, depth)) = pending.pop() {
            if depth > 128 {
                return Err(NativeRemoteError::Invalid("checkout exceeds limits"));
            }
            let Some(CanonicalObject::Tree(tree)) =
                self.objects.get(&StoreObjectId::Tree(id.clone()))
            else {
                return Err(NativeRemoteError::Invalid("missing Tree"));
            };
            // Count every placement, including aliases and Tombstones. Object-ID
            // deduplication would hide potentially unbounded namespace expansion.
            logical_entries = logical_entries
                .checked_add(tree.entries().len())
                .filter(|n| *n <= MAX_OBJECTS)
                .ok_or(NativeRemoteError::Invalid("checkout exceeds limits"))?;
            let mut has_live_entry = false;
            for entry in tree.entries() {
                match entry.target() {
                    TreeEntryTarget::Tree { tree_id } => {
                        pending.push((tree_id, depth + 1));
                    }
                    TreeEntryTarget::File { .. } | TreeEntryTarget::Symlink { .. } => (),
                    TreeEntryTarget::Tombstone { .. } => continue,
                    TreeEntryTarget::Conflict { .. } => {
                        return Err(NativeRemoteError::Invalid(
                            "unresolved conflict cannot be materialized",
                        ));
                    }
                }
                has_live_entry = true;
            }
            // A Tree containing only subtrees is checked through its descendants;
            // any finite empty branch eventually reaches this refusal.
            if depth != 0 && !has_live_entry {
                return Err(NativeRemoteError::Invalid(
                    "runner inputs cannot represent empty directories",
                ));
            }
        }
        Ok(())
    }
    pub(super) fn entries(&self, step: &StepId) -> RemoteResult<Vec<CheckoutEntry>> {
        let projection = self.projection(step)?;
        let total = projection
            .iter()
            .map(|entry| match &entry.content {
                CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
                CheckoutProjectionContent::Symlink { target } => target.len() as u64,
            })
            .sum::<u64>();
        if total > MAX_TOTAL as u64 {
            return Err(NativeRemoteError::Invalid(
                "in-memory checkout exceeds limits",
            ));
        }
        projection
            .into_iter()
            .map(|entry| {
                Ok(CheckoutEntry {
                    path: entry.path,
                    content: match entry.content {
                        CheckoutProjectionContent::File {
                            file_id,
                            executable,
                            ..
                        } => CheckoutContent::File {
                            bytes: self.file_bytes(&file_id)?,
                            executable,
                        },
                        CheckoutProjectionContent::Symlink { target } => {
                            CheckoutContent::Symlink { target }
                        }
                    },
                })
            })
            .collect()
    }
    pub(super) fn projection(&self, step: &StepId) -> RemoteResult<Vec<CheckoutProjectionEntry>> {
        let step = self
            .steps
            .get(step)
            .ok_or(NativeRemoteError::Invalid("missing target Step"))?;
        let mut entries = Vec::new();
        let mut total = 0u64;
        let mut pending = vec![(String::new(), step.root_tree_id().clone(), 0usize)];
        while let Some((prefix, id, depth)) = pending.pop() {
            if depth > 128 || entries.len() + pending.len() > MAX_OBJECTS {
                return Err(NativeRemoteError::Invalid("checkout exceeds limits"));
            }
            let Some(CanonicalObject::Tree(tree)) = self.objects.get(&StoreObjectId::Tree(id))
            else {
                return Err(NativeRemoteError::Invalid("missing Tree"));
            };
            for entry in tree.entries() {
                let path = if prefix.is_empty() {
                    entry.name().as_str().into()
                } else {
                    format!("{prefix}/{}", entry.name().as_str())
                };
                let content = match entry.target() {
                    TreeEntryTarget::Tree { tree_id } => {
                        pending.push((path, tree_id.clone(), depth + 1));
                        continue;
                    }
                    TreeEntryTarget::File { file_id } => CheckoutProjectionContent::File {
                        file_id: file_id.clone(),
                        byte_length: self.manifest(file_id)?.byte_length(),
                        executable: entry.executable(),
                    },
                    TreeEntryTarget::Symlink { symlink_id } => {
                        let Some(CanonicalObject::Symlink(link)) = self
                            .objects
                            .get(&StoreObjectId::Symlink(symlink_id.clone()))
                        else {
                            return Err(NativeRemoteError::Invalid("missing symlink"));
                        };
                        CheckoutProjectionContent::Symlink {
                            target: link.target().into(),
                        }
                    }
                    TreeEntryTarget::Tombstone { .. } => continue,
                    TreeEntryTarget::Conflict { .. } => {
                        return Err(NativeRemoteError::Invalid(
                            "unresolved conflict cannot be materialized",
                        ));
                    }
                };
                total = total
                    .checked_add(match &content {
                        CheckoutProjectionContent::File { byte_length, .. } => *byte_length,
                        CheckoutProjectionContent::Symlink { target } => target.len() as u64,
                    })
                    .ok_or(NativeRemoteError::Invalid("checkout exceeds limits"))?;
                entries.push(CheckoutProjectionEntry { path, content });
            }
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        projection_tree_id(&entries)?;
        Ok(entries)
    }
    fn check_room(&self) -> RemoteResult<()> {
        if self.objects.len() + self.chunks.len() >= MAX_OBJECTS {
            return Err(NativeRemoteError::Invalid(
                "this history has more than 100000 objects, the most a transfer carries",
            ));
        }
        Ok(())
    }
    pub(super) fn insert(&mut self, object: CanonicalObject) -> RemoteResult<()> {
        if self.contains(&object.object_id()) {
            return Ok(());
        }
        self.check_room()?;
        if let CanonicalObject::ChunkRaw(chunk) = object {
            if chunk.bytes().len() as u64 > MAX_OBJECT {
                return Err(NativeRemoteError::Invalid("chunk exceeds limit"));
            }
            self.chunks.insert(&chunk)?;
            return Ok(());
        }
        self.metadata_bytes = self
            .metadata_bytes
            .checked_add(encode(&object)?.1.len())
            .filter(|bytes| *bytes <= MAX_TOTAL)
            .ok_or(NativeRemoteError::Invalid(
                "closure metadata exceeds limits",
            ))?;
        if let CanonicalObject::Step(step) = &object {
            self.steps.insert(step.id().clone(), step.clone());
        }
        if let CanonicalObject::FileManifest(manifest) = &object {
            self.manifests
                .entry(manifest.file_id().clone())
                .and_modify(|id| {
                    if manifest.id() < id {
                        *id = manifest.id().clone();
                    }
                })
                .or_insert_with(|| manifest.id().clone());
        }
        self.objects.insert(object.object_id(), object);
        Ok(())
    }
    #[cfg(test)]
    pub(super) fn has_manifest(&self, id: &FileId) -> bool {
        self.manifests.contains_key(id)
    }
    fn contains(&self, id: &StoreObjectId) -> bool {
        match id {
            StoreObjectId::ChunkRaw(id) => self.chunks.contains(id),
            _ => self.objects.contains_key(id),
        }
    }
    /// What a publication uploads, phase by phase: an object only names
    /// objects of earlier phases or of its own. Steps and Products travel in
    /// the transaction.
    pub(super) fn uploads(&self) -> RemoteResult<[BTreeMap<ObjectDescriptor, StoreObjectId>; 3]> {
        let mut phases = <[BTreeMap<_, _>; 3]>::default();
        for (id, length) in self.chunks.descriptors() {
            let descriptor = identity_descriptor(ObjectKind::Chunk, id.as_str(), length)?;
            phases[0].insert(descriptor, StoreObjectId::ChunkRaw(id));
        }
        for (id, object) in &self.objects {
            let phase = match object {
                CanonicalObject::Step(_) | CanonicalObject::Product(_) => continue,
                CanonicalObject::FileManifest(_) => 1,
                _ => 2,
            };
            let (kind, bytes) = encode(object)?;
            let descriptor = identity_descriptor(kind, id.as_str(), bytes.len() as u64)?;
            phases[phase].insert(descriptor, id.clone());
        }
        Ok(phases)
    }
    /// The canonical bytes of one object of this closure.
    pub(super) fn encoded(&self, id: &StoreObjectId) -> RemoteResult<Vec<u8>> {
        Ok(match id {
            StoreObjectId::ChunkRaw(id) => {
                encode(&CanonicalObject::ChunkRaw(self.chunks.get(id)?))?.1
            }
            _ => {
                let object = self.objects.get(id);
                encode(object.ok_or(NativeRemoteError::Invalid("missing upload object"))?)?.1
            }
        })
    }
    pub(super) fn chunk_descriptors(&self) -> Vec<(ChunkId, u64)> {
        self.chunks.descriptors()
    }
    pub(super) fn read_chunk(&self, id: &ChunkId) -> layrs_store::scm::Result<Vec<u8>> {
        self.chunks
            .get(id)
            .map(|chunk| chunk.bytes().to_vec())
            .map_err(|error| layrs_store::scm::StoreError::Corruption {
                message: error.to_string(),
            })
    }
    /// Reads from the Store the chunks of `ids` that `add_local` only named.
    pub(super) fn hold<'a>(
        &mut self,
        workspace: &NativeWorkspace,
        ids: impl IntoIterator<Item = &'a ChunkId>,
    ) -> RemoteResult<()> {
        let named: Vec<_> = ids
            .into_iter()
            .filter(|id| !self.chunks.is_spooled(id))
            .collect();
        if named.is_empty() {
            return Ok(());
        }
        let store = workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        for id in named {
            let chunk = reader
                .get_chunk(id)?
                .ok_or(NativeRemoteError::Invalid("missing local chunk"))?;
            self.chunks.insert(&chunk)?;
        }
        Ok(())
    }
    pub(super) fn dag(&self) -> RemoteResult<StepDag> {
        StepDag::from_steps(self.steps.values()).map_err(graph_error)
    }
    pub(super) fn local(workspace: &NativeWorkspace, state: &WorkspaceState) -> RemoteResult<Self> {
        let mut result = Self::default();
        result.add_local(workspace, state)?;
        Ok(result)
    }
    /// Adds what `state` names and this complete closure lacks. Every added
    /// File is read and verified in the Store; its chunks are only named, and
    /// `hold` reads those whose bytes are needed.
    pub(super) fn add_local(
        &mut self,
        workspace: &NativeWorkspace,
        state: &WorkspaceState,
    ) -> RemoteResult<()> {
        let store = workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let mut verified_files = BTreeSet::new();
        let mut verification_bytes = 0u64;
        let mut pending: Vec<_> = state
            .view
            .layer_heads()
            .iter()
            .flat_map(|h| h.step_ids())
            .cloned()
            .map(StoreObjectId::Step)
            .collect();
        pending.extend(
            reader
                .products_in_space(state.space.id())?
                .into_iter()
                .map(StoreObjectId::Product),
        );
        for id in state.view.marker_ids() {
            let marker = reader
                .get_marker(id)?
                .ok_or(NativeRemoteError::Invalid("missing local Marker"))?;
            pending.push(StoreObjectId::Step(marker.target_step_id().clone()));
        }
        for id in state.view.release_ids() {
            let release = reader
                .get_release(id)?
                .ok_or(NativeRemoteError::Invalid("missing local Release"))?;
            pending.push(StoreObjectId::Step(release.target_step_id().clone()));
        }
        while let Some(id) = pending.pop() {
            if self.contains(&id) {
                continue;
            }
            let object = match id {
                StoreObjectId::Product(id) => {
                    let product = reader
                        .get_product(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local Product"))?;
                    pending.extend(product.direct_dependencies());
                    CanonicalObject::Product(product)
                }
                StoreObjectId::Step(id) => {
                    let step = reader
                        .get_step(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local Step"))?;
                    pending.extend(
                        step.parent_step_ids()
                            .iter()
                            .cloned()
                            .map(StoreObjectId::Step),
                    );
                    pending.push(StoreObjectId::Tree(step.root_tree_id().clone()));
                    CanonicalObject::Step(step)
                }
                StoreObjectId::Tree(id) => {
                    let tree = reader
                        .get_tree(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local Tree"))?;
                    for e in tree.entries() {
                        match e.target() {
                            TreeEntryTarget::Tree { tree_id } => {
                                pending.push(StoreObjectId::Tree(tree_id.clone()))
                            }
                            TreeEntryTarget::File { file_id } => {
                                if !verified_files.insert(file_id.clone()) {
                                    continue;
                                }
                                pending.push(StoreObjectId::FileManifest(Self::local_manifest(
                                    &reader,
                                    file_id,
                                    &mut verification_bytes,
                                )?));
                            }
                            TreeEntryTarget::Symlink { symlink_id } => {
                                pending.push(StoreObjectId::Symlink(symlink_id.clone()))
                            }
                            TreeEntryTarget::Tombstone { tombstone_id } => {
                                pending.push(StoreObjectId::Tombstone(tombstone_id.clone()))
                            }
                            TreeEntryTarget::Conflict { conflict_id } => {
                                pending.push(StoreObjectId::Conflict(conflict_id.clone()))
                            }
                        }
                    }
                    CanonicalObject::Tree(tree)
                }
                StoreObjectId::FileManifest(id) => {
                    let m = reader
                        .get_file_manifest(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local manifest"))?;
                    // A `whole` file travels as the v1 file of the same
                    // FileId (council s13 Q5): servers name chunks in the
                    // chunk domain.
                    if m.chunks_are_whole() {
                        let [part] = m.chunks() else {
                            return Err(NativeRemoteError::Invalid("invalid whole manifest"));
                        };
                        let whole = reader
                            .get_chunk(part.chunk_id())?
                            .ok_or(NativeRemoteError::Invalid("missing local chunk"))?;
                        let (chunk, manifest) = v1_file(&whole, m.file_id())?;
                        self.insert(CanonicalObject::ChunkRaw(chunk))?;
                        self.insert(CanonicalObject::FileManifest(manifest))?;
                        continue;
                    }
                    for chunk in m.chunks() {
                        self.check_room()?;
                        self.chunks
                            .name(chunk.chunk_id().clone(), chunk.byte_length());
                    }
                    CanonicalObject::FileManifest(m)
                }
                StoreObjectId::Symlink(id) => CanonicalObject::Symlink(
                    reader
                        .get_symlink(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local symlink"))?,
                ),
                StoreObjectId::Conflict(id) => {
                    let conflict = reader
                        .get_conflict(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local Conflict"))?;
                    let (origins, targets) = conflict_references(&conflict)?;
                    pending.extend(origins.into_iter().map(StoreObjectId::Step));
                    for target in targets {
                        match target {
                            TreeEntryTarget::Tree { tree_id } => {
                                pending.push(StoreObjectId::Tree(tree_id))
                            }
                            TreeEntryTarget::Symlink { symlink_id } => {
                                pending.push(StoreObjectId::Symlink(symlink_id))
                            }
                            TreeEntryTarget::File { file_id } => {
                                if !verified_files.insert(file_id.clone()) {
                                    continue;
                                }
                                pending.push(StoreObjectId::FileManifest(Self::local_manifest(
                                    &reader,
                                    &file_id,
                                    &mut verification_bytes,
                                )?));
                            }
                            _ => {
                                return Err(NativeRemoteError::Invalid(
                                    "unsupported Conflict term",
                                ));
                            }
                        }
                    }
                    CanonicalObject::Conflict(conflict)
                }
                StoreObjectId::Tombstone(id) => CanonicalObject::Tombstone(
                    reader
                        .get_tombstone(&id)?
                        .ok_or(NativeRemoteError::Invalid("missing local tombstone"))?,
                ),
                _ => return Err(NativeRemoteError::Invalid("unsupported local object")),
            };
            self.insert(object)?;
        }
        self.dag()?;
        Ok(())
    }
    fn local_manifest(
        reader: &NativeScmReader<'_>,
        id: &FileId,
        work: &mut u64,
    ) -> RemoteResult<FileManifestId> {
        // Logical work only (verification streams); unbounded (ADR 0027).
        let FileAvailability::Present(file) = reader.file_availability_with_budget(
            id,
            MAX_FILE_CHUNKS + 2_048,
            usize::MAX,
            128,
            MAX_FILE_CHUNKS,
        )?
        else {
            return Err(NativeRemoteError::Invalid("missing local File"));
        };
        for manifest_id in file.verified_manifest_ids() {
            let manifest = reader
                .get_file_manifest(manifest_id)?
                .ok_or(NativeRemoteError::Invalid("missing local File manifest"))?;
            if manifest.chunks().len() > MAX_FILE_CHUNKS {
                return Err(NativeRemoteError::Invalid("file exceeds limit"));
            }
            let metadata = serde_jcs::to_vec(&manifest)?.len() as u64;
            *work = work
                .saturating_add(manifest.byte_length())
                .saturating_add(metadata);
        }
        Ok(file.verified_manifest_ids()[0].clone())
    }
}

/// The v1 file of the same FileId as the `whole` chunk `whole`: its chunk
/// named in the chunk domain and its `deterministic_fixed` manifest, what a
/// server holds (council s13 Q5).
pub(super) fn v1_file(
    whole: &layrs_core::scm::Chunk,
    file_id: &FileId,
) -> RemoteResult<(layrs_core::scm::Chunk, FileManifest)> {
    // A verified whole chunk is named by its FileId: the bytes are hashed
    // once more, in the chunk domain, and the FileId is not.
    if !whole.is_whole() || whole.id() != &ChunkId::of_whole_file(file_id) {
        return Err(NativeRemoteError::Invalid("whole file identity mismatch"));
    }
    let chunk = layrs_core::scm::Chunk::new(whole.bytes().to_vec())?;
    let length = whole.byte_length();
    let manifest = FileManifest::new(
        file_id.clone(),
        length,
        layrs_core::scm::fixed_chunking(length),
        vec![layrs_core::scm::FileChunk::new(
            chunk.id().clone(),
            0,
            length,
        )?],
    )?;
    Ok((chunk, manifest))
}

/// The object `key` names when it is the v1 chunk or manifest of a File
/// this Store keeps `whole` and admitted to `space`; `None` otherwise.
pub(super) fn v1_equivalent(
    reader: &NativeScmReader<'_>,
    file_id: &FileId,
    space: &SpaceId,
    key: &StoreObjectId,
) -> RemoteResult<Option<CanonicalObject>> {
    let chunk_id = ChunkId::of_whole_file(file_id);
    if !reader.object_admitted_to_space(&StoreObjectId::ChunkRaw(chunk_id.clone()), space)? {
        return Ok(None);
    }
    // Every call reads and verifies this Store's whole chunk: a corrupt one
    // fails here, as on the admitted path (council s16 r3).
    let whole = match reader.get_chunk(&chunk_id)? {
        Some(whole) if whole.is_whole() => whole,
        _ => return Ok(None),
    };
    // The v1 manifest depends on the File's bytes alone, and a receive asks
    // for it next to the chunk: the last few manifests (never their bytes)
    // are kept, so the chunk is hashed in its domain once per File.
    thread_local! {
        static MANIFESTS: std::cell::RefCell<std::collections::VecDeque<FileManifest>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    }
    let cached = MANIFESTS.with(|kept| {
        kept.borrow()
            .iter()
            .find(|manifest| manifest.file_id() == file_id)
            .cloned()
    });
    let remember = |manifest: &FileManifest| {
        MANIFESTS.with(|kept| {
            let mut kept = kept.borrow_mut();
            if kept.len() >= 64 {
                kept.pop_front();
            }
            kept.push_back(manifest.clone());
        })
    };
    match key {
        StoreObjectId::FileManifest(id) => {
            let manifest = match cached {
                Some(manifest) => manifest,
                None => {
                    let (_, manifest) = v1_file(&whole, file_id)?;
                    remember(&manifest);
                    manifest
                }
            };
            Ok((manifest.id() == id).then_some(CanonicalObject::FileManifest(manifest)))
        }
        StoreObjectId::ChunkRaw(id) => {
            let (chunk, manifest) = v1_file(&whole, file_id)?;
            if cached.is_none() {
                remember(&manifest);
            }
            Ok((chunk.id() == id).then_some(CanonicalObject::ChunkRaw(chunk)))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
#[path = "graph_runner_tests.rs"]
mod runner_tests;
