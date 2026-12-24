//! Native immutable-tree planning. All proposed objects are returned in memory;
//! acceptance, authorization, recovery journaling and Worktree writes are external.

use crate::reconciliation::{self, FailureAction, FileMergeOutcome, FileMergePolicy, NativeLens};
use layrs_core::scm::*;
use layrs_graph::scm::Ancestry;
use layrs_lens_sdk::{
    LensReconcileLabelsContract, LensReconcileRequest, LensReconcileSideContract,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;

mod ahead;
mod canonical;
mod conflict_layout;
mod files;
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
pub use receipt::{ReceiptContext, ReceiptHostAttestation};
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
        write!(f, "{self:?}")
    }
}
impl std::error::Error for GraphMergeError {}

type MergeResult<T> = std::result::Result<T, GraphMergeError>;
fn invalid(error: impl std::fmt::Display) -> GraphMergeError {
    GraphMergeError::Invalid(error.to_string())
}

/// Verified immutable input closure, independent of any checkout or SQL order.
/// With the plain entry points every closure File must be in `files`. The
/// `*_with_source` entry points accept a partial `files` map: any other File
/// must be proven present by a [`MergeFileSource`] and is loaded only if read.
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
        self.steps
            .get(id)
            .ok_or_else(|| GraphMergeError::Missing(id.to_string()))
    }
    fn parents(&self, id: &StepId) -> MergeResult<Vec<StepId>> {
        Ok(self.step(id)?.parent_step_ids().to_vec())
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
    /// large checkouts (council s21 r1).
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
    pub(crate) executions: Vec<PendingExecution>,
    pub(crate) file_policy: FileMergePolicy,
    pub(crate) limits: GraphMergeLimits,
    pub(crate) semantic_execution: bool,
    pub(crate) enforced_host: Option<Value>,
}

