//! Native immutable-tree planning. All proposed objects are returned in memory;
//! acceptance, authorization, recovery journaling and Worktree writes are external.

use crate::reconciliation::{
    self, FailureAction, FileMergeOutcome, FileMergePlan, FileMergePolicy, NativeLens,
};
use crate::wasm_host::{self, EnforcedProfile, WasmHost};
use layrs_core::scm::*;
use layrs_graph::scm::Ancestry;
use layrs_lens_sdk::{
    LensPin, LensReconcileLabelsContract, LensReconcileRequest, LensReconcileResult,
    LensReconcileSideContract,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

mod ahead;
mod bases;
mod canonical;
mod conflict_layout;
mod files;
pub use bases::MergeBases;
use bases::undecided;
pub use conflict_layout::validate_conflict_layout;
pub use files::MergeFileSource;
use files::{FileBytes, Files};
mod receipt;
use canonical::{conflict, term};
pub mod renames;
mod replay;
mod resolution;
mod semantic_blocks;
mod structural;
pub use receipt::ReceiptContext;
pub use renames::RenameMerge;
pub use replay::plan_replay;
pub use resolution::{ConflictChoices, ConflictReplacement, resolve_conflicts};
pub use semantic_blocks::ConflictBlockResolution;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphMergeError {
    Invalid(String),
    Missing(String),
    Unsupported(String),
    Limit(&'static str),
    NoChanges,
}

impl std::fmt::Display for GraphMergeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) | Self::Unsupported(reason) => f.write_str(reason),
            Self::Missing(id) => write!(f, "{id} is missing"),
            Self::Limit(what) => write!(f, "over a limit of a merge: {what}"),
            Self::NoChanges => f.write_str("nothing changes"),
        }
    }
}
impl std::error::Error for GraphMergeError {}

type MergeResult<T> = std::result::Result<T, GraphMergeError>;
fn invalid(error: impl std::fmt::Display) -> GraphMergeError {
    GraphMergeError::Invalid(error.to_string())
}

/// Verified immutable input closure, independent of any checkout or SQL order.
/// A closure File that is not in `files` must be proven present by a
/// [`MergeFileSource`], and is loaded only if read.
#[derive(Debug, Default, Clone)]
pub struct MergeObjects {
    pub steps: BTreeMap<StepId, Step>,
    pub trees: BTreeMap<TreeId, Tree>,
    pub files: BTreeMap<FileId, Vec<u8>>,
    pub symlinks: BTreeMap<SymlinkId, Symlink>,
    pub conflicts: BTreeMap<ConflictId, PlannedConflict>,
    pub tombstones: BTreeMap<TombstoneId, Tombstone>,
}

