//! What a merge, a rewrite or a conflict display reads from the Store.
use super::{admitted_step, merge_error, NativeClientError, Result};
use layrs_core::scm::*;
use layrs_graph::scm::Ancestry;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::graph_merge::{GraphMergeLimits, MergeFileSource, MergeObjects, PlannedConflict};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// The most entries of input Trees a merge loads: four whole checkouts.
const MERGE_INPUT_PATHS: usize = 4 * MAX_CHECKOUT_ENTRIES;

/// Which Step root Trees the loader reads. So are, recursively, those of all
/// Steps named by a loaded Conflict's terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::native_scm) enum TreeScope {
    /// Exactly the requested Steps (resolution parents, displays).
    Heads,
    /// The requested Steps and their merge bases (Weave plan/acceptance), with
    /// the Steps between them.
    HeadsAndMergeBases,
    /// The requested Steps and their parents (replay/revert delta bases).
    HeadsAndParents,
}

/// Admitted merge input: Steps, Trees, Symlinks, Tombstones and Conflicts in
/// memory. File content is only recorded as available, and read on demand.
pub(in crate::native_scm) struct NativeMergeInput<'r> {
    pub(in crate::native_scm) objects: MergeObjects,
    pub(in crate::native_scm) files: NativeFileSource<'r>,
}

impl NativeMergeInput<'_> {
    /// Verified content from resident objects or the admitted Store closure.
    pub(in crate::native_scm) fn file_bytes(&self, id: &FileId) -> Result<Vec<u8>> {
        match self.objects.files.get(id) {
            Some(bytes) => Ok(bytes.clone()),
            None => self.files.read(id),
        }
    }
}

/// Lazy File content of an admitted local Store closure.
pub(in crate::native_scm) struct NativeFileSource<'r> {
    reader: &'r NativeScmReader<'r>,
    space: SpaceId,
    max_bytes: usize,
    available: HashSet<FileId>,
}

impl NativeFileSource<'_> {
    /// The recorded length of a File, whose content is not read.
    pub(in crate::native_scm) fn length(&self, id: &FileId) -> Result<u64> {
        self.reader
            .file_length_metadata(id)?
            .ok_or(NativeClientError::Missing("merge File"))
    }

    /// Reads, reconstructs and verifies exact content from an admitted
    /// FileManifest whose chunks are admitted to the same Space.
    pub(in crate::native_scm) fn read(&self, id: &FileId) -> Result<Vec<u8>> {
        let (reader, space) = (self.reader, &self.space);
        let manifest = admitted_manifest(reader, space, id)?;
        if manifest.byte_length() > self.max_bytes as u64 {
            return Err(merge_error("File exceeds the input byte limit"));
        }
        let mut chunks = BTreeMap::new();
        for chunk in manifest.chunks() {
            admitted(
                reader,
                space,
                StoreObjectId::ChunkRaw(chunk.chunk_id().clone()),
            )?;
            chunks.insert(
                chunk.chunk_id().clone(),
                reader
                    .get_chunk(chunk.chunk_id())?
                    .ok_or(NativeClientError::Missing("merge Chunk"))?,
            );
        }
        let bytes =
            manifest.reconstruct(|id| chunks.get(id).map(|chunk| chunk.bytes().to_vec()))?;
        if FileId::from_bytes(&bytes) != *id {
            return Err(merge_error("File content mismatch"));
        }
        Ok(bytes)
    }
}

impl MergeFileSource for NativeFileSource<'_> {
    /// Recorded only for Files reachable from a Tree admitted to this Space, or
    /// whose own FileManifest is. Durable admission is closed by induction (Tree
    /// -> FileManifest -> Chunks), so such content is present; `load` still
    /// verifies it.
    fn contains(&self, id: &FileId) -> bool {
        self.available.contains(id)
    }
    fn length(&self, id: &FileId) -> std::result::Result<u64, String> {
        NativeFileSource::length(self, id).map_err(|error| error.to_string())
    }
    fn load(&self, id: &FileId) -> std::result::Result<Vec<u8>, String> {
        self.read(id).map_err(|error| error.to_string())
    }
}

fn admitted(reader: &NativeScmReader<'_>, space: &SpaceId, object: StoreObjectId) -> Result<()> {
    if !reader.object_admitted_to_space(&object, space)? {
        return Err(merge_error("object is outside the native Space"));
    }
    Ok(())
}