impl GraphMergePlan {
    pub fn limits(&self) -> GraphMergeLimits {
        self.limits
    }
    /// Canonical objects to install alongside the pre-existing immutable input
    /// closure. This transport-neutral bundle is not an acceptance transaction.
    pub fn installation_bundle(&self) -> MergeResult<InstallationBundle> {
        let mut chunks = vec![];
        let mut manifests = vec![];
        for (id, bytes) in &self.files {
            if bytes.is_empty() {
                manifests.push(FileManifest::empty(ChunkingDescriptor::single()).map_err(invalid)?);
            } else {
                let chunk = Chunk::new(bytes.clone()).map_err(invalid)?;
                let manifest = FileManifest::new(
                    id.clone(),
                    bytes.len() as u64,
                    ChunkingDescriptor::single(),
                    vec![
                        FileChunk::new(chunk.id().clone(), 0, bytes.len() as u64)
                            .map_err(invalid)?,
                    ],
                )
                .map_err(invalid)?;
                chunks.push(chunk);
                manifests.push(manifest);
            }
        }
        chunks.sort_by(|a, b| a.id().cmp(b.id()));
        manifests.sort_by(|a, b| a.id().cmp(b.id()));
        Ok(InstallationBundle {
            step: self.step.clone(),
            trees: self.trees.values().cloned().collect(),
            conflicts: self.conflicts.values().cloned().collect(),
            chunks,
            file_manifests: manifests,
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
    pub fn trees(&self) -> &BTreeMap<TreeId, Tree> {
        &self.trees
    }
    pub fn files(&self) -> &BTreeMap<FileId, Vec<u8>> {
        &self.files
    }
    pub fn conflicts(&self) -> &BTreeMap<ConflictId, PlannedConflict> {
        &self.conflicts
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallationBundle {
    pub step: Step,
    pub trees: Vec<Tree>,
    pub conflicts: Vec<PlannedConflict>,
    pub chunks: Vec<Chunk>,
    pub file_manifests: Vec<FileManifest>,
}

impl InstallationBundle {
    pub fn canonical_bytes(&self) -> MergeResult<Vec<u8>> {
        canonical_json(self).map_err(invalid)
    }
    /// The length of `canonical_bytes`, which only orders the same tokens.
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
    pin: layrs_lens_sdk::LensPin,
    implementation_digest: String,
    term_roles: Vec<layrs_sync::v3::TermRole>,
    conflict: Option<ConflictId>,
}

/// How differing File contents are reconciled.
#[derive(Clone, Copy)]
pub enum MergeMode<'a> {
    /// No Lens is invoked, including for text.
    Structural,
    /// In-process Lens engine, never eligible for a semantic receipt.
    Native,
    /// Every semantic call runs in this capability-constrained host; its
    /// profile enters the plan, which exists only if all calls succeeded.
    Sandboxed(&'a crate::wasm_host::WasmHost),
}

trait FileExecutor: Sync {
    fn pin(&self, lens: NativeLens) -> layrs_lens_sdk::LensPin;
    fn allows_native(&self) -> bool {
        true
    }
    fn package_for(&self, _path: &str) -> Option<layrs_lens_sdk::LensPin> {
        None
    }
    fn implementation_digest(&self, pin: &layrs_lens_sdk::LensPin) -> Option<String> {
        Some(pin.digest.clone())
    }
    /// Calls that may run at once.
    fn workers(&self) -> usize {
        ahead::workers()
    }
    /// Fails early once `cancelled` is set.
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        cancelled: &AtomicBool,
    ) -> MergeResult<reconciliation::FileMergePlan>;
}
impl FileExecutor for crate::wasm_host::WasmHost {
    fn pin(&self, lens: NativeLens) -> layrs_lens_sdk::LensPin {
        crate::wasm_host::manifest(lens).pin().unwrap()
    }
    fn allows_native(&self) -> bool {
        crate::wasm_host::WasmHost::allows_native(self)
    }
    fn package_for(&self, path: &str) -> Option<layrs_lens_sdk::LensPin> {
        self.selected_package(path)
            .and_then(|manifest| manifest.pin())
    }
    fn implementation_digest(&self, pin: &layrs_lens_sdk::LensPin) -> Option<String> {
        crate::wasm_host::WasmHost::implementation_digest(self, pin).map(str::to_owned)
    }
    fn reconcile(
        &self,
        request: &LensReconcileRequest,
        policy: FileMergePolicy,
        cancelled: &AtomicBool,
    ) -> MergeResult<reconciliation::FileMergePlan> {
        self.reconcile_unless(request, policy, cancelled)
            .map_err(invalid)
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
    let (executor, enforced_host) = match mode {
        MergeMode::Sandboxed(host) => (
            Some(host as &dyn FileExecutor),
            Some(serde_json::to_value(host.profile()).map_err(invalid)?),
        ),
        _ => (None, None),
    };
    let semantic = !matches!(mode, MergeMode::Structural);
    plan_with(
        objects,
        source,
        source_heads,
        target_heads,
        file_policy,
        limits,
        semantic,
        executor,
        enforced_host,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_with(
    objects: &MergeObjects,
    source: Option<&dyn MergeFileSource>,
    source_heads: &[StepId],
    target_heads: &[StepId],
    file_policy: FileMergePolicy,
    limits: GraphMergeLimits,
    semantic_execution: bool,
    executor: Option<&dyn FileExecutor>,
    enforced_host: Option<Value>,
) -> MergeResult<GraphMergePlan> {
    if objects.steps.len() > limits.max_steps {
        return Err(GraphMergeError::Limit("steps"));
    }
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
    let mut step_bytes = 0usize;
    for (id, step) in &objects.steps {
        if id != step.id() {
            return Err(invalid("Step map key mismatch"));
        }
        step_bytes = step_bytes
            .checked_add(step.identity_bytes().len())
            .ok_or(GraphMergeError::Limit("input bytes"))?;
        if step_bytes > limits.max_input_bytes {
            return Err(GraphMergeError::Limit("input bytes"));
        }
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
    let files = Files::new(&objects.files, source, limits.max_input_bytes);
    files.charge(step_bytes)?;
    let mut validator = InputValidator::new(objects, &files, limits);
    // Validate the complete selected closure before planning, including objects
    // a trivial rule would otherwise reuse without examining their contents.
    for step in heads.iter().chain(&bases) {
        validator.tree(objects.step(step)?.root_tree_id(), &mut String::new(), 0)?;
    }
    let empty = Tree::new(vec![]).map_err(invalid)?;
    let placeholder = Step::new(heads.clone(), empty.id().clone()).map_err(invalid)?;
    let mut planner = Planner {
        objects,
        files: &files,
        executor,
        plan: GraphMergePlan {
            source_heads: sources,
            target_heads: targets,
            merge_bases: bases.clone(),
            step: placeholder,
            trees: BTreeMap::new(),
            files: BTreeMap::new(),
            conflicts: BTreeMap::new(),
            executions: vec![],
            file_policy,
            limits,
            semantic_execution,
            enforced_host,
        },
        paths: 0,
        output_bytes: 0,
        retained_trees: BTreeSet::new(),
        rename_overrides: BTreeMap::new(),
        ahead: None,
    };
    let roots = |ids: &[StepId]| {
        ids.iter()
            .map(|id| (id.clone(), Some(objects.steps[id].root_tree_id().clone())))
            .collect::<Vec<_>>()
    };
    planner.install_renames(&bases, &heads)?;
    let lens_files = match (executor, &bases[..], &heads[..]) {
        (Some(_), [base], [a, b]) => planner.lens_files([base, a, b]),
        _ => Default::default(),
    };
    let (bases, sides) = (roots(&bases), roots(&heads));
    // The walk owns the planner, so that a panic drops the calls ahead too.
    let (mut planner, root) = ahead::beside(executor, file_policy, lens_files, move |ahead| {
        planner.ahead = ahead;
        let root = planner.tree("", &bases, &sides, 0);
        planner.ahead = None;
        (planner, root)
    });
    let root = root?;
    planner.plan.step = Step::new(heads, root).map_err(invalid)?;
    let root = planner.plan.step.root_tree_id().clone();
    planner.retain_conflicts(&root, 0)?;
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
                    for (origin, retained_path, retained) in conflict
                        .placed_entries("bases")?
                        .into_iter()
                        .chain(conflict.placed_entries("sides")?)
                    {
                        self.objects.step(&origin)?;
                        if let Some(retained) = retained {
                            self.retained_entry(&retained, retained_path.as_str(), depth + 1)?;
                        }
                    }
                    conflict.validate_rename_context(self.objects, self.limits)?;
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
type TermTree = (StepId, Option<TreeId>);

/// The one entry (or absence) that every side holds, or that every side which
/// changed the only base holds. A retained Conflict is never settled.
fn settled<'a>(
    bases: &[Option<&'a TreeEntry>],
    sides: &[Option<&'a TreeEntry>],
) -> Option<Option<&'a TreeEntry>> {
    let mut terms = bases.iter().chain(sides).flatten();
    if terms.any(|entry| entry.target().conflict_id().is_some()) {
        return None;
    }
    if sides.iter().all(|side| *side == sides[0]) {
        return Some(sides[0]);
    }
    if bases.len() > 1 {
        return None;
    }
    let base = bases.first().copied().flatten();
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
    retained_trees: BTreeSet<TreeId>,
    rename_overrides: BTreeMap<String, ConflictId>,
    ahead: Option<ahead::Ahead>,
}
impl Planner<'_> {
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
    fn tree(
        &mut self,
        prefix: &str,
        bases: &[TermTree],
        sides: &[TermTree],
        depth: usize,
    ) -> MergeResult<TreeId> {
        if depth > self.plan.limits.max_depth {
            return Err(GraphMergeError::Limit("depth"));
        }
        let objects = self.objects;
        // Entries are sorted by name: the lists of all terms are read in step.
        let mut lists: Vec<_> = bases
            .iter()
            .chain(sides)
            .map(|(_, id)| {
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
            let (b, s) = row.split_at(bases.len());
            let renamed = !self.rename_overrides.is_empty()
                && (self.rename_overrides).contains_key(&joined(prefix, name.as_str()));
            if let Some(entry) = settled(b, s).filter(|_| !renamed) {
                entries.extend(entry.cloned());
                continue;
            }
            let terms = |trees: &[TermTree], row: &[Option<&TreeEntry>]| -> Vec<TermEntry> {
                let steps = trees.iter().map(|(step, _)| step.clone());
                steps.zip(row.iter().map(|entry| entry.cloned())).collect()
            };
            let (b, s) = (terms(bases, b), terms(sides, s));
            entries.extend(self.entry(&joined(prefix, name.as_str()), name, &b, &s, depth)?);
            self.files.release();
        }
        let tree = Tree::new(entries).map_err(invalid)?;
        let id = tree.id().clone();
        if !self.plan.trees.contains_key(&id) {
            self.charge(tree.identity_len().map_err(invalid)?)?;
            self.plan.trees.insert(id.clone(), tree);
        }
        Ok(id)
    }
    /// The entry of a name that is not `settled`, or that a rename overrides.
    fn entry(
        &mut self,
        path: &str,
        name: &RepoPathComponent,
        bases: &[TermEntry],
        sides: &[TermEntry],
        depth: usize,
    ) -> MergeResult<Option<TreeEntry>> {
        if let Some(id) = self.rename_overrides.get(path) {
            return Ok(Some(TreeEntry::new(
                name.clone(),
                TreeEntryTarget::conflict(id.clone()),
                false,
            )));
        }
        if bases.iter().chain(sides).any(|(_, entry)| {
            entry
                .as_ref()
                .is_some_and(|e| e.target().conflict_id().is_some())
        }) {
            return self.expanded_conflict(path, name, bases, sides);
        }
        if sides.iter().all(|(_, e)| {
            e.as_ref()
                .is_some_and(|e| matches!(e.target(), TreeEntryTarget::Tree { .. }))
        }) && bases.iter().all(|(_, e)| {
            e.as_ref()
                .is_none_or(|e| matches!(e.target(), TreeEntryTarget::Tree { .. }))
        }) {
            let roots = |terms: &[TermEntry]| {
                terms
                    .iter()
                    .map(|(step, entry)| {
                        (
                            step.clone(),
                            entry.as_ref().and_then(|e| e.target().tree_id().cloned()),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            let id = self.tree(path, &roots(bases), &roots(sides), depth + 1)?;
            return Ok(Some(TreeEntry::new(
                name.clone(),
                TreeEntryTarget::tree(id),
                false,
            )));
        }
        let is_file =
            |e: &Option<TreeEntry>| e.as_ref().is_some_and(|e| e.target().file_id().is_some());
        let mut execution = None;
        let mut semantic_conflict = None;
        if self.plan.semantic_execution
            && bases.len() == 1
            && sides.len() == 2
            && bases.iter().chain(sides).all(|(_, e)| is_file(e))
        {
            let base_mode = bases[0].1.as_ref().unwrap().executable();
            let mode_a = sides[0].1.as_ref().unwrap().executable();
            let mode_b = sides[1].1.as_ref().unwrap().executable();
            let mode = if mode_a == mode_b || mode_b == base_mode {
                mode_a
            } else {
                mode_b
            };
            let steps = [&sides[0].0, &sides[1].0];
            let ids = [&bases[0].1, &sides[0].1, &sides[1].1]
                .map(|entry| entry.as_ref().unwrap().target().file_id().unwrap());
            if let Some(request) = self.lens_call(path, ids, steps)? {
                let pin = request.lens.clone();
                let implementation_digest = self
                    .executor
                    .and_then(|executor| executor.implementation_digest(&pin))
                    .unwrap_or_else(|| pin.digest.clone());
                // Only a content leaf changed on several sides reaches here;
                // content of Files unchanged by a side is never read.
                let content = |id| -> MergeResult<_> {
                    Ok(self.files.get(id, "File content ID mismatch")?.to_vec())
                };
                let [base, existing, incoming] = ids;
                let contents = [content(base)?, content(existing)?, content(incoming)?];
                let request = with_contents(request, contents);
                let ahead = self.ahead.as_mut();
                let result = match self.executor {
                    Some(executor) => {
                        match ahead.and_then(|ahead| ahead.take(&request, self.files)) {
                            Some(result) => result,
                            None => executor.reconcile(
                                &request,
                                self.plan.file_policy,
                                &AtomicBool::new(false),
                            )?,
                        }
                    }
                    None => reconciliation::reconcile_file(&request, self.plan.file_policy)
                        .map_err(|e| invalid(format!("{e:?}")))?,
                };
                execution = Some((pin, implementation_digest));
                if let FileMergeOutcome::Semantic(result) = result.outcome {
                    if let Some(ref resolved) = result.resolved {
                        let file_id = FileId::from_bytes(&resolved.bytes);
                        if !self.plan.files.contains_key(&file_id) {
                            self.charge(resolved.bytes.len())?;
                            self.plan
                                .files
                                .insert(file_id.clone(), resolved.bytes.clone());
                        }
                        let (pin, implementation_digest) = execution.take().unwrap();
                        self.record_execution(
                            path,
                            bases,
                            sides,
                            pin,
                            implementation_digest,
                            None,
                        )?;
                        return Ok(Some(TreeEntry::new(
                            name.clone(),
                            TreeEntryTarget::file(file_id),
                            mode,
                        )));
                    }
                    semantic_conflict = Some(result);
                }
            }
        }
        let mut conflict = conflict(
            path,
            bases,
            sides,
            execution
                .as_ref()
                .map(|(pin, digest)| (pin, digest.as_str())),
        )?;
        if let Some(result) = semantic_conflict {
            let p = placement(path)?;
            let terms = [
                term("base", &bases[0].0, &bases[0].1, &p)?,
                term("side", &sides[0].0, &sides[0].1, &p)?,
                term("side", &sides[1].0, &sides[1].1, &p)?,
            ];
            let ordered = terms.each_ref().map(|t| t["termId"].as_str().unwrap());
            let (upgraded, files) = semantic_blocks::upgrade(
                conflict,
                &result,
                ordered,
                self.files,
                self.plan.limits.max_output_bytes,
            )?;
            conflict = upgraded;
            for (id, bytes) in files {
                if self.plan.files.contains_key(&id) {
                    continue;
                }
                self.charge(bytes.len())?;
                self.plan.files.insert(id, bytes);
            }
        }
        let id = conflict.id();
        self.charge(conflict.canonical_bytes()?.len())?;
        self.plan.conflicts.insert(id.clone(), conflict);
        if let Some((pin, implementation_digest)) = execution {
            self.record_execution(
                path,
                bases,
                sides,
                pin,
                implementation_digest,
                Some(id.clone()),
            )?;
        }
        Ok(Some(TreeEntry::new(
            name.clone(),
            TreeEntryTarget::conflict(id),
            false,
        )))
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
        let Some(pin) = self.lens_for(path) else {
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
    /// The Lens for files of that name, if any.
    fn lens_for(&self, path: &str) -> Option<layrs_lens_sdk::LensPin> {
        if let Some(pin) = self.executor.and_then(|e| e.package_for(path)) {
            return Some(pin);
        }
        let ext = path.rsplit('.').next().unwrap_or("");
        let lens = if layrs_lens_code::code_extensions().contains(&ext) {
            NativeLens::Code
        } else if ["txt", "md", "markdown", "rst", "log"].contains(&ext) {
            NativeLens::Text
        } else {
            return None;
        };
        match self.executor {
            Some(executor) => executor.allows_native().then(|| executor.pin(lens)),
            None => Some(
                reconciliation::native_manifest(lens)
                    .pin()
                    .expect("native pin"),
            ),
        }
    }
    fn record_execution(
        &mut self,
        path: &str,
        bases: &[TermEntry],
        sides: &[TermEntry],
        pin: layrs_lens_sdk::LensPin,
        implementation_digest: String,
        conflict: Option<ConflictId>,
    ) -> MergeResult<()> {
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
            pin,
            implementation_digest,
            term_roles: roles,
            conflict,
        });
        Ok(())
    }
}

/// `contents` are the base's, then those of the two `sides`.
fn lens_request(
    pin: layrs_lens_sdk::LensPin,
    path: &str,
    sides: [&StepId; 2],
) -> LensReconcileRequest {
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