impl MergeObjects {
    fn step(&self, id: &StepId) -> MergeResult<&Step> {
        let step = self.steps.get(id).filter(|step| step.id() == id);
        step.ok_or_else(|| GraphMergeError::Missing(id.to_string()))
    }
    fn parents(&self, id: &StepId) -> MergeResult<Vec<StepId>> {
        Ok(self.step(id)?.parent_step_ids().to_vec())
    }
    /// What a present Step holds at `path`.
    fn entry_at(&self, step: &StepId, path: &str) -> Option<&TreeEntry> {
        let mut tree = Some(self.steps[step].root_tree_id());
        let mut found = None;
        for name in path.split('/') {
            found = self.trees[tree?].entry_named(name);
            tree = found.and_then(|entry| entry.target().tree_id());
        }
        found.filter(|entry| !matches!(entry.target(), TreeEntryTarget::Tombstone { .. }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphMergeLimits {
    /// Steps read to relate the heads (those above a merge base are not):
    /// no more than a Space may hold on a server.
    pub max_steps: usize,
    /// Paths the planner visits and outputs (equal subtrees are skipped).
    /// Recorded in merge receipts, which the server bounds to 100,000.
    pub max_paths: usize,
    /// Entries of the input Trees validated and inventoried (whole
    /// checkouts): not recorded in receipts.
    pub max_input_paths: usize,
    pub max_depth: usize,
    /// Resident input bytes: Steps, metadata objects, in-memory File content
    /// and content actually loaded from a [`MergeFileSource`]. Unread
    /// source-backed Files are not charged. Input Trees are charged at their
    /// canonical size (~150 bytes an entry): 64 MiB holds about 400,000
    /// entries of distinct input Trees (a Tree shared by the base and a head
    /// counts once), so this, not `max_input_paths`, bounds a merge of very
    /// large checkouts.
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
}

impl Default for GraphMergeLimits {
    fn default() -> Self {
        Self {
            max_steps: 100_000,
            max_paths: 100_000,
            // A base and each head may hold a whole checkout.
            max_input_paths: 4 * layrs_core::scm::MAX_CHECKOUT_ENTRIES,
            max_depth: 64,
            max_input_bytes: 64 * 1024 * 1024,
            max_output_bytes: 64 * 1024 * 1024,
        }
    }
}

/// A schema-conforming structural or partially resolved text ConflictObject.
/// Construction is private; semantic payloads require contextual validation too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PlannedConflict(Value);

/// Everything a Conflict names ([`PlannedConflict::references`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConflictReferences {
    /// The Steps its terms come from.
    pub origins: BTreeSet<StepId>,
    pub trees: BTreeSet<TreeId>,
    pub symlinks: BTreeSet<SymlinkId>,
    /// The Files of its terms, and the fragments of its blocks.
    pub files: BTreeSet<FileId>,
}

impl PlannedConflict {
    pub fn id(&self) -> ConflictId {
        ConflictId::parse(self.0["conflictId"].as_str().expect("constructed ID")).expect("valid ID")
    }
    pub fn canonical_bytes(&self) -> MergeResult<Vec<u8>> {
        canonical_json(&self.0).map_err(invalid)
    }
    pub fn document(&self) -> &Value {
        &self.0
    }
}

#[derive(Debug, Clone)]
pub struct GraphMergePlan {
    pub(crate) source_heads: Vec<StepId>,
    pub(crate) target_heads: Vec<StepId>,
    pub(crate) merge_bases: Vec<StepId>,
    pub(crate) step: Step,
    pub(crate) trees: BTreeMap<TreeId, Tree>,
    pub(crate) files: BTreeMap<FileId, Vec<u8>>,
    pub(crate) conflicts: BTreeMap<ConflictId, PlannedConflict>,
    /// Those that the Tree of the result holds itself: any other is inside a
    /// version of one of them.
    pub(crate) open: BTreeSet<ConflictId>,
    pub(crate) executions: Vec<PendingExecution>,
    pub(crate) file_policy: FileMergePolicy,
    pub(crate) limits: GraphMergeLimits,
    /// The host of the Lens calls; none when no Lens may be called.
    pub(crate) enforced_host: Option<EnforcedProfile>,
}

/// The Chunks and the Manifests of `files`, in the order of their ids: each
/// file is one Chunk.
fn single_chunks<'f>(
    files: impl IntoIterator<Item = (&'f FileId, &'f [u8])>,
) -> MergeResult<(Vec<Chunk>, Vec<FileManifest>)> {
    let mut chunks = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    for (id, bytes) in files {
        let descriptor = ChunkingDescriptor::single();
        let manifest = if bytes.is_empty() {
            FileManifest::empty(descriptor)
        } else {
            let chunk = Chunk::new(bytes.to_vec()).map_err(invalid)?;
            let length = bytes.len() as u64;
            let whole = FileChunk::new(chunk.id().clone(), 0, length).map_err(invalid)?;
            chunks.insert(chunk.id().clone(), chunk);
            FileManifest::new(id.clone(), length, descriptor, vec![whole])
        };
        let manifest = manifest.map_err(invalid)?;
        manifests.insert(manifest.id().clone(), manifest);
    }
    Ok((
        chunks.into_values().collect(),
        manifests.into_values().collect(),
    ))
}

impl GraphMergePlan {
    /// A plan of these source and target heads that holds nothing yet: its Step
    /// is a placeholder.
    fn unmerged(
        [source_heads, target_heads]: [Vec<StepId>; 2],
        merge_bases: Vec<StepId>,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
    ) -> MergeResult<Self> {
        let empty = Tree::new(vec![]).map_err(invalid)?;
        let step = Step::new(target_heads.clone(), empty.id().clone()).map_err(invalid)?;
        Ok(Self {
            source_heads,
            target_heads,
            merge_bases,
            step,
            trees: BTreeMap::new(),
            files: BTreeMap::new(),
            conflicts: BTreeMap::new(),
            open: BTreeSet::new(),
            executions: vec![],
            file_policy,
            limits,
            enforced_host: None,
        })
    }

    /// Canonical objects to install alongside the pre-existing immutable input
    /// closure. This transport-neutral bundle is not an acceptance transaction.
    pub fn installation_bundle(&self) -> MergeResult<InstallationBundle> {
        let files = self.files.iter().map(|(id, bytes)| (id, &bytes[..]));
        let (chunks, file_manifests) = single_chunks(files)?;
        Ok(InstallationBundle {
            step: self.step.clone(),
            trees: self.trees.values().cloned().collect(),
            conflicts: self.conflicts.values().cloned().collect(),
            open: self.open.clone(),
            chunks,
            file_manifests,
        })
    }
    pub fn step(&self) -> &Step {
        &self.step
    }
    pub fn source_heads(&self) -> &[StepId] {
        &self.source_heads
    }
    pub fn target_heads(&self) -> &[StepId] {
        &self.target_heads
    }
    pub fn merge_bases(&self) -> &[StepId] {
        &self.merge_bases
    }
    pub fn conflicts(&self) -> &BTreeMap<ConflictId, PlannedConflict> {
        &self.conflicts
    }
    /// Those to resolve in the result, not the ones inside their versions.
    pub fn open_conflicts(&self) -> Vec<&PlannedConflict> {
        self.open.iter().map(|id| &self.conflicts[id]).collect()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationBundle {
    pub step: Step,
    pub trees: Vec<Tree>,
    pub conflicts: Vec<PlannedConflict>,
    #[serde(skip)]
    pub open: BTreeSet<ConflictId>,
    pub chunks: Vec<Chunk>,
    pub file_manifests: Vec<FileManifest>,
}

impl InstallationBundle {
    /// As `GraphMergePlan::open_conflicts`.
    pub fn open_conflicts(&self) -> Vec<&PlannedConflict> {
        let conflicts = self.conflicts.iter();
        conflicts.filter(|c| self.open.contains(&c.id())).collect()
    }
    /// The length of its canonical JSON, which only orders the same tokens.
    pub(crate) fn canonical_len(&self) -> MergeResult<usize> {
        struct Length(usize);
        impl std::io::Write for Length {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut length = Length(0);
        serde_json::to_writer(&mut length, self).map_err(invalid)?;
        Ok(length.0)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PendingExecution {
    path: RepoPath,
    pin: LensPin,
    implementation_digest: String,
    term_roles: Vec<layrs_sync::v3::TermRole>,
    conflict: Option<ConflictId>,
}

/// How differing File contents are reconciled.
#[derive(Clone, Copy)]
pub enum MergeMode<'a> {
    /// No Lens is invoked, including for text.
    Structural,
    /// Every Lens call runs in this capability-constrained host; its profile
    /// enters the plan, which exists only if all calls succeeded.
    Sandboxed(&'a WasmHost),
}

/// What runs the Lens calls of a plan.
trait FileExecutor: Sync {
    /// The constraints it runs under, which a receipt records.
    fn profile(&self) -> Option<EnforcedProfile>;
    /// The Lens for files of that name, if any.
    fn lens_for(&self, path: &str) -> Option<LensPin>;
    fn implementation_digest(&self, pin: &LensPin) -> Option<String>;
    /// Calls that may run at once.
    fn workers(&self) -> usize;
    /// Fails early once `cancelled` is set.
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        cancelled: &AtomicBool,
    ) -> MergeResult<FileMergePlan>;
}
impl FileExecutor for WasmHost {
    fn profile(&self) -> Option<EnforcedProfile> {
        Some(WasmHost::profile(self))
    }
    fn lens_for(&self, path: &str) -> Option<LensPin> {
        if let Some(package) = self.selected_package(path) {
            return package.pin();
        }
        let lens = native_lens_for(path).filter(|_| self.allows_native())?;
        wasm_host::manifest(lens).pin()
    }
    fn implementation_digest(&self, pin: &LensPin) -> Option<String> {
        WasmHost::implementation_digest(self, pin).map(str::to_owned)
    }
    fn workers(&self) -> usize {
        ahead::workers()
    }
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        cancelled: &AtomicBool,
    ) -> MergeResult<FileMergePlan> {
        WasmHost::reconcile(self, request, policy, cancelled).map_err(invalid)
    }
}

/// The built-in Lenses in this process, for a rewrite: it leaves no receipt.
struct InProcess;
impl FileExecutor for InProcess {
    fn profile(&self) -> Option<EnforcedProfile> {
        None
    }
    fn lens_for(&self, path: &str) -> Option<LensPin> {
        reconciliation::native_manifest(native_lens_for(path)?).pin()
    }
    fn implementation_digest(&self, pin: &LensPin) -> Option<String> {
        Some(pin.digest.clone())
    }
    fn workers(&self) -> usize {
        1
    }
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        _: &AtomicBool,
    ) -> MergeResult<FileMergePlan> {
        reconciliation::reconcile_file(request, policy)
            .map_err(|error| invalid(format!("{error:?}")))
    }
}

/// The built-in Lens for files of that name, if any.
fn native_lens_for(path: &str) -> Option<NativeLens> {
    let extension = path.rsplit('.').next().unwrap_or("");
    if layrs_lens_code::code_extensions().contains(&extension) {
        Some(NativeLens::Code)
    } else if ["txt", "md", "markdown", "rst", "log"].contains(&extension) {
        Some(NativeLens::Text)
    } else {
        None
    }
}

/// File content absent from `objects.files` must be proven present by `source`;
/// it is loaded only when planning reads it (verified against its FileId,
/// cached once per plan, charged to `max_input_bytes`).
pub fn plan_graph_merge(
    objects: &MergeObjects,
    source: Option<&dyn MergeFileSource>,
    source_heads: &[StepId],
    target_heads: &[StepId],
    file_policy: FileMergePolicy,
    limits: GraphMergeLimits,
    mode: MergeMode<'_>,
) -> MergeResult<GraphMergePlan> {
    let executor = match mode {
        MergeMode::Structural => None,
        MergeMode::Sandboxed(host) => Some(host as &dyn FileExecutor),
    };
    plan_with(
        executor,
        objects,
        source,
        [source_heads, target_heads],
        file_policy,
        limits,
    )
}

/// The File content of `objects`, with their Steps checked and charged.
fn checked_input<'a>(
    objects: &'a MergeObjects,
    source: Option<&'a dyn MergeFileSource>,
    limits: GraphMergeLimits,
) -> MergeResult<Files<'a>> {
    if objects.steps.len() > limits.max_steps {
        return Err(GraphMergeError::Limit("steps"));
    }
    let files = Files::new(&objects.files, source, limits.max_input_bytes);
    for (id, step) in &objects.steps {
        if id != step.id() {
            return Err(invalid("Step map key mismatch"));
        }
        files.charge(step.identity_bytes().len())?;
    }
    Ok(files)
}

fn plan_with(
    executor: Option<&dyn FileExecutor>,
    objects: &MergeObjects,
    source: Option<&dyn MergeFileSource>,
    [source_heads, target_heads]: [&[StepId]; 2],
    file_policy: FileMergePolicy,
    limits: GraphMergeLimits,
) -> MergeResult<GraphMergePlan> {
    let files = checked_input(objects, source, limits)?;
    let sources = checked_heads(source_heads)?;
    let targets = checked_heads(target_heads)?;
    let heads: Vec<_> = sources
        .iter()
        .chain(&targets)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if heads.len() > 64 {
        return Err(GraphMergeError::Limit("conflict sides"));
    }
    let ancestry = Ancestry::read(&heads, |id| objects.parents(id))?;
    let related = |set: &[StepId]| {
        set.iter()
            .any(|a| set.iter().any(|b| ancestry.precedes(a, b)))
    };
    if related(&sources) || related(&targets) {
        return Err(invalid("each input head set must be an antichain"));
    }
    let included = |source: &StepId| {
        targets
            .iter()
            .any(|target| source == target || ancestry.precedes(source, target))
    };
    if targets.len() == 1 && sources.iter().all(included) {
        return Err(GraphMergeError::NoChanges);
    }
    let bases = ancestry.merge_bases(|id| objects.parents(id))?;
    if bases.len() > 64 {
        return Err(GraphMergeError::Limit("conflict bases"));
    }
    let bases = MergeBases::of(bases, |id| objects.parents(id))?;
    InputValidator::new(objects, &files, limits).steps(heads.iter().chain(bases.to_read()))?;
    let joined = bases.merged(objects, &files, file_policy, limits)?;
    let objects = joined.as_ref().unwrap_or(objects);
    let mut unmerged =
        GraphMergePlan::unmerged([sources, targets], bases.steps.clone(), file_policy, limits)?;
    unmerged.enforced_host = executor.and_then(FileExecutor::profile);
    // A receipt lets a Lens read one real base only.
    let executor = executor.filter(|_| bases.steps.len() == 1);
    let bases = &bases.walked[..];
    let sides = &heads;
    let mut misplaced = BTreeSet::new();
    let (mut planner, root) = loop {
        let mut planner = Planner::new(objects, &files, executor, unmerged.clone());
        planner.install_renames(bases, sides)?;
        let known = misplaced.iter().map(RepoPath::to_string);
        planner.moved.extend(known.map(|path| (path, None)));
        let lens_files = match (executor, bases, &sides[..]) {
            (Some(_), [base], [a, b]) => planner.lens_files([base, a, b]),
            _ => Default::default(),
        };
        // The walk owns the planner, so that a panic drops the calls ahead too.
        let (planner, root) = ahead::beside(executor, file_policy, lens_files, move |ahead| {
            planner.ahead = ahead;
            let root = planner.root(bases, sides);
            planner.ahead = None;
            (planner, root)
        });
        let root = root?;
        // Merged again, with a Conflict at each of these.
        let found = planner.misplaced(&root, sides)?;
        if found.is_empty() {
            break (planner, root);
        }
        if found.is_subset(&misplaced) {
            return Err(invalid("a file that both sides have would be lost"));
        }
        misplaced.extend(found);
    };
    if planner.moved.values().any(Option::is_some) {
        return Err(invalid(
            "a conflict of moved files is not on all of its paths",
        ));
    }
    planner.plan.step = Step::new(heads, root.clone()).map_err(invalid)?;
    planner.retain_conflicts(&root, 0, None)?;
    planner.charge(planner.plan.step.identity_bytes().len())?;
    if planner.plan.installation_bundle()?.canonical_len()? > limits.max_output_bytes {
        return Err(GraphMergeError::Limit("serialized output bytes"));
    }
    Ok(planner.plan)
}

fn checked_heads(input: &[StepId]) -> MergeResult<Vec<StepId>> {
    if input.is_empty() || input.len() > 64 {
        return Err(invalid("heads require 1..=64 entries"));
    }
    let set: BTreeSet<_> = input.iter().cloned().collect();
    if set.len() != input.len() {
        return Err(invalid("duplicate input head"));
    }
    Ok(set.into_iter().collect())
}

/// Proves the complete selected closure is present and structurally valid.
/// Every Tree, Symlink, Tombstone and Conflict (including its payload) is read
/// and checked. Resident (in-memory) File content is verified and charged; a
/// lazy source proves presence without reading, and content it supplies later
/// is verified on load.
struct InputValidator<'a> {
    objects: &'a MergeObjects,
    files: &'a Files<'a>,
    limits: GraphMergeLimits,
    paths: usize,
    seen_metadata: BTreeSet<String>,
    validated_conflicts: BTreeSet<ConflictId>,
}
impl<'a> InputValidator<'a> {
    fn new(objects: &'a MergeObjects, files: &'a Files<'a>, limits: GraphMergeLimits) -> Self {
        Self {
            objects,
            files,
            limits,
            paths: 0,
            seen_metadata: BTreeSet::new(),
            validated_conflicts: BTreeSet::new(),
        }
    }
    fn metadata(&mut self, id: &str, byte_length: usize) -> MergeResult<()> {
        if self.seen_metadata.insert(id.to_string()) {
            self.files.charge(byte_length)?;
        }
        Ok(())
    }
    /// Validates everything `steps` hold, including objects that a trivial rule
    /// would otherwise reuse without examining their contents.
    fn steps<'s>(&mut self, steps: impl IntoIterator<Item = &'s StepId>) -> MergeResult<()> {
        for id in steps {
            let root = self.objects.step(id)?.root_tree_id();
            self.tree(root, &mut String::new(), 0)?;
        }
        let conflicts = self.validated_conflicts.iter();
        for merge in RenameMerge::of(conflicts.map(|id| &self.objects.conflicts[id])) {
            merge.validate(self.objects, self.limits)?;
        }
        Ok(())
    }
    /// `path` is the Tree's own, extended in place for each entry.
    fn tree(&mut self, id: &TreeId, path: &mut String, depth: usize) -> MergeResult<()> {
        if depth > self.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        let tree = self
            .objects
            .trees
            .get(id)
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))?;
        if tree.id() != id {
            return Err(invalid("Tree map key mismatch"));
        }
        if tree.entries().len() > self.limits.max_input_paths {
            return Err(GraphMergeError::Limit("paths"));
        }
        self.metadata(id.as_str(), tree.identity_len().map_err(invalid)?)?;
        let prefix = path.len();
        for entry in tree.entries() {
            self.paths = self
                .paths
                .checked_add(1)
                .ok_or(GraphMergeError::Limit("paths"))?;
            if self.paths > self.limits.max_input_paths {
                return Err(GraphMergeError::Limit("paths"));
            }
            path.truncate(prefix);
            if prefix > 0 {
                path.push('/');
            }
            path.push_str(entry.name().as_str());
            RepoPath::check(path).map_err(invalid)?;
            if entry.executable() && !matches!(entry.target(), TreeEntryTarget::File { .. }) {
                return Err(invalid("non-file executable bit"));
            }
            match entry.target() {
                TreeEntryTarget::File { file_id } => {
                    self.files.require(file_id, "File content ID mismatch")?;
                }
                TreeEntryTarget::Tree { tree_id } => self.tree(tree_id, path, depth + 1)?,
                TreeEntryTarget::Symlink { symlink_id } => {
                    let value = self
                        .objects
                        .symlinks
                        .get(symlink_id)
                        .ok_or_else(|| GraphMergeError::Missing(symlink_id.to_string()))?;
                    if value.id() != symlink_id {
                        return Err(invalid("Symlink map key mismatch"));
                    }
                    self.metadata(
                        symlink_id.as_str(),
                        value.identity_bytes().map_err(invalid)?.len(),
                    )?;
                }
                TreeEntryTarget::Conflict { conflict_id } => {
                    let conflict = self
                        .objects
                        .conflicts
                        .get(conflict_id)
                        .ok_or_else(|| GraphMergeError::Missing(conflict_id.to_string()))?;
                    if conflict.id() != *conflict_id
                        || !conflict
                            .anchor_paths()?
                            .contains(&RepoPath::parse(path.as_str()).map_err(invalid)?)
                    {
                        return Err(invalid("conflict map key/placement mismatch"));
                    }
                    if self.validated_conflicts.contains(conflict_id) {
                        continue;
                    }
                    self.metadata(conflict_id.as_str(), conflict.canonical_bytes()?.len())?;
                    for file in conflict.payload_file_ids()? {
                        self.retained_entry(
                            &TreeEntry::new(
                                entry.name().clone(),
                                TreeEntryTarget::file(file),
                                false,
                            ),
                            path,
                            depth + 1,
                        )?;
                    }
                    conflict.validate_payload_in(self.files)?;
                    self.files.release();
                    for (retained_path, retained) in conflict
                        .placed_entries("bases")?
                        .into_iter()
                        .chain(conflict.placed_entries("sides")?)
                    {
                        if let Some(retained) = retained {
                            self.retained_entry(&retained, retained_path.as_str(), depth + 1)?;
                        }
                    }
                    self.validated_conflicts.insert(conflict_id.clone());
                }
                TreeEntryTarget::Tombstone { tombstone_id } => {
                    let tombstone = self
                        .objects
                        .tombstones
                        .get(tombstone_id)
                        .ok_or_else(|| GraphMergeError::Missing(tombstone_id.to_string()))?;
                    if tombstone.id() != tombstone_id {
                        return Err(invalid("Tombstone map key mismatch"));
                    }
                    self.metadata(
                        tombstone_id.as_str(),
                        tombstone.identity_bytes().map_err(invalid)?.len(),
                    )?;
                }
            }
        }
        path.truncate(prefix);
        if depth == 0 {
            conflict_layout::validate_occurrences(self.objects, id, self.limits)?;
        }
        Ok(())
    }

    fn retained_entry(&mut self, entry: &TreeEntry, path: &str, depth: usize) -> MergeResult<()> {
        self.paths += 1;
        if self.paths > self.limits.max_input_paths {
            return Err(GraphMergeError::Limit("paths"));
        }
        if depth > self.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        match entry.target() {
            TreeEntryTarget::Tree { tree_id } => {
                self.tree(tree_id, &mut path.to_owned(), depth)?;
            }
            TreeEntryTarget::File { file_id } => {
                self.files.require(file_id, "retained File ID mismatch")?;
            }
            TreeEntryTarget::Symlink { symlink_id } => {
                if self
                    .objects
                    .symlinks
                    .get(symlink_id)
                    .is_none_or(|s| s.id() != symlink_id)
                {
                    return Err(GraphMergeError::Missing(symlink_id.to_string()));
                }
            }
            _ => return Err(invalid("invalid retained conflict value")),
        }
        Ok(())
    }
}

