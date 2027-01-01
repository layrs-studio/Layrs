//! Composite admission view over durable state and one immutable WriteBatch.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;

use layrs_core::scm::{
    ActorId, AdmissionResolver, ChunkId, ConflictId, DeviceId, FileId, FileManifestId, LayerId,
    MarkerId, Operation, OperationId, OperationKind, ProofId, ReleaseId, RepositoryView,
    RepositoryViewId, SpaceId, Step, StepId, StoreId, SymlinkId, TombstoneId, TreeId, WorktreeId,
    validate_file_manifest_admission, validate_layer_admission, validate_marker_admission,
    validate_operation_admission, validate_release_admission,
    validate_release_publication_admission, validate_repository_view_admission,
    validate_repository_view_admission_beside, validate_step_admission,
    validate_step_observation_admission, validate_tree_admission, validate_worktree_admission,
};
use layrs_graph::scm::{OperationDag, StepDag};
use layrs_store::scm::{
    CanonicalObject, EntityRecord, Result, ScmReader, StoreError, StoreMutation, StoreObjectId,
    WriteBatch,
};

mod ancestry;
mod bounded;
mod budgets;
mod closure;
mod complete;
mod errors;
mod files;
mod graph;
mod objects;
#[cfg(debug_assertions)]
mod oracle;
mod products;
mod publication;
mod resolver;
mod worktree_parents;

pub use budgets::{MAX_BATCH_OBJECTS, MAX_OBJECT_DEPENDENCIES, preflight_batch_budgets};
#[cfg(any(test, feature = "test-support"))]
pub use files::existence_proofs_on_this_thread;

use bounded::BoundedHistory;
use budgets::*;
use complete::CompleteHistory;
use errors::*;
use graph::*;

type PreparedChunkSource<'a> = dyn Fn(&ChunkId) -> Result<Option<layrs_core::scm::Chunk>> + 'a;

/// Read-through resolver whose overlay is the entire batch, independent of
/// serialization order. Candidate forward references are therefore visible.
pub struct CompositeAdmissionResolver<'a> {
    reader: &'a dyn ScmReader,
    chunk_source: Option<&'a PreparedChunkSource<'a>>,
    batch: &'a WriteBatch,
    /// Whether a durable parent's Trees prove the Files they share with the
    /// batch's (`files_of_durable_bases`); not in the complete resolver debug
    /// builds compare with, which asks for every File.
    trusts_bases: bool,
    objects: HashMap<StoreObjectId, &'a CanonicalObject>,
    entities: BTreeMap<(&'static str, String), &'a EntityRecord>,
    /// Per Space, as the sets of ids below: asked without cloning a key.
    admissions: HashMap<&'a SpaceId, HashSet<&'a StoreObjectId>>,
    manifests_by_file: HashMap<FileId, BTreeSet<FileManifestId>>,
    history: History,
    durable_operation_heads: BTreeMap<SpaceId, Vec<OperationId>>,
    new_operations: BTreeMap<OperationId, Operation>,
    published_by_space: BTreeMap<SpaceId, OperationId>,
    object_cache: Mutex<HashMap<StoreObjectId, Option<CanonicalObject>>>,
    admitted_cache: Mutex<HashMap<SpaceId, HashMap<StoreObjectId, bool>>>,
    closed_admissions: Mutex<HashMap<SpaceId, HashSet<StoreObjectId>>>,
    file_manifest_cache: Mutex<HashMap<SpaceId, HashMap<FileId, Option<FileManifestId>>>>,
    /// Files proven closed in a Space by a durably admitted manifest, from the
    /// admission bitmaps, and those whose closure a finished walk already
    /// charged. Per Space, answered without cloning a key.
    durably_closed_files: Mutex<HashMap<SpaceId, HashSet<FileId>>>,
    charged_files: Mutex<HashMap<SpaceId, HashSet<FileId>>>,
    verified_files: Mutex<HashMap<FileId, bool>>,
    ancestor_cache: Mutex<BTreeMap<(StepId, StepId), bool>>,
    ancestor_queries: Budget,
    ancestor_relations: Budget,
    admission_visits: Budget,
    admission_edge_visits: Budget,
    failure: Mutex<Option<StoreError>>,
    /// The Store this resolver reads (identity and root), for process
    /// memos of checks that only grow true; `None` disables them.
    memo_scope: Option<String>,
}

/// What the resolver holds of the history behind the batch.
enum History {
    Complete(CompleteHistory),
    Bounded(BoundedHistory),
}

/// Beside an unreadable pack, a history too long to be loaded refuses every
/// new Step: says so, and what brings the Store back.
fn explain_long_history(reader: &dyn ScmReader, error: StoreError) -> StoreError {
    let too_long = matches!(error, StoreError::AdmissionBudgetExceeded { .. });
    if !too_long || reader.durable_admission_proves_closure().unwrap_or(true) {
        return error;
    }
    StoreError::Corruption {
        message: format!(
            "a pack of this Store cannot be read, and the history is too long to be checked without it ({error}). Put back the pack that `layrs doctor` names, or clone the project again"
        ),
    }
}