fn admitted_manifest(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    id: &FileId,
) -> Result<FileManifest> {
    let FileAvailability::Present(available) = reader.file_availability(id)? else {
        return Err(NativeClientError::Missing("merge File"));
    };
    for id in available.verified_manifest_ids() {
        if reader.object_admitted_to_space(&StoreObjectId::FileManifest(id.clone()), space)? {
            if let Some(manifest) = reader.get_file_manifest(id)? {
                return Ok(manifest);
            }
        }
    }
    Err(NativeClientError::Missing("admitted FileManifest"))
}

pub(in crate::native_scm) fn load_objects<'r>(
    reader: &'r NativeScmReader<'r>,
    space: &SpaceId,
    heads: Vec<StepId>,
    scope: TreeScope,
    limits: GraphMergeLimits,
) -> Result<NativeMergeInput<'r>> {
    let mut loader = Loader {
        reader,
        space,
        objects: MergeObjects::default(),
        available: HashSet::new(),
        pending_roots: vec![],
        rooted: BTreeSet::new(),
        limits,
        bytes: 0,
        paths: 0,
    };
    let mut roots = heads.clone();
    match scope {
        TreeScope::Heads => {}
        TreeScope::HeadsAndParents => {
            for head in &heads {
                roots.extend(loader.parents(head)?);
            }
        }
        TreeScope::HeadsAndMergeBases => {
            let unique: BTreeSet<_> = heads.into_iter().collect();
            roots.extend(loader.merge_bases(&unique.into_iter().collect::<Vec<_>>())?);
        }
    }
    for step in roots {
        loader.root(step);
    }
    while let Some(step) = loader.pending_roots.pop() {
        let root = loader.step(&step)?.root_tree_id().clone();
        loader.tree(&root, 0)?;
    }
    Ok(NativeMergeInput {
        objects: loader.objects,
        files: NativeFileSource {
            reader,
            space: space.clone(),
            max_bytes: limits.max_input_bytes,
            available: loader.available,
        },
    })
}