type TermEntry = (StepId, Option<TreeEntry>);
/// A Tree of a side. One of a base goes without its Step: a Conflict names the
/// real bases, and reads them itself.
type SideTree = (StepId, Option<TreeId>);

fn is_conflict(entry: &TreeEntry) -> bool {
    entry.target().conflict_id().is_some()
}

fn is_undecided(entry: &TreeEntry) -> bool {
    let conflict = entry.target().conflict_id();
    conflict.is_some_and(|id| *id == undecided())
}

/// The one entry (or absence) that every side holds, or that every side which
/// changed the only base holds: one that still has a Conflict of the base chose
/// nothing.
fn settled<'a>(
    bases: &[Option<&'a TreeEntry>],
    sides: &[Option<&'a TreeEntry>],
) -> Option<Option<&'a TreeEntry>> {
    if sides.iter().all(|side| *side == sides[0]) {
        return Some(sides[0]);
    }
    let base = match bases {
        [] => None,
        [base] => *base,
        _ => return None,
    };
    let mut changed = sides.iter().copied().filter(|side| *side != base);
    let first = changed.next()?;
    changed.all(|side| side == first).then_some(first)
}

struct Planner<'a> {
    objects: &'a MergeObjects,
    files: &'a Files<'a>,
    executor: Option<&'a dyn FileExecutor>,
    plan: GraphMergePlan,
    paths: usize,
    output_bytes: usize,
    retained_trees: BTreeSet<(TreeId, Option<&'static str>)>,
    /// The paths still to walk that both sides changed around a move, with the
    /// Conflict to place there: none when it could not name the bases.
    moved: BTreeMap<String, Option<ConflictId>>,
    ahead: Option<ahead::Ahead>,
    /// Whether the result is only a base: what nothing merges is `undecided`.
    join: bool,
    /// Whether a receipt will vouch for the Conflicts that need one: a Lens with
    /// its blocks, or the placements of a rename.
    receipt: bool,
}
impl<'a> Planner<'a> {
    fn new(
        objects: &'a MergeObjects,
        files: &'a Files<'a>,
        executor: Option<&'a dyn FileExecutor>,
        plan: GraphMergePlan,
    ) -> Self {
        Self {
            objects,
            files,
            executor,
            plan,
            paths: 0,
            output_bytes: 0,
            retained_trees: BTreeSet::new(),
            moved: BTreeMap::new(),
            ahead: None,
            join: false,
            receipt: true,
        }
    }
    fn charge(&mut self, bytes: usize) -> MergeResult<()> {
        self.output_bytes = self
            .output_bytes
            .checked_add(bytes)
            .ok_or(GraphMergeError::Limit("output bytes"))?;
        if self.output_bytes > self.plan.limits.max_output_bytes {
            return Err(GraphMergeError::Limit("output bytes"));
        }
        Ok(())
    }
    /// The merged root Tree of present Steps.
    fn root(&mut self, bases: &[StepId], sides: &[StepId]) -> MergeResult<TreeId> {
        let root = |id: &StepId| Some(self.objects.steps[id].root_tree_id().clone());
        let bases: Vec<_> = bases.iter().map(root).collect();
        let sides: Vec<_> = sides.iter().map(|id| (id.clone(), root(id))).collect();
        let root = self.tree("", &bases, &sides, 0)?;
        Ok(root.expect("a root, even empty"))
    }
    /// `None` for a folder in which nothing is left: no checkout can hold it.
    fn tree(
        &mut self,
        prefix: &str,
        bases: &[Option<TreeId>],
        sides: &[SideTree],
        depth: usize,
    ) -> MergeResult<Option<TreeId>> {
        if depth > self.plan.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        let objects = self.objects;
        // Entries are sorted by name: the lists of all terms are read in step.
        let mut lists: Vec<_> = bases
            .iter()
            .chain(sides.iter().map(|(_, id)| id))
            .map(|id| {
                id.as_ref()
                    .map_or(&[][..], |id| objects.trees[id].entries())
            })
            .collect();
        let mut row = vec![];
        let mut entries = vec![];
        while let Some(name) = lists
            .iter()
            .filter_map(|l| l.first())
            .map(|e| e.name())
            .min()
        {
            self.paths += 1;
            if self.paths > self.plan.limits.max_paths {
                return Err(GraphMergeError::Limit("paths"));
            }
            row.clear();
            for list in &mut lists {
                let entry = list.split_first().filter(|(entry, _)| entry.name() == name);
                if let Some((_, rest)) = entry {
                    *list = rest;
                }
                row.push(
                    entry.map(|(entry, _)| entry).filter(|entry| {
                        !matches!(entry.target(), TreeEntryTarget::Tombstone { .. })
                    }),
                );
            }
            let (mut b, s) = row.split_at(bases.len());
            let (mut moved, mut moved_inside) = (None, false);
            if !self.moved.is_empty() {
                let path = joined(prefix, name.as_str());
                moved = self.moved.remove(&path);
                moved_inside = self.has_moved_in(&path);
            }
            if let Some(Some(id)) = moved {
                let target = TreeEntryTarget::conflict(id);
                entries.push(TreeEntry::new(name.clone(), target, false));
                continue;
            }
            let mut real = vec![];
            if moved.is_some() || b.iter().flatten().any(|base| is_undecided(base)) {
                let path = joined(prefix, name.as_str());
                let steps = self.plan.merge_bases.iter();
                real.extend(steps.map(|step| objects.entry_at(step, &path)));
                b = &real;
            }
            if let Some(entry) = settled(b, s).filter(|_| !moved_inside) {
                entries.extend(entry.cloned());
                continue;
            }
            let steps = sides.iter().map(|(step, _)| step.clone());
            let s: Vec<_> = steps.zip(s.iter().map(|entry| entry.cloned())).collect();
            entries.extend(self.entry(&joined(prefix, name.as_str()), name, b, &s, depth)?);
            self.files.release();
        }
        if entries.is_empty() && !prefix.is_empty() {
            return Ok(None);
        }
        let tree = Tree::new(entries).map_err(invalid)?;
        let id = tree.id().clone();
        if !self.plan.trees.contains_key(&id) {
            self.charge(tree.identity_len().map_err(invalid)?)?;
            self.plan.trees.insert(id.clone(), tree);
        }
        Ok(Some(id))
    }
    /// Whether both sides changed, around a move, a path of the folder at `path`:
    /// even a folder that a single side changed may have one.
    fn has_moved_in(&self, path: &str) -> bool {
        let folder = format!("{path}/");
        let next = self.moved.range(folder.clone()..).next();
        next.is_some_and(|(path, _)| path.starts_with(&folder))
    }
    /// The entry of a name that is not `settled`.
    fn entry(
        &mut self,
        path: &str,
        name: &RepoPathComponent,
        bases: &[Option<&TreeEntry>],
        sides: &[TermEntry],
        depth: usize,
    ) -> MergeResult<Option<TreeEntry>> {
        let tree = |entry: &TreeEntry| entry.target().tree_id().cloned();
        let present = sides.iter().filter_map(|(_, entry)| entry.as_ref());
        // A side without this folder has none of its files.
        if (bases.iter().copied().flatten().chain(present)).all(|entry| tree(entry).is_some()) {
            let bases: Vec<_> = bases.iter().map(|base| base.and_then(tree)).collect();
            let sides: Vec<_> = (sides.iter())
                .map(|(step, entry)| (step.clone(), entry.as_ref().and_then(tree)))
                .collect();
            let folder = self.tree(path, &bases, &sides, depth + 1)?;
            let folder = folder.map(TreeEntryTarget::tree);
            return Ok(folder.map(|target| TreeEntry::new(name.clone(), target, false)));
        }
        let terms = match (bases, sides) {
            ([base], [(_, a), (_, b)]) => Some([*base, a.as_ref(), b.as_ref()]),
            _ => None,
        };
        let merged = |file| {
            let mode = terms.is_some_and(merged_mode);
            let target = TreeEntryTarget::file(file);
            Ok(Some(TreeEntry::new(name.clone(), target, mode)))
        };
        let contents = terms.and_then(file_contents);
        if let Some(file) = contents.and_then(merged_content) {
            return merged(file.clone());
        }
        let execution = match contents {
            Some(contents) => self.reconcile(path, contents, [&sides[0].0, &sides[1].0])?,
            None => None,
        };
        let conflicted = |id| TreeEntry::new(name.clone(), TreeEntryTarget::conflict(id), false);
        if self.join {
            return Ok(Some(conflicted(undecided())));
        }
        let steps = self.plan.merge_bases.iter();
        let bases: Vec<TermEntry> = steps
            .map(|step| (step.clone(), self.objects.entry_at(step, path).cloned()))
            .collect();
        if (bases.iter().chain(sides)).any(|(_, entry)| entry.as_ref().is_some_and(is_conflict)) {
            return self.expanded_conflict(path, name, &bases, sides);
        }
        if let Some(bytes) = execution.as_ref().and_then(LensCall::merged) {
            let file = FileId::from_bytes(bytes);
            self.output_file(&file, bytes)?;
            self.record_execution(path, &bases, sides, execution.as_ref(), None)?;
            return merged(file);
        }
        let execution = execution.filter(|_| self.receipt);
        let id = self.file_conflict(path, &bases, sides, execution.as_ref())?;
        self.record_execution(path, &bases, sides, execution.as_ref(), Some(&id))?;
        Ok(Some(conflicted(id)))
    }
    /// Hands a file whose content both sides changed to its Lens. `None` when no
    /// Lens reads it.
    fn reconcile(
        &mut self,
        path: &str,
        contents: [&FileId; 3],
        sides: [&StepId; 2],
    ) -> MergeResult<Option<LensCall>> {
        let (Some(executor), Some(request)) =
            (self.executor, self.lens_call(path, contents, sides)?)
        else {
            return Ok(None);
        };
        let pin = request.lens.clone();
        let implementation_digest = executor
            .implementation_digest(&pin)
            .ok_or_else(|| invalid("the host has no implementation of this Lens"))?;
        let content =
            |id| -> MergeResult<_> { Ok(self.files.get(id, "File content ID mismatch")?.to_vec()) };
        let [base, a, b] = contents;
        let request = with_contents(request, [content(base)?, content(a)?, content(b)?]);
        let ahead = self.ahead.as_mut();
        let started = ahead.and_then(|ahead| ahead.take(&request, self.files));
        let policy = self.plan.file_policy;
        let plan = match started {
            Some(plan) => plan,
            None => executor.reconcile(&request, policy, &AtomicBool::new(false))?,
        };
        Ok(Some(LensCall {
            pin,
            implementation_digest,
            result: match plan.outcome {
                FileMergeOutcome::Semantic(result) => Some(result),
                FileMergeOutcome::Structural(_) => None,
            },
        }))
    }
    /// Adds the Conflict of an entry that nothing merged, by blocks when a Lens
    /// found them.
    fn file_conflict(
        &mut self,
        path: &str,
        bases: &[TermEntry],
        sides: &[TermEntry],
        execution: Option<&LensCall>,
    ) -> MergeResult<ConflictId> {
        let pin = execution.map(|call| (&call.pin, call.implementation_digest.as_str()));
        let mut conflict = conflict(path, bases, sides, pin)?;
        if let Some(result) = execution.and_then(|call| call.result.as_ref()) {
            let p = placement(path)?;
            let terms = [
                term("base", &bases[0].0, &bases[0].1, &p)?,
                term("side", &sides[0].0, &sides[0].1, &p)?,
                term("side", &sides[1].0, &sides[1].1, &p)?,
            ];
            let ordered = terms.each_ref().map(|t| t["termId"].as_str().unwrap());
            let max_bytes = self.plan.limits.max_output_bytes;
            let (upgraded, files) =
                semantic_blocks::upgrade(conflict, result, ordered, self.files, max_bytes)?;
            conflict = upgraded;
            for (id, bytes) in files {
                self.output_file(&id, &bytes)?;
            }
        }
        let id = conflict.id();
        self.charge(conflict.canonical_bytes()?.len())?;
        self.plan.conflicts.insert(id.clone(), conflict);
        Ok(id)
    }
    fn output_file(&mut self, id: &FileId, bytes: &[u8]) -> MergeResult<()> {
        if !self.plan.files.contains_key(id) {
            self.charge(bytes.len())?;
            self.plan.files.insert(id.clone(), bytes.to_vec());
        }
        Ok(())
    }
    /// The call that reconciles a file changed on both sides, without the
    /// contents. `None` keeps the file whole: no Lens is for it, or it is more
    /// than one may read.
    fn lens_call(
        &self,
        path: &str,
        contents: [&FileId; 3],
        sides: [&StepId; 2],
    ) -> MergeResult<Option<LensReconcileRequest>> {
        let Some(pin) = self.executor.and_then(|executor| executor.lens_for(path)) else {
            return Ok(None);
        };
        let request = lens_request(pin, path, sides);
        let policy = self.plan.file_policy;
        if policy.quota == FailureAction::StructuralFallback {
            let mut size = reconciliation::input_bytes(&request);
            for id in contents {
                let length = self.files.length(id)?;
                size = size.and_then(|size| size.checked_add(length));
            }
            if size.is_none_or(|size| size > policy.limits.max_input_bytes) {
                return Ok(None);
            }
        }
        Ok(Some(request))
    }
    fn record_execution(
        &mut self,
        path: &str,
        bases: &[TermEntry],
        sides: &[TermEntry],
        execution: Option<&LensCall>,
        conflict: Option<&ConflictId>,
    ) -> MergeResult<()> {
        let Some(execution) = execution else {
            return Ok(());
        };
        let placement = placement(path)?;
        let mut roles = vec![];
        for (kind, entries) in [("base", bases), ("side", sides)] {
            for (index, (step, entry)) in entries.iter().enumerate() {
                let term = term(kind, step, entry, &placement)?;
                roles.push(layrs_sync::v3::TermRole {
                    term_id: ObjectId::parse(term["termId"].as_str().unwrap()).map_err(invalid)?,
                    role: if kind == "base" {
                        layrs_sync::v3::TermRoleKind::Base
                    } else if index == 0 {
                        layrs_sync::v3::TermRoleKind::Existing
                    } else {
                        layrs_sync::v3::TermRoleKind::Incoming
                    },
                });
            }
        }
        roles.sort_by(|a, b| (&a.term_id, a.role).cmp(&(&b.term_id, b.role)));
        self.plan.executions.push(PendingExecution {
            path: RepoPath::parse(path).map_err(invalid)?,
            pin: execution.pin.clone(),
            implementation_digest: execution.implementation_digest.clone(),
            term_roles: roles,
            conflict: conflict.cloned(),
        });
        Ok(())
    }
}

