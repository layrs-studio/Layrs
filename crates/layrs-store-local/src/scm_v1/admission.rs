//! Composite admission view over durable state and one immutable WriteBatch.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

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
mod objects;
mod products;
mod publication;
mod resolver;
mod worktree_parents;

pub(super) use budgets::MAX_BATCH_OBJECTS;
pub use budgets::preflight_batch_budgets;
#[cfg(any(test, feature = "test-support"))]
pub use files::existence_proofs_on_this_thread;

use ancestry::{NewBelow, ObservationWalk};
use budgets::*;
use complete::*;
use errors::*;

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
    step_dag: StepDag,
    step_ranks: BTreeMap<StepId, usize>,
    operation_dag: OperationDag,
    durable_operation_dag: OperationDag,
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
    ancestor_sets: Mutex<BTreeMap<StepId, BTreeSet<StepId>>>,
    operation_step_closures: Mutex<BTreeMap<OperationId, BTreeSet<StepId>>>,
    ancestor_queries: AtomicUsize,
    ancestor_relations: AtomicUsize,
    admission_visits: AtomicUsize,
    admission_edge_visits: AtomicUsize,
    failure: Mutex<Option<StoreError>>,
    /// The Store this resolver reads (identity and root), for process
    /// memos of checks that only grow true; `None` disables them.
    memo_scope: Option<String>,
    /// Reads no history.
    bounded: bool,
    /// The batch's Steps that are not durable yet (bounded mode).
    new_steps: BTreeMap<StepId, Step>,
    /// Their position in a topological order, parents first (bounded mode).
    new_step_ranks: HashMap<StepId, usize>,
    /// The durable publication frontier, walked on demand (bounded mode).
    lazy_frontier: Option<bounded::LazyFrontier>,
    /// Per observed Operation, the Steps reached from its resulting heads
    /// and those still to walk (bounded mode).
    observation_walks: Mutex<HashMap<RepositoryViewId, ObservationWalk>>,
    /// Per resulting View, the new Steps its new heads reach (bounded mode).
    new_observation_walks: Mutex<HashMap<RepositoryViewId, std::sync::Arc<HashSet<StepId>>>>,
    /// Per new Step asked about, the new Steps below it and the durable Steps
    /// they rest on (bounded mode).
    new_below: Mutex<HashMap<StepId, std::sync::Arc<NewBelow>>>,
}

/// The memo scope of the Store `store_id` at `root` (`with_memo_scope`).
pub(crate) fn memo_scope_of(store_id: &StoreId, root: &std::path::Path) -> String {
    format!(
        "{store_id}
{}",
        root.display()
    )
}

impl<'a> CompositeAdmissionResolver<'a> {
    /// The complete resolver: the whole reachable Step and Operation history
    /// is loaded and checked again (bounded by `MAX_GRAPH_NODES`).
    pub fn new(reader: &'a dyn ScmReader, batch: &'a WriteBatch) -> Result<Self> {
        Self::with_mode(reader, batch, false)
    }

    /// The resolver writes use: it reads no history, only what the batch
    /// carries and the durable records it names (`bounded.rs`), so a write
    /// costs the same however long the history is, with no bound on it. The
    /// complete resolver stays where history must be read: beside an unreadable
    /// pack.
    pub fn bounded(reader: &'a dyn ScmReader, batch: &'a WriteBatch) -> Result<Self> {
        let bounded = reader.durable_admission_proves_closure()?;
        let result = Self::with_mode(reader, batch, bounded).map(|resolver| Self {
            trusts_bases: true,
            ..resolver
        });
        // Debug builds: a batch the bounded resolver refuses to build, the
        // complete resolver refuses too.
        #[cfg(debug_assertions)]
        if let (true, Err(error)) = (bounded, &result) {
            if let Ok(complete) = Self::with_mode(reader, batch, false) {
                #[cfg(any(test, feature = "test-support"))]
                let proofs = files::EXISTENCE_PROOFS.with(|count| count.get());
                let expected = complete.validate_batch_in_mode();
                #[cfg(any(test, feature = "test-support"))]
                files::EXISTENCE_PROOFS.with(|count| count.set(proofs));
                assert!(
                    expected.is_err()
                        || matches!(error, StoreError::AdmissionBudgetExceeded { .. }),
                    "bounded admission refused a batch the complete resolver accepts: {error:?}"
                );
            }
        }
        result
    }

