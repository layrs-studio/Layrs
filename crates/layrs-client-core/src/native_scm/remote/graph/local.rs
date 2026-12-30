//! What a graph takes from the local Store.
use super::*;
use layrs_graph::scm::steps_beyond;

/// What objects name: other objects by their id, Files by their content, which
/// any of their manifests gives.
#[derive(Default)]
pub(in crate::native_scm::remote) struct Names {
    pub objects: BTreeSet<StoreObjectId>,
    pub files: BTreeSet<FileId>,
}
impl Names {
    pub fn of(object: &CanonicalObject) -> RemoteResult<Self> {
        let mut names = Self::default();
        match object {
            CanonicalObject::Step(step) => {
                names.add_steps(step.parent_step_ids());
                names.objects.insert(root_tree(step));
            }
            CanonicalObject::Tree(tree) => {
                for entry in tree.entries() {
                    names.add(entry.target());
                }
            }
            CanonicalObject::Conflict(conflict) => {
                let named = conflict_references(conflict)?;
                names.add_steps(&named.origins);
                let (trees, symlinks) = (named.trees.into_iter(), named.symlinks.into_iter());
                names.objects.extend(trees.map(StoreObjectId::Tree));
                names.objects.extend(symlinks.map(StoreObjectId::Symlink));
                names.files = named.files;
            }
            _ => (),
        }
        Ok(names)
    }
    pub fn add_steps<'a>(&mut self, steps: impl IntoIterator<Item = &'a StepId>) {
        let steps = steps.into_iter().cloned().map(StoreObjectId::Step);
        self.objects.extend(steps);
    }
    /// Returns whether `target` was not there yet.
    pub fn add(&mut self, target: &TreeEntryTarget) -> bool {
        match target_object(target) {
            Some(id) => self.objects.insert(id),
            None => (target.file_id()).is_some_and(|id| self.files.insert(id.clone())),
        }
    }
    pub fn contains(&self, target: &TreeEntryTarget) -> bool {
        match target_object(target) {
            Some(id) => self.objects.contains(&id),
            None => target.file_id().is_some_and(|id| self.files.contains(id)),
        }
    }
    pub(super) fn contains_object(&self, id: &StoreObjectId, object: &CanonicalObject) -> bool {
        match object {
            CanonicalObject::FileManifest(file) => self.files.contains(file.file_id()),
            _ => self.objects.contains(id),
        }
    }
}

/// The object an entry names, or `None` for a File.
pub(super) fn target_object(target: &TreeEntryTarget) -> Option<StoreObjectId> {
    Some(match target {
        TreeEntryTarget::File { .. } => return None,
        TreeEntryTarget::Tree { tree_id } => StoreObjectId::Tree(tree_id.clone()),
        TreeEntryTarget::Symlink { symlink_id } => StoreObjectId::Symlink(symlink_id.clone()),
        TreeEntryTarget::Tombstone { tombstone_id } => {
            StoreObjectId::Tombstone(tombstone_id.clone())
        }
        TreeEntryTarget::Conflict { conflict_id } => StoreObjectId::Conflict(conflict_id.clone()),
    })
}
fn root_tree(step: &Step) -> StoreObjectId {
    StoreObjectId::Tree(step.root_tree_id().clone())
}

/// Typed readers verify CAS identity, durable verification and projections.
pub(in crate::native_scm::remote) fn read_object(
    reader: &NativeScmReader,
    id: &StoreObjectId,
) -> RemoteResult<Option<CanonicalObject>> {
    Ok(match id {
        StoreObjectId::ChunkRaw(id) => reader.get_chunk(id)?.map(CanonicalObject::ChunkRaw),
        StoreObjectId::FileManifest(id) => reader
            .get_file_manifest(id)?
            .map(CanonicalObject::FileManifest),
        StoreObjectId::Tree(id) => reader.get_tree(id)?.map(CanonicalObject::Tree),
        StoreObjectId::Step(id) => reader.get_step(id)?.map(CanonicalObject::Step),
        StoreObjectId::Symlink(id) => reader.get_symlink(id)?.map(CanonicalObject::Symlink),
        StoreObjectId::Tombstone(id) => reader.get_tombstone(id)?.map(CanonicalObject::Tombstone),
        StoreObjectId::Conflict(id) => reader.get_conflict(id)?.map(CanonicalObject::Conflict),
        StoreObjectId::Product(id) => reader.get_product(id)?.map(CanonicalObject::Product),
        StoreObjectId::RepositoryView(id) => reader
            .get_repository_view(id)?
            .map(CanonicalObject::RepositoryView),
    })
}