/// One Lens call of the plan. No `result` when its file is kept whole.
struct LensCall {
    pin: LensPin,
    implementation_digest: String,
    result: Option<LensReconcileResult>,
}
impl LensCall {
    /// The content of the file, if nothing in it conflicts.
    fn merged(&self) -> Option<&[u8]> {
        let resolved = self.result.as_ref()?.resolved.as_ref()?;
        Some(&resolved.bytes)
    }
}

/// The contents of a base and its two sides, if all three are files.
fn file_contents(terms: [Option<&TreeEntry>; 3]) -> Option<[&FileId; 3]> {
    let [base, a, b] = terms.map(|entry| entry?.target().file_id());
    Some([base?, a?, b?])
}

/// The content of a file that one side at most changed, or both alike: no Lens
/// is asked for it.
fn merged_content([base, a, b]: [&FileId; 3]) -> Option<&FileId> {
    if a == b || b == base {
        Some(a)
    } else {
        (a == base).then_some(b)
    }
}

/// The executable bit of a base and its two sides once merged: the one a side
/// changed.
fn merged_mode(terms: [Option<&TreeEntry>; 3]) -> bool {
    let [base, a, b] = terms.map(|entry| entry.is_some_and(TreeEntry::executable));
    if b == base { a } else { b }
}