struct Loader<'a> {
    reader: &'a NativeScmReader<'a>,
    space: &'a SpaceId,
    objects: MergeObjects,
    available: HashSet<FileId>,
    /// Steps whose root Tree must be loaded (each queued once).
    pending_roots: Vec<StepId>,
    rooted: BTreeSet<StepId>,
    limits: GraphMergeLimits,
    bytes: usize,
    paths: usize,
}
impl Loader<'_> {
    fn admitted(&self, object: StoreObjectId) -> Result<()> {
        admitted(self.reader, self.space, object)
    }
    fn charge(&mut self, bytes: usize) -> Result<()> {
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| merge_error("input byte limit"))?;
        if self.bytes > self.limits.max_input_bytes {
            return Err(merge_error("input byte limit"));
        }
        Ok(())
    }
    fn step(&mut self, id: &StepId) -> Result<&Step> {
        if !self.objects.steps.contains_key(id) {
            let most = self.limits.max_steps;
            if self.objects.steps.len() >= most {
                return Err(merge_error(format!(
                    "finding the merge base takes reading more than {most} Steps"
                )));
            }
            let step = admitted_step(self.reader, self.space, id)?;
            self.objects.steps.insert(id.clone(), step);
        }
        Ok(&self.objects.steps[id])
    }
    fn parents(&mut self, id: &StepId) -> Result<Vec<StepId>> {
        Ok(self.step(id)?.parent_step_ids().to_vec())
    }
    /// Loads the Steps that the Weave reads to find the same bases.
    fn merge_bases(&mut self, heads: &[StepId]) -> Result<Vec<StepId>> {
        Ancestry::read(heads, |id| self.parents(id))?.merge_bases(|id| self.parents(id))
    }
    fn root(&mut self, step: StepId) {
        if self.rooted.insert(step.clone()) {
            self.pending_roots.push(step);
        }
    }
    fn tree(&mut self, id: &TreeId, depth: usize) -> Result<()> {
        if depth > self.limits.max_depth {
            return Err(merge_error("tree depth limit"));
        }
        if self.objects.trees.contains_key(id) {
            return Ok(());
        }
        self.admitted(StoreObjectId::Tree(id.clone()))?;
        let tree = self
            .reader
            .get_tree(id)?
            .ok_or(NativeClientError::Missing("merge Tree"))?;
        self.charge(tree.payload_len()?)?;
        for entry in tree.entries() {
            self.paths += 1;
            // Entries of every distinct input Tree: a base and each head may
            // hold a whole checkout. Not the receipt's `max_paths` (the paths
            // the planner visits, bounded by the server).
            if self.paths > MERGE_INPUT_PATHS {
                return Err(merge_error("tree path limit"));
            }
            self.target(entry.target(), depth + 1)?;
        }
        self.objects.trees.insert(id.clone(), tree);
        Ok(())
    }
    fn target(&mut self, target: &TreeEntryTarget, depth: usize) -> Result<()> {
        if depth > self.limits.max_depth {
            return Err(merge_error("object depth limit"));
        }
        match target {
            // Reached from an admitted Tree: present by admission closure.
            // Content is read only if the Weave or a checkout needs it.
            TreeEntryTarget::File { file_id } => {
                self.available.insert(file_id.clone());
            }
            TreeEntryTarget::Tree { tree_id } => self.tree(tree_id, depth)?,
            TreeEntryTarget::Symlink { symlink_id } => {
                self.admitted(StoreObjectId::Symlink(symlink_id.clone()))?;
                let value = self
                    .reader
                    .get_symlink(symlink_id)?
                    .ok_or(NativeClientError::Missing("merge Symlink"))?;
                self.objects.symlinks.insert(symlink_id.clone(), value);
            }
            TreeEntryTarget::Tombstone { tombstone_id } => {
                self.admitted(StoreObjectId::Tombstone(tombstone_id.clone()))?;
                let value = self
                    .reader
                    .get_tombstone(tombstone_id)?
                    .ok_or(NativeClientError::Missing("merge Tombstone"))?;
                self.objects.tombstones.insert(tombstone_id.clone(), value);
            }
            TreeEntryTarget::Conflict { conflict_id } => self.conflict(conflict_id, depth)?,
        }
        Ok(())
    }
    /// Conflict admission has no File closure: the fragments and the terms it
    /// names are proven present here.
    fn conflict(&mut self, id: &ConflictId, depth: usize) -> Result<()> {
        if self.objects.conflicts.contains_key(id) {
            return Ok(());
        }
        self.admitted(StoreObjectId::Conflict(id.clone()))?;
        let value = self
            .reader
            .get_conflict(id)?
            .ok_or(NativeClientError::Missing("merge Conflict"))?;
        self.charge(value.canonical_json().len())?;
        let conflict =
            PlannedConflict::from_canonical_bytes(value.canonical_json()).map_err(merge_error)?;
        self.objects.conflicts.insert(id.clone(), conflict.clone());
        for id in conflict.payload_file_ids().map_err(merge_error)? {
            self.file(id)?;
        }
        for role in ["bases", "sides"] {
            let mut origins = vec![];
            for term in conflict.document()[role]
                .as_array()
                .expect("validated terms")
            {
                let step = StepId::parse(term["provenance"]["stepId"].as_str().unwrap())?;
                origins.push(step.clone());
                self.root(step);
                for placed in term["values"].as_array().expect("validated placed values") {
                    self.term_value(&placed["value"], depth + 1)?;
                }
            }
            // A rename is checked against the base of its sides.
            if role == "sides" && conflict.is_multi_placement() {
                self.merge_bases(&origins)?;
            }
        }
        Ok(())
    }
    fn term_value(&mut self, value: &serde_json::Value, depth: usize) -> Result<()> {
        let id = value["objectId"].as_str();
        match value["kind"].as_str().unwrap() {
            "file" => self.file(FileId::parse(id.unwrap())?),
            "tree" => {
                let tree = TreeEntryTarget::tree(TreeId::parse(id.unwrap())?);
                self.target(&tree, depth)
            }
            "symlink" => {
                let symlink = TreeEntryTarget::symlink(SymlinkId::parse(id.unwrap())?);
                self.target(&symlink, depth)
            }
            _ => Ok(()),
        }
    }
    fn file(&mut self, id: FileId) -> Result<()> {
        if !self.available.contains(&id) {
            admitted_manifest(self.reader, self.space, &id)?;
            self.available.insert(id);
        }
        Ok(())
    }
}