/// The memo scope of the Store `store_id` at `root` (`with_memo_scope`).
pub(crate) fn memo_scope_of(store_id: &StoreId, root: &std::path::Path) -> String {
    format!("{store_id}\n{}", root.display())
}

impl<'a> CompositeAdmissionResolver<'a> {
    /// The complete resolver: the whole reachable Step and Operation history
    /// is loaded and checked again (bounded by `MAX_GRAPH_NODES`). Writes reach
    /// it through `bounded`, beside an unreadable pack.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(reader: &'a dyn ScmReader, batch: &'a WriteBatch) -> Result<Self> {
        Self::build(reader, batch, false)
    }

    /// The resolver writes use: it reads no history, only what the batch
    /// carries and the durable records it names (`bounded.rs`), so a write
    /// costs the same however long the history is, with no bound on it. The
    /// complete resolver stays where history must be read: beside an unreadable
    /// pack.
    pub fn bounded(reader: &'a dyn ScmReader, batch: &'a WriteBatch) -> Result<Self> {
        let bounded = reader.durable_admission_proves_closure()?;
        let result = Self::build(reader, batch, bounded).map(|resolver| Self {
            trusts_bases: true,
            ..resolver
        });
        #[cfg(debug_assertions)]
        if let (true, Err(error)) = (bounded, &result) {
            oracle::check_refusal(reader, batch, error);
        }
        result
    }

    fn build(reader: &'a dyn ScmReader, batch: &'a WriteBatch, bounded: bool) -> Result<Self> {
        let references = preflight_batch_budgets(batch)?;
        let new_operations = new_operations(reader, batch)?;
        let published_by_space = published_by_space(batch);
        let spaces = new_operations.values().map(Operation::space_id);
        let durable_operation_heads =
            durable_operation_heads(reader, spaces.chain(published_by_space.keys()))?;
        let history = if bounded {
            BoundedHistory::read(reader, batch, &new_operations, &durable_operation_heads)
                .map(History::Bounded)?
        } else {
            CompleteHistory::load(reader, batch, &durable_operation_heads)
                .map(History::Complete)
                .map_err(|error| explain_long_history(reader, error))?
        };
        let objects = batch.canonical_objects().iter();
        let entities = batch.entity_records().iter();
        let admissions = admissions_by_space(batch);
        // Each object counts once per Space, stored already or not. What a batch for
        // one Space names, in memory already, comes on top of the limit.
        let named = if admissions.len() == 1 { references } else { 0 };
        let visits = MAX_ADMISSION_VISITS + named;
        Ok(Self {
            reader,
            chunk_source: None,
            batch,
            trusts_bases: false,
            objects: objects.map(|object| (object.object_id(), object)).collect(),
            entities: entities
                .map(|record| ((entity_kind(record), record.id_str().to_owned()), record))
                .collect(),
            admissions,
            manifests_by_file: manifests_by_file(batch),
            history,
            durable_operation_heads,
            new_operations,
            published_by_space,
            object_cache: Mutex::default(),
            admitted_cache: Mutex::default(),
            closed_admissions: Mutex::default(),
            file_manifest_cache: Mutex::default(),
            durably_closed_files: Mutex::default(),
            charged_files: Mutex::default(),
            verified_files: Mutex::default(),
            ancestor_cache: Mutex::default(),
            ancestor_queries: Budget::new("ancestor queries", MAX_ANCESTOR_QUERIES),
            ancestor_relations: Budget::new("ancestor relations", MAX_ANCESTOR_RELATIONS),
            admission_visits: Budget::new("admission object visits", visits),
            admission_edge_visits: Budget::new("admission edge visits", MAX_ADMISSION_EDGE_VISITS),
            failure: Mutex::default(),
            memo_scope: None,
        })
    }

    /// Names the Store read (its identity and root), enabling process memos
    /// of checks whose result can only stay true on that Store.
    pub(crate) fn with_memo_scope(mut self, scope: String) -> Self {
        self.memo_scope = Some(scope);
        self
    }

    pub(super) fn memo_scope(&self) -> Option<&str> {
        self.memo_scope.as_deref()
    }

    /// Read-only prepared content used to validate a materialization before its
    /// journal is created. IDs are independently checked here; it grants no
    /// admission or durable availability by itself.
    pub fn with_chunk_source(
        mut self,
        source: &'a dyn Fn(&ChunkId) -> Result<Option<layrs_core::scm::Chunk>>,
    ) -> Self {
        self.chunk_source = Some(source);
        self
    }

    /// Test support: whether the durable Operation `id` is below the current
    /// heads of its Space.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_published(&self, id: &OperationId) -> Result<bool> {
        self.frontier_retains(id)
    }

    /// Test support: as if `left` were all that is left of `MAX_ADMISSION_VISITS`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_admission_visits_left(self, left: usize) -> Result<Self> {
        self.admission_visits.charge(MAX_ADMISSION_VISITS - left)?;
        Ok(self)
    }

    /// Validates all contextual references without writing or opening a
    /// transaction. Backend failures take precedence over an induced false
    /// result from the infallible Core resolver adapter.
    pub fn validate_batch(&self) -> Result<()> {
        let result = self.check_batch();
        #[cfg(debug_assertions)]
        if matches!(self.history, History::Bounded(_)) {
            oracle::check_verdict(self, &result);
        }
        result
    }

    fn check_batch(&self) -> Result<()> {
        self.prefetch_tree_files()?;
        {
            let _span = crate::perf::span("validate.objects");
            for object in self.batch.canonical_objects() {
                let validation = self.validate_object(object)?;
                let id = object.object_id();
                self.finish_validation(validation, object_kind(object), id.as_str())?;
            }
        }
        {
            let _span = crate::perf::span("validate.entities");
            for record in self.batch.entity_records() {
                let validation = self.validate_entity(record);
                self.finish_validation(validation, entity_kind(record), record.id_str())?;
            }
        }
        {
            let _span = crate::perf::span("validate.frontiers");
            self.validate_operation_frontiers()?;
        }
        {
            let _span = crate::perf::span("validate.weave");
            self.validate_weave_operations()?;
        }
        {
            let _span = crate::perf::span("validate.admissions");
            crate::perf::count(
                "validate.admission_roots",
                self.batch.admissions().len() as u64,
            );
            for admission in self.batch.admissions() {
                self.validate_admission(admission.space_id(), admission.object_id())?;
            }
        }
        let _span = crate::perf::span("validate.mutations");
        for mutation in self.batch.mutations() {
            self.validate_mutation(mutation)?;
        }
        self.take_failure().map_or(Ok(()), Err)
    }

    fn validate_object(&self, object: &CanonicalObject) -> Result<layrs_core::scm::Result<()>> {
        Ok(match object {
            CanonicalObject::FileManifest(value) => {
                let _span = crate::perf::span("validate.object.manifest");
                validate_file_manifest_admission(value, self)
            }
            CanonicalObject::Tree(value) => {
                let _span = crate::perf::span("validate.object.tree");
                validate_tree_admission(value, self)
            }
            // A durable Step carried again (a receive re-sends its graph): its
            // Tree, parents and acyclicity were proven when it was admitted,
            // and `ensure_immutables` proves the bytes equal.
            CanonicalObject::Step(value) if self.known_durable(value.id()) => Ok(()),
            CanonicalObject::Step(value) => {
                let _span = crate::perf::span("validate.object.step");
                validate_step_admission(value, self)
            }
            CanonicalObject::RepositoryView(value) => {
                let _span = crate::perf::span("validate.object.view");
                match self.replaced_view(value)? {
                    Some(previous) => {
                        validate_repository_view_admission_beside(value, &previous, self)
                    }
                    None => validate_repository_view_admission(value, self),
                }
            }
            CanonicalObject::Product(value) => {
                value.validate_native_subset()?;
                Ok(())
            }
            CanonicalObject::ChunkRaw(_)
            | CanonicalObject::Symlink(_)
            | CanonicalObject::Tombstone(_)
            | CanonicalObject::Conflict(_) => Ok(()),
        })
    }

    /// Whether the batch carries a Step the bounded history knows durable.
    fn known_durable(&self, step: &StepId) -> bool {
        match &self.history {
            History::Bounded(history) => !history.steps.contains_key(step),
            History::Complete(_) => false,
        }
    }

    fn validate_entity(&self, record: &EntityRecord) -> layrs_core::scm::Result<()> {
        match record {
            EntityRecord::Space(_) => Ok(()),
            EntityRecord::Layer(value) => validate_layer_admission(value, self),
            EntityRecord::StepObservation(value) => {
                validate_step_observation_admission(value, self)
            }
            EntityRecord::Operation(value) => validate_operation_admission(value, self),
            EntityRecord::Worktree(value) => validate_worktree_admission(value, self),
            EntityRecord::Marker(value) => validate_marker_admission(value, self),
            EntityRecord::Release(value) => validate_release_admission(value, self),
            EntityRecord::ReleasePublication(value) => {
                validate_release_publication_admission(value, self)
            }
        }
    }

    fn finish_validation(
        &self,
        validation: layrs_core::scm::Result<()>,
        kind: &'static str,
        id: &str,
    ) -> Result<()> {
        if let Some(error) = self.take_failure() {
            return Err(error);
        }
        validation.map_err(|_| StoreError::AdmissionRejected {
            kind,
            id: id.to_owned(),
        })
    }

    fn resolve<T>(&self, result: Result<T>, fallback: T) -> T {
        match result {
            Ok(value) => value,
            Err(error) => {
                if let Ok(mut failure) = self.failure.lock() {
                    if failure.is_none() {
                        *failure = Some(error);
                    }
                }
                fallback
            }
        }
    }

    fn take_failure(&self) -> Option<StoreError> {
        self.failure.lock().ok().and_then(|mut value| value.take())
    }
}