    fn with_mode(reader: &'a dyn ScmReader, batch: &'a WriteBatch, bounded: bool) -> Result<Self> {
        preflight_batch_budgets(batch)?;
        let objects = batch
            .canonical_objects()
            .iter()
            .map(|object| (object.object_id(), object))
            .collect();
        let entities = batch
            .entity_records()
            .iter()
            .map(|record| ((entity_kind(record), record.id_str().to_owned()), record))
            .collect();
        let mut admissions = HashMap::<&SpaceId, HashSet<&StoreObjectId>>::new();
        for admission in batch.admissions() {
            admissions
                .entry(admission.space_id())
                .or_default()
                .insert(admission.object_id());
        }
        let mut manifests_by_file = HashMap::<FileId, BTreeSet<FileManifestId>>::new();
        for object in batch.canonical_objects() {
            if let CanonicalObject::FileManifest(manifest) = object {
                manifests_by_file
                    .entry(manifest.file_id().clone())
                    .or_default()
                    .insert(manifest.id().clone());
            }
        }
        let steps = if bounded {
            BTreeMap::new()
        } else {
            load_step_closure(reader, batch)?
        };
        let (new_steps, new_step_ranks) = if bounded {
            bounded::new_batch_steps(reader, batch)?
        } else {
            (BTreeMap::new(), HashMap::new())
        };
        let batch_operations: BTreeMap<_, _> = batch
            .entity_records()
            .iter()
            .filter_map(|record| match record {
                EntityRecord::Operation(value) => Some((value.id().clone(), value.clone())),
                _ => None,
            })
            .collect();
        let mut new_operations = BTreeMap::new();
        for (id, operation) in &batch_operations {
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
                    new_operations.insert(id.clone(), operation.clone());
                }
            }
        }
        for operation in new_operations
            .values()
            .filter(|operation| operation.kind() == OperationKind::Initialize)
        {
            if let Some(durable) = reader.initializer_in_space(operation.space_id())? {
                if durable.id() != operation.id() {
                    return Err(candidate_graph_rejected(format!(
                        "Space {} already has durable Initialize Operation {}; cannot import {}",
                        operation.space_id(),
                        durable.id(),
                        operation.id()
                    )));
                }
            }
        }
        let published_by_space: BTreeMap<_, _> = batch
            .mutations()
            .iter()
            .filter_map(|mutation| match mutation {
                StoreMutation::OperationHeads(cas) => {
                    Some((cas.space_id().clone(), cas.new_operation_id().clone()))
                }
                _ => None,
            })
            .collect();
        let mut durable_operation_heads = BTreeMap::new();
        let relevant_spaces: BTreeSet<_> = new_operations
            .values()
            .map(|operation| operation.space_id().clone())
            .chain(published_by_space.keys().cloned())
            .collect();
        for space_id in relevant_spaces {
            let heads = reader.operation_heads(&space_id)?;
            if !is_strictly_sorted(&heads) {
                return Err(StoreError::Corruption {
                    message: format!(
                        "durable Operation heads for {} are not strictly sorted and unique",
                        space_id
                    ),
                });
            }
            durable_operation_heads.insert(space_id, heads);
        }
        let (operations, durable_operations) = if bounded {
            bounded::validate_new_operations(reader, &new_operations)?;
            (BTreeMap::new(), BTreeMap::new())
        } else {
            (
                load_operation_closure(reader, batch, &durable_operation_heads)?,
                load_durable_frontier_closure(reader, &durable_operation_heads)?,
            )
        };
        let step_dag = StepDag::from_steps(steps.values()).map_err(graph_corruption)?;
        let step_ranks = step_dag
            .topological()
            .map_err(graph_corruption)?
            .into_iter()
            .enumerate()
            .map(|(rank, id)| (id, rank))
            .collect();
        let durable_operation_dag = build_operation_dag(&durable_operations)?;
        // Global history validation includes every loaded durable ancestor and
        // every new Operation, published or passive. It checks only immutable
        // DAG structure: publication-frontier semantics are validated below
        // against the strictly head-rooted durable DAG. The two graphs must
        // never be conflated, because disconnected historical imports are not
        // current heads and passive children may legitimately follow the
        // Operation published by this same batch.
        if !bounded {
            validate_global_operation_history(&operations)?;
        }
        let operation_dag = durable_operation_dag.clone();
        let lazy_frontier =
            bounded.then(|| bounded::LazyFrontier::new(durable_operation_heads.clone()));
        Ok(Self {
            reader,
            chunk_source: None,
            batch,
            trusts_bases: false,
            objects,
            entities,
            admissions,
            manifests_by_file,
            step_dag,
            step_ranks,
            operation_dag,
            durable_operation_dag,
            durable_operation_heads,
            new_operations,
            published_by_space,
            object_cache: Mutex::new(HashMap::new()),
            admitted_cache: Mutex::new(HashMap::new()),
            closed_admissions: Mutex::new(HashMap::new()),
            file_manifest_cache: Mutex::new(HashMap::new()),
            durably_closed_files: Mutex::new(HashMap::new()),
            charged_files: Mutex::new(HashMap::new()),
            verified_files: Mutex::new(HashMap::new()),
            ancestor_cache: Mutex::new(BTreeMap::new()),
            ancestor_sets: Mutex::new(BTreeMap::new()),
            operation_step_closures: Mutex::new(BTreeMap::new()),
            ancestor_queries: AtomicUsize::new(0),
            ancestor_relations: AtomicUsize::new(0),
            admission_visits: AtomicUsize::new(0),
            admission_edge_visits: AtomicUsize::new(0),
            failure: Mutex::new(None),
            memo_scope: None,
            bounded,
            new_steps,
            new_step_ranks,
            lazy_frontier,
            observation_walks: Mutex::new(HashMap::new()),
            new_observation_walks: Mutex::new(HashMap::new()),
            new_below: Mutex::new(HashMap::new()),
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

    pub fn step_dag(&self) -> &StepDag {
        debug_assert!(!self.bounded, "a bounded resolver has no Step DAG");
        &self.step_dag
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

    /// Durable Operation DAG reachable exclusively from current heads.
    pub fn operation_dag(&self) -> &OperationDag {
        debug_assert!(!self.bounded, "a bounded resolver has no Operation DAG");
        &self.operation_dag
    }

    /// Validates all contextual references without writing or opening a
    /// transaction. Backend failures take precedence over an induced false
    /// result from the infallible Core resolver adapter.
    pub fn validate_batch(&self) -> Result<()> {
        let result = self.validate_batch_in_mode();
        // Debug builds check every bounded verdict against the complete
        // resolver, where history is small enough for it.
        #[cfg(debug_assertions)]
        if self.bounded {
            match Self::with_mode(self.reader, self.batch, false) {
                Ok(complete) => {
                    // Independent: no process memo the bounded run filled.
                    let complete = Self {
                        chunk_source: self.chunk_source,
                        memo_scope: None,
                        ..complete
                    };
                    // The oracle's own work is not counted (tests count
                    // proofs).
                    #[cfg(any(test, feature = "test-support"))]
                    let proofs = files::EXISTENCE_PROOFS.with(|count| count.get());
                    let expected = complete.validate_batch_in_mode();
                    #[cfg(any(test, feature = "test-support"))]
                    files::EXISTENCE_PROOFS.with(|count| count.set(proofs));
                    // The complete resolver's budgets on history it walks give
                    // no verdict.
                    if !matches!(expected, Err(StoreError::AdmissionBudgetExceeded { .. })) {
                        assert_eq!(
                            expected.is_ok(),
                            result.is_ok(),
                            "bounded admission disagrees with the complete resolver: bounded {result:?}, complete {expected:?}"
                        );
                    }
                }
                // History beyond the complete resolver's bounds, or durable
                // history it cannot load (damage bounded admission trusts by
                // design): no verdict.
                Err(
                    StoreError::AdmissionBudgetExceeded { .. }
                    | StoreError::Corruption { .. }
                    | StoreError::NotFound { .. },
                ) => {}
                Err(error) => assert!(
                    result.is_err(),
                    "bounded admission accepts a batch the complete resolver refuses: {error:?}"
                ),
            }
        }
        result
    }

    fn validate_batch_in_mode(&self) -> Result<()> {
        self.prefetch_tree_files()?;
        let objects_span = crate::perf::span("validate.objects");
        for object in self.batch.canonical_objects() {
            if let CanonicalObject::Product(value) = object {
                value.validate_native_subset()?;
            }
            let validation = match object {
                CanonicalObject::FileManifest(value) => {
                    let _span = crate::perf::span("validate.object.manifest");
                    validate_file_manifest_admission(value, self)
                }
                CanonicalObject::Tree(value) => {
                    let _span = crate::perf::span("validate.object.tree");
                    validate_tree_admission(value, self)
                }
                // A durable Step carried again (a receive re-sends its graph):
                // its Tree, parents and acyclicity were proven when it was
                // admitted, and `ensure_immutables` proves the bytes equal.
                CanonicalObject::Step(value)
                    if self.bounded && !self.new_steps.contains_key(value.id()) =>
                {
                    Ok(())
                }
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
                CanonicalObject::ChunkRaw(_)
                | CanonicalObject::Symlink(_)
                | CanonicalObject::Tombstone(_)
                | CanonicalObject::Conflict(_)
                | CanonicalObject::Product(_) => Ok(()),
            };
            self.finish_validation(validation, object_kind(object), object.object_id().as_str())?;
        }
        drop(objects_span);

        let entities_span = crate::perf::span("validate.entities");
        for record in self.batch.entity_records() {
            let validation = match record {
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
            };
            self.finish_validation(validation, entity_kind(record), record.id_str())?;
        }
        drop(entities_span);

        {
            let _span = crate::perf::span("validate.frontiers_weave");
            {
                let _span = crate::perf::span("validate.frontiers");
                self.validate_operation_frontiers()?;
            }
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