/// An object the Store admits. One that is missing or damaged stops the
/// transfer, and the user is told which.
pub(in crate::native_scm::remote) fn read_admitted(
    reader: &NativeScmReader,
    id: &StoreObjectId,
) -> RemoteResult<CanonicalObject> {
    read_object(reader, id)
        .and_then(|object| object.ok_or(NativeRemoteError::Invalid("it is missing")))
        .map_err(|cause| unreadable(id.as_str(), cause))
}
fn unreadable(id: &str, cause: impl Into<NativeRemoteError>) -> NativeRemoteError {
    NativeRemoteError::UnreadableObject {
        object: ObjectId::parse(id).expect("typed content identifier"),
        cause: Box::new(cause.into()),
    }
}
pub(in crate::native_scm::remote) fn read_step(
    reader: &NativeScmReader,
    id: &StepId,
) -> RemoteResult<Step> {
    match read_admitted(reader, &StoreObjectId::Step(id.clone()))? {
        CanonicalObject::Step(step) => Ok(step),
        _ => unreachable!("read by its typed id"),
    }
}

/// A manifest of an admitted File, whose bytes are read and verified. They
/// stream: the size of a File is unbounded (ADR 0027).
fn verified_manifest(reader: &NativeScmReader, id: &FileId) -> RemoteResult<FileManifest> {
    let read = || -> RemoteResult<FileManifest> {
        let file = reader.file_availability_with_budget(
            id,
            MAX_FILE_CHUNKS + 2_048,
            usize::MAX,
            128,
            MAX_FILE_CHUNKS,
        )?;
        let FileAvailability::Present(file) = file else {
            return Err(NativeRemoteError::Invalid("it is missing"));
        };
        reader
            .get_file_manifest(&file.verified_manifest_ids()[0])?
            .ok_or(NativeRemoteError::Invalid("its manifest is missing"))
    };
    read().map_err(|cause| unreadable(id.as_str(), cause))
}
pub(in crate::native_scm::remote) fn verify_files<'a>(
    reader: &NativeScmReader,
    files: impl IntoIterator<Item = &'a FileId>,
) -> RemoteResult<()> {
    files
        .into_iter()
        .try_for_each(|file| verified_manifest(reader, file).map(drop))
}

/// Visits `roots` and all that they name in their turn, without what `known`
/// contains, and returns all these names. A Conflict names the Steps it comes
/// from: they are not followed.
fn visit_content(
    reader: &NativeScmReader,
    roots: impl IntoIterator<Item = StoreObjectId>,
    known: &Names,
    mut visit: impl FnMut(CanonicalObject) -> RemoteResult<()>,
) -> RemoteResult<Names> {
    let mut names = Names::default();
    let mut pending = Vec::from_iter(roots);
    while let Some(id) = pending.pop() {
        if known.objects.contains(&id) || !names.objects.insert(id.clone()) {
            continue;
        }
        if !matches!(id, StoreObjectId::Step(_)) {
            let object = read_admitted(reader, &id)?;
            let named = Names::of(&object)?;
            pending.extend(named.objects);
            let new = |file: &FileId| !known.files.contains(file);
            names.files.extend(named.files.into_iter().filter(new));
            visit(object)?;
        }
    }
    Ok(names)
}
/// All that the Trees of `steps` name, read and verified but for the bytes of
/// the Files.
pub(in crate::native_scm::remote) fn content_of<'a>(
    reader: &NativeScmReader,
    steps: impl IntoIterator<Item = &'a Step>,
) -> RemoteResult<Names> {
    let roots = steps.into_iter().map(root_tree);
    visit_content(reader, roots, &Names::default(), |_| Ok(()))
}

/// The Steps from `heads` up that `had` neither contains nor stands on, each
/// after its parents.
fn new_steps(
    reader: &NativeScmReader,
    heads: BTreeSet<StepId>,
    had: &BTreeSet<StepId>,
) -> RemoteResult<Vec<Step>> {
    let mut read = BTreeMap::new();
    let new = steps_beyond(Vec::from_iter(heads), had, |id| {
        let step = read_step(reader, id)?;
        let parents = step.parent_step_ids().to_vec();
        read.insert(id.clone(), step);
        RemoteResult::Ok(parents)
    })?;
    Ok(new.iter().filter_map(|id| read.remove(id)).collect())
}