fn admissions_by_space(batch: &WriteBatch) -> HashMap<&SpaceId, HashSet<&StoreObjectId>> {
    let mut admissions = HashMap::<_, HashSet<_>>::new();
    for admission in batch.admissions() {
        admissions
            .entry(admission.space_id())
            .or_default()
            .insert(admission.object_id());
    }
    admissions
}

fn manifests_by_file(batch: &WriteBatch) -> HashMap<FileId, BTreeSet<FileManifestId>> {
    let mut manifests = HashMap::<_, BTreeSet<_>>::new();
    for object in batch.canonical_objects() {
        if let CanonicalObject::FileManifest(manifest) = object {
            manifests
                .entry(manifest.file_id().clone())
                .or_default()
                .insert(manifest.id().clone());
        }
    }
    manifests
}

/// The batch's Operations that are not durable yet. One that is must be the
/// same, and a Space keeps its one Initialize.
fn new_operations(
    reader: &dyn ScmReader,
    batch: &WriteBatch,
) -> Result<BTreeMap<OperationId, Operation>> {
    let mut new = BTreeMap::new();
    for record in batch.entity_records() {
        let EntityRecord::Operation(operation) = record else {
            continue;
        };
        let id = operation.id();
        match reader.get_operation(id)? {
            Some(durable) if durable != *operation => {
                return Err(StoreError::Corruption {
                    message: format!(
                        "batch Operation {id} disagrees with the durable immutable payload"
                    ),
                });
            }
            Some(_) => {}
            None => {
                new.insert(id.clone(), operation.clone());
            }
        }
    }
    for operation in new
        .values()
        .filter(|operation| operation.kind() == OperationKind::Initialize)
    {
        // This one is not durable: any the Space has is another.
        if let Some(durable) = reader.initializer_in_space(operation.space_id())? {
            return Err(candidate_graph_rejected(format!(
                "Space {} already has durable Initialize Operation {}; cannot import {}",
                operation.space_id(),
                durable.id(),
                operation.id()
            )));
        }
    }
    Ok(new)
}

