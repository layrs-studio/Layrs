//! Bounded transfer graph: the objects of one verified closure. What a receive
//! leaves out of it, because the Store admits it, is read there.
use super::closure::named_steps;
use super::download::local::Admitted;
use super::*;
use layrs_store_local::scm_v1::checkout::{
    projection_tree_id, CheckoutProjectionContent, CheckoutProjectionEntry,
};
use std::borrow::Cow;

mod local;
pub(super) use local::{
    content_of, read_admitted, read_object, read_step, v1_equivalent, verify_files, Names,
};

#[derive(Default)]
pub(super) struct GraphObjects {
    pub(super) objects: BTreeMap<StoreObjectId, CanonicalObject>,
    pub(super) steps: BTreeMap<StepId, Step>,
    manifests: BTreeMap<FileId, FileManifestId>,
    chunks: chunk_spool::ChunkSpool,
    pub(super) metadata_bytes: usize,
    /// Whether these objects leave the Store, rather than come to it.
    pub(super) published: bool,
}
impl GraphObjects {
    /// The object `id`, from the Store when this graph leaves it out.
    pub(super) fn object(
        &self,
        id: &StoreObjectId,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<Cow<'_, CanonicalObject>> {
        match (self.objects.get(id), held) {
            (Some(object), _) => Ok(Cow::Borrowed(object)),
            (None, Some(reader)) => read_admitted(reader, id).map(Cow::Owned),
            (None, None) => Err(NativeRemoteError::Invalid("missing object")),
        }
    }
    /// Visits the Trees `roots` and those below them, once each.
    pub(super) fn visit_trees<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a TreeId>,
        held: Option<&NativeScmReader>,
        mut visit: impl FnMut(&Tree),
    ) -> RemoteResult<()> {
        let mut pending: Vec<_> = roots.into_iter().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let object = self.object(&StoreObjectId::Tree(id), held)?;
            let CanonicalObject::Tree(tree) = object.as_ref() else {
                unreachable!("read by its typed id")
            };
            let entries = tree.entries().iter();
            pending.extend(entries.filter_map(|entry| entry.target().tree_id().cloned()));
            visit(tree);
        }
        Ok(())
    }
    /// The Conflicts that the Trees `roots` and those below them place.
    pub(super) fn conflicts_under<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a TreeId>,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<BTreeSet<ConflictId>> {
        let mut conflicts = BTreeSet::new();
        self.visit_trees(roots, held, |tree| {
            let entries = tree.entries().iter();
            conflicts.extend(entries.filter_map(|entry| entry.target().conflict_id().cloned()));
        })?;
        Ok(conflicts)
    }
    pub(super) fn has_conflicts(
        &self,
        step: &StepId,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<bool> {
        let step = self.step(step, held)?;
        let conflicts = self.conflicts_under([step.root_tree_id()], held)?;
        Ok(!conflicts.is_empty())
    }
    pub(super) fn step(
        &self,
        id: &StepId,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<Cow<'_, Step>> {
        match (self.steps.get(id), held) {
            (Some(step), _) => Ok(Cow::Borrowed(step)),
            (None, Some(reader)) => read_step(reader, id).map(Cow::Owned),
            (None, None) => Err(NativeRemoteError::Invalid("missing Step")),
        }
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
        let projection = self.projection(step, None)?;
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
    pub(super) fn projection(
        &self,
        step: &StepId,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<Vec<CheckoutProjectionEntry>> {
        let step = self.step(step, held)?;
        let mut entries = Vec::new();
        let mut total = 0u64;
        let mut pending = vec![(String::new(), step.root_tree_id().clone(), 0usize)];
        while let Some((prefix, id, depth)) = pending.pop() {
            if depth > 128 || entries.len() + pending.len() > MAX_OBJECTS {
                return Err(NativeRemoteError::Invalid("checkout exceeds limits"));
            }
            let tree = self.object(&StoreObjectId::Tree(id), held)?;
            let CanonicalObject::Tree(tree) = tree.as_ref() else {
                unreachable!("read by its typed id")
            };
            let lengths = self.file_lengths(tree, held)?;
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
                        byte_length: *lengths
                            .get(file_id)
                            .ok_or(NativeRemoteError::Invalid("missing File"))?,
                        executable: entry.executable(),
                    },
                    TreeEntryTarget::Symlink { symlink_id } => {
                        let link =
                            self.object(&StoreObjectId::Symlink(symlink_id.clone()), held)?;
                        let CanonicalObject::Symlink(link) = link.as_ref() else {
                            unreachable!("read by its typed id")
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
    /// The lengths of the Files that `tree` places.
    fn file_lengths(
        &self,
        tree: &Tree,
        held: Option<&NativeScmReader>,
    ) -> RemoteResult<BTreeMap<FileId, u64>> {
        let mut lengths = BTreeMap::new();
        let mut absent = Vec::new();
        for id in tree.entries().iter().filter_map(|e| e.target().file_id()) {
            match self.manifests.contains_key(id) {
                true => drop(lengths.insert(id.clone(), self.manifest(id)?.byte_length())),
                false => absent.push(id),
            }
        }
        if let Some(reader) = held {
            lengths.extend(reader.file_lengths_metadata(absent)?);
        }
        Ok(lengths)
    }
    /// Whether one more object fits, of `metadata` bytes unless it is a chunk.
    fn has_room(&self, metadata: usize) -> bool {
        self.objects.len() + self.chunks.len() < MAX_OBJECTS
            && self.metadata_bytes + metadata <= MAX_TOTAL
    }
    fn full(&self) -> NativeRemoteError {
        NativeRemoteError::Invalid(match self.published {
            true => {
                "the unpublished Steps hold more than 100000 objects or 256 MiB of folders, the \
                 most a publication carries: `layrs squash` makes one Step of a linear range, \
                 without what only its older Steps hold"
            }
            false => {
                "this history holds more than 100000 objects or 256 MiB of folders, the most a \
                 transfer carries: take some of its paths with `layrs remote clone-partial`"
            }
        })
    }
    pub(super) fn insert(&mut self, object: CanonicalObject) -> RemoteResult<()> {
        self.insert_making_room(object, |_| Ok(()))
    }
    /// Calls `make_room` before it refuses an object that does not fit.
    pub(super) fn insert_making_room(
        &mut self,
        object: CanonicalObject,
        make_room: impl FnOnce(&mut Self) -> RemoteResult<()>,
    ) -> RemoteResult<()> {
        if self.contains(&object.object_id()) {
            return Ok(());
        }
        let metadata = match &object {
            CanonicalObject::ChunkRaw(_) => 0,
            object => encode(object)?.1.len(),
        };
        if !self.has_room(metadata) {
            make_room(self)?;
        }
        if !self.has_room(metadata) {
            return Err(self.full());
        }
        if let CanonicalObject::ChunkRaw(chunk) = object {
            if chunk.bytes().len() as u64 > MAX_OBJECT {
                return Err(NativeRemoteError::Invalid("chunk exceeds limit"));
            }
            return self.chunks.insert(&chunk);
        }
        self.metadata_bytes += metadata;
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
    /// Whether a File is here with all its chunks, or another object.
    pub(super) fn has(&self, target: &TreeEntryTarget) -> bool {
        match local::target_object(target) {
            Some(id) => self.contains(&id),
            None => target.file_id().is_some_and(|id| self.has_file(id)),
        }
    }
    pub(super) fn has_file(&self, id: &FileId) -> bool {
        self.manifest(id).is_ok_and(|manifest| {
            let mut chunks = manifest.chunks().iter();
            chunks.all(|chunk| self.chunks.contains(chunk.chunk_id()))
        })
    }
    /// Drops what `names` does not contain: a server may send more than was
    /// asked for.
    pub(super) fn retain(&mut self, names: &Names) {
        self.keep(|id, object| names.contains_object(id, object));
    }
    /// Drops what the Store holds of the objects `ids`.
    pub(super) fn drop_held(
        &mut self,
        ids: Vec<StoreObjectId>,
        admitted: Admitted,
    ) -> RemoteResult<()> {
        let mut names = Names::default();
        for id in ids {
            match self.objects.get(&id) {
                Some(CanonicalObject::FileManifest(file)) => {
                    names.files.insert(file.file_id().clone());
                }
                Some(_) => drop(names.objects.insert(id)),
                // A chunk goes with the Files made of it.
                None => (),
            }
        }
        let held = admitted.held(&names)?;
        self.keep(|id, object| !held.contains_object(id, object));
        Ok(())
    }
    /// Drops the objects that `kept` refuses, and the chunks no File needs then.
    fn keep(&mut self, kept: impl Fn(&StoreObjectId, &CanonicalObject) -> bool) {
        let mut dropped = 0;
        self.objects.retain(|id, object| {
            let kept = kept(id, object);
            if !kept {
                dropped += encode(object).map_or(0, |(_, bytes)| bytes.len());
            }
            kept
        });
        self.metadata_bytes -= dropped;
        let objects = &self.objects;
        let kept = |id: &StepId| objects.contains_key(&StoreObjectId::Step(id.clone()));
        self.steps.retain(|id, _| kept(id));
        self.manifests
            .retain(|_, id| objects.contains_key(&StoreObjectId::FileManifest(id.clone())));
        let manifests = objects.values().filter_map(|object| match object {
            CanonicalObject::FileManifest(manifest) => Some(manifest),
            _ => None,
        });
        let chunks: BTreeSet<_> = manifests
            .flat_map(|manifest| manifest.chunks().iter().map(|chunk| chunk.chunk_id()))
            .collect();
        self.chunks.retain(|id| chunks.contains(id));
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
    /// Reads from the Store the chunks of `ids` that `unpublished` only named.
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
}

#[cfg(test)]
#[path = "graph_runner_tests.rs"]
mod runner_tests;