impl GraphObjects {
    /// The Steps that the heads of `state` and `products` name and `remote`
    /// does not have, each after its parents, and a graph of all that it lacks:
    /// what a clone of it would count. A File is read and verified in the Store;
    /// its chunks are only named, and `hold` reads those whose bytes are needed.
    pub(in crate::native_scm::remote) fn unpublished(
        workspace: &NativeWorkspace,
        state: &WorkspaceState,
        products: &[ProductEnvelope],
        remote: &SpaceBootstrap,
    ) -> RemoteResult<(Vec<Step>, Self)> {
        let store = workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let mut had = BTreeSet::new();
        for id in named_steps(remote) {
            let step = StoreObjectId::Step(id.clone());
            if reader.object_admitted_metadata(&step, state.space.id())? {
                had.insert(id);
            }
        }
        let heads = state.view.layer_heads().iter();
        let mut wanted: BTreeSet<_> = heads.flat_map(|h| h.step_ids()).cloned().collect();
        let mut content = Vec::new();
        let mut graph = Self {
            published: true,
            ..Self::default()
        };
        for product in products {
            let product = CanonicalProduct::from_envelope(product.clone())?;
            for id in product.direct_dependencies() {
                match id {
                    StoreObjectId::Step(id) => drop(wanted.insert(id)),
                    id => content.push(id),
                }
            }
            if matches!(product.envelope(), ProductEnvelope::Weave { .. }) {
                graph.insert(CanonicalObject::Product(product))?;
            }
        }
        let mut steps = Vec::new();
        while !(wanted.is_empty() && content.is_empty()) {
            let new = new_steps(&reader, wanted, &had)?;
            // What the new Steps stand on is there with all that it names.
            let below: BTreeSet<_> = new.iter().flat_map(Step::parent_step_ids).collect();
            let below = below.into_iter().filter(|id| had.contains(id));
            let below = below
                .map(|id| read_step(&reader, id))
                .collect::<RemoteResult<Vec<_>>>()?;
            let known = content_of(&reader, &below)?;
            content.extend(new.iter().map(root_tree));
            for step in &new {
                had.insert(step.id().clone());
                graph.insert(CanonicalObject::Step(step.clone()))?;
            }
            steps.extend(new);
            // A Conflict may come from Steps that no head stands on.
            wanted = graph.add_content(&reader, std::mem::take(&mut content), &known)?;
            wanted.retain(|id| !had.contains(id));
        }
        Ok((steps, graph))
    }

    /// Adds `roots` and all that they name, without what `known` contains.
    /// Returns the Steps that Conflicts among them come from.
    fn add_content(
        &mut self,
        reader: &NativeScmReader,
        roots: Vec<StoreObjectId>,
        known: &Names,
    ) -> RemoteResult<BTreeSet<StepId>> {
        let named = visit_content(reader, roots, known, |object| self.insert(object))?;
        for file in &named.files {
            if !self.manifests.contains_key(file) {
                self.add_local_file(reader, file)?;
            }
        }
        let step = |id| match id {
            StoreObjectId::Step(id) => Some(id),
            _ => None,
        };
        Ok(named.objects.into_iter().filter_map(step).collect())
    }

    fn add_local_file(&mut self, reader: &NativeScmReader, id: &FileId) -> RemoteResult<()> {
        let manifest = verified_manifest(reader, id)?;
        if manifest.chunks().len() > MAX_FILE_CHUNKS {
            return Err(NativeRemoteError::Invalid("file exceeds limit"));
        }
        // A `whole` file travels in the wire form of the same FileId.
        if manifest.chunks_are_whole() {
            let [part] = manifest.chunks() else {
                return Err(NativeRemoteError::Invalid("invalid whole manifest"));
            };
            let whole = reader
                .get_chunk(part.chunk_id())?
                .ok_or(NativeRemoteError::Invalid("missing local chunk"))?;
            let (chunk, manifest) = v1_file(&whole, id)?;
            self.insert(CanonicalObject::ChunkRaw(chunk))?;
            return self.insert(CanonicalObject::FileManifest(manifest));
        }
        for chunk in manifest.chunks() {
            if !self.has_room(0) {
                return Err(self.full());
            }
            self.chunks
                .name(chunk.chunk_id().clone(), chunk.byte_length());
        }
        self.insert(CanonicalObject::FileManifest(manifest))
    }
}

/// The wire form of the `whole` chunk `whole`, of the same FileId: its chunk
/// named in the chunk domain and its `deterministic_fixed` manifest, what a
/// server holds.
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
pub(in crate::native_scm::remote) fn v1_equivalent(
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
    // fails here, as on the admitted path.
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