fn published_by_space(batch: &WriteBatch) -> BTreeMap<SpaceId, OperationId> {
    batch
        .mutations()
        .iter()
        .filter_map(|mutation| match mutation {
            StoreMutation::OperationHeads(cas) => {
                Some((cas.space_id().clone(), cas.new_operation_id().clone()))
            }
            _ => None,
        })
        .collect()
}

fn durable_operation_heads<'s>(
    reader: &dyn ScmReader,
    spaces: impl Iterator<Item = &'s SpaceId>,
) -> Result<BTreeMap<SpaceId, Vec<OperationId>>> {
    let mut durable = BTreeMap::new();
    for space in spaces.collect::<BTreeSet<_>>() {
        let heads = reader.operation_heads(space)?;
        if !heads.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(StoreError::Corruption {
                message: format!(
                    "durable Operation heads for {space} are not strictly sorted and unique"
                ),
            });
        }
        durable.insert(space.clone(), heads);
    }
    Ok(durable)
}

fn object_kind(object: &CanonicalObject) -> &'static str {
    match object {
        CanonicalObject::ChunkRaw(_) => "Chunk",
        CanonicalObject::FileManifest(_) => "FileManifest",
        CanonicalObject::Tree(_) => "Tree",
        CanonicalObject::Symlink(_) => "Symlink",
        CanonicalObject::Tombstone(_) => "Tombstone",
        CanonicalObject::Step(_) => "Step",
        CanonicalObject::RepositoryView(_) => "RepositoryView",
        CanonicalObject::Conflict(_) => "Conflict",
        CanonicalObject::Product(_) => "Product",
    }
}

fn entity_kind(record: &EntityRecord) -> &'static str {
    match record {
        EntityRecord::Space(_) => "Space",
        EntityRecord::Layer(_) => "Layer",
        EntityRecord::StepObservation(_) => "StepObservation",
        EntityRecord::Operation(_) => "Operation",
        EntityRecord::Worktree(_) => "Worktree",
        EntityRecord::Marker(_) => "Marker",
        EntityRecord::Release(_) => "Release",
        EntityRecord::ReleasePublication(_) => "ReleasePublication",
    }
}
