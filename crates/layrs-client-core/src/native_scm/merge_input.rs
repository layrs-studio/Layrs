//! What a merge, a rewrite or a conflict display reads from the Store.
use super::{admitted_step, merge_error, NativeClientError, Result};
use layrs_core::scm::*;
use layrs_graph::scm::Ancestry;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::graph_merge::{
    GraphMergeLimits, MergeBases, MergeFileSource, MergeObjects, PlannedConflict, RenameMerge,
};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::io::Write;

/// Which Step root Trees the loader reads. So are, recursively, those of the
/// Steps that a loaded rename Conflict comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::native_scm) enum TreeScope {
    /// Exactly the requested Steps (resolution parents, displays).
    Heads,
    /// The requested Steps and the bases that a Weave of them reads
    /// (plan/acceptance), with the Steps between them.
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

/// Lazy File content of an admitted local Store closure.
pub(in crate::native_scm) struct NativeFileSource<'r> {
    reader: &'r NativeScmReader<'r>,
    space: SpaceId,
    max_bytes: usize,
    available: RefCell<HashSet<FileId>>,
}

impl NativeFileSource<'_> {
    /// The recorded length of a File, whose content is not read.
    pub(in crate::native_scm) fn length(&self, id: &FileId) -> Result<u64> {
        self.reader
            .file_length_metadata(id)?
            .ok_or(NativeClientError::Missing("merge File"))
    }

    /// Reads the exact content of a File, unless it is over the limit.
    pub(in crate::native_scm) fn read(&self, id: &FileId) -> Result<Vec<u8>> {
        if self.length(id)? > self.max_bytes as u64 {
            return Err(merge_error("File exceeds the input byte limit"));
        }
        let mut bytes = vec![];
        write_file(self.reader, &self.space, id, &mut bytes)?;
        Ok(bytes)
    }
}

/// Writes the exact content of a File, from an admitted FileManifest whose chunks are
/// admitted to the same Space, and proves it.
pub(in crate::native_scm) fn write_file(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    id: &FileId,
    output: &mut impl Write,
) -> Result<()> {
    let manifest = admitted_manifest(reader, space, id)?;
    let mut verifier = manifest.verifier();
    for part in manifest.chunks() {
        let id = part.chunk_id();
        admitted(reader, space, StoreObjectId::ChunkRaw(id.clone()))?;
        let chunk = reader.get_chunk(id)?;
        let chunk = chunk.ok_or(NativeClientError::Missing("merge Chunk"))?;
        verifier.push(chunk.bytes())?;
        output.write_all(chunk.bytes())?;
    }
    Ok(verifier.finish()?)
}

impl MergeFileSource for NativeFileSource<'_> {
    /// Recorded only for Files that a Tree or a Conflict admitted to this Space
    /// names. Durable admission is closed by induction (-> FileManifest ->
    /// Chunks), so such content is present; `load` still verifies it.
    fn contains(&self, id: &FileId) -> bool {
        self.available.borrow().contains(id)
    }
    fn length(&self, id: &FileId) -> std::result::Result<u64, String> {
        NativeFileSource::length(self, id).map_err(|error| error.to_string())
    }
    fn load(&self, id: &FileId) -> std::result::Result<Vec<u8>, String> {
        self.read(id).map_err(|error| error.to_string())
    }
    fn step(&self, id: &StepId) -> std::result::Result<Option<Step>, String> {
        if_there(admitted_step(self.reader, &self.space, id))
    }
    fn tree(&self, id: &TreeId) -> std::result::Result<Option<Tree>, String> {
        let tree = if_there(admitted_tree(self.reader, &self.space, id))?;
        let entries = tree.iter().flat_map(Tree::entries);
        let files = entries.filter_map(|entry| entry.target().file_id().cloned());
        self.available.borrow_mut().extend(files);
        Ok(tree)
    }
    fn conflict(&self, id: &ConflictId) -> std::result::Result<Option<PlannedConflict>, String> {
        let Some(value) = if_there(admitted_conflict(self.reader, &self.space, id))? else {
            return Ok(None);
        };
        let conflict = PlannedConflict::from_canonical_bytes(value.canonical_json());
        let conflict = conflict.map_err(|error| error.to_string())?;
        let names = conflict.references().map_err(|error| error.to_string())?;
        self.available.borrow_mut().extend(names.files);
        Ok(Some(conflict))
    }
}

fn if_there<T>(read: Result<T>) -> std::result::Result<Option<T>, String> {
    match read {
        Ok(found) => Ok(Some(found)),
        Err(NativeClientError::Missing(_)) => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn admitted(reader: &NativeScmReader<'_>, space: &SpaceId, object: StoreObjectId) -> Result<()> {
    if !reader.object_admitted_to_space(&object, space)? {
        return Err(NativeClientError::Missing("object admitted to this Space"));
    }
    Ok(())
}

fn admitted_tree(reader: &NativeScmReader<'_>, space: &SpaceId, id: &TreeId) -> Result<Tree> {
    admitted(reader, space, StoreObjectId::Tree(id.clone()))?;
    let tree = reader.get_tree(id)?;
    tree.ok_or(NativeClientError::Missing("merge Tree"))
}

fn admitted_conflict(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    id: &ConflictId,
) -> Result<CanonicalConflict> {
    admitted(reader, space, StoreObjectId::Conflict(id.clone()))?;
    let conflict = reader.get_conflict(id)?;
    conflict.ok_or(NativeClientError::Missing("merge Conflict"))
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
            let unique: Vec<_> = unique.into_iter().collect();
            let bases = loader.merge_bases(&unique)?;
            let bases = MergeBases::of(&unique, bases, |id| loader.parents(id))?;
            roots.extend(bases.to_read().into_iter().cloned());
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
            available: RefCell::new(loader.available),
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
        let tree = admitted_tree(self.reader, self.space, id)?;
        self.charge(tree.payload_len()?)?;
        for entry in tree.entries() {
            self.paths += 1;
            // Entries of every distinct input Tree: a base and each head may
            // hold a whole checkout. Not the receipt's `max_paths` (the paths
            // the planner visits, bounded by the server).
            if self.paths > self.limits.max_input_paths {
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
            // Reached from an admitted Tree or Conflict: present by admission
            // closure. Content is read only if the Weave or a checkout needs it.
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
    /// With all that the Weave reads of it. The Steps its terms come from may be
    /// absent, as in a clone whose heads do not reach them: only a rename is
    /// checked against them.
    fn conflict(&mut self, id: &ConflictId, depth: usize) -> Result<()> {
        if self.objects.conflicts.contains_key(id) {
            return Ok(());
        }
        let value = admitted_conflict(self.reader, self.space, id)?;
        self.charge(value.canonical_json().len())?;
        let conflict =
            PlannedConflict::from_canonical_bytes(value.canonical_json()).map_err(merge_error)?;
        self.objects.conflicts.insert(id.clone(), conflict.clone());
        let names = conflict.references().map_err(merge_error)?;
        self.available.extend(names.files);
        for tree in names.trees {
            self.target(&TreeEntryTarget::tree(tree), depth + 1)?;
        }
        for symlink in names.symlinks {
            self.target(&TreeEntryTarget::symlink(symlink), depth + 1)?;
        }
        for merge in RenameMerge::of([&conflict]) {
            self.merge_bases(merge.sides())?;
            names
                .origins
                .iter()
                .for_each(|step| self.root(step.clone()));
        }
        Ok(())
    }
}