fn lens_request(pin: LensPin, path: &str, sides: [&StepId; 2]) -> LensReconcileRequest {
    LensReconcileRequest::new(
        pin,
        path,
        None,
        LensReconcileSideContract::absent(),
        LensReconcileSideContract::absent(),
        LensReconcileSideContract::absent(),
        LensReconcileLabelsContract {
            existing: sides[0].to_string(),
            incoming: sides[1].to_string(),
        },
    )
}

fn with_contents(
    mut request: LensReconcileRequest,
    contents: [Vec<u8>; 3],
) -> LensReconcileRequest {
    [request.base, request.existing, request.incoming] =
        contents.map(|bytes| LensReconcileSideContract::present(bytes, None));
    request
}

fn joined(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}
fn digest(domain: &'static str, value: &Value) -> MergeResult<ObjectId> {
    let payload = canonical_json(value).map_err(invalid)?;
    ObjectId::parse(format!(
        "blake3:{}",
        blake3::hash(&domain_separated_bytes(domain, &payload))
    ))
    .map_err(invalid)
}
fn placement(path: &str) -> MergeResult<Value> {
    let path = RepoPath::parse(path).map_err(invalid)?;
    let mut value = json!({"path": path, "role": "primary"});
    value["placementId"] = json!(digest("layrs-conflict-placement-v1", &value)?);
    Ok(value)
}
#[cfg(test)]
mod tests;
