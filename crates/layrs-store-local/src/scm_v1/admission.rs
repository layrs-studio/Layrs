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

// One initial capture of an N-file tree carries ~2N objects (manifest + chunk
// per file) plus Trees; 262,144 admits the 100k-entry checkout bound.
pub(super) const MAX_BATCH_OBJECTS: usize = 262_144;
const MAX_BATCH_ENTITIES: usize = 16_384;
// One admission per new object (spooled chunks included): same bound.
const MAX_BATCH_ADMISSIONS: usize = MAX_BATCH_OBJECTS;
const MAX_BATCH_MUTATIONS: usize = 4_096;
const MAX_GRAPH_NODES: usize = 16_384;
const MAX_GRAPH_EDGES: usize = 16_384;
// Object references scale with file paths/chunks, independently from history
// parent edges. Keep this bounded by the existing closure traversal budget.
const MAX_OBJECT_DEPENDENCIES: usize = 262_144;
const MAX_ANCESTOR_QUERIES: usize = 4_096;
const MAX_ANCESTOR_RELATIONS: usize = 1_000_000;
// New objects only: durably admitted dependencies end the walk. Sized for an
// initial capture at MAX_BATCH_OBJECTS (each object visited once, file and
// chunk references counted as edges).
const MAX_ADMISSION_VISITS: usize = 524_288;
const MAX_ADMISSION_EDGE_VISITS: usize = 1_048_576;
/// Files of one Tree asked for by id rather than by reading its base Tree.
const FILES_WORTH_A_BASE: usize = 16;
/// What a Tree and its base hold under one name: Files, and folders (the
/// Tree's, the base's).
type SharedWithBase<'a> = (Vec<&'a FileId>, Vec<(TreeId, TreeId)>);
#[path = "product_admission.rs"]
mod products;

/// Read-through resolver whose overlay is the entire batch, independent of
/// serialization order. Candidate forward references are therefore visible.
type PreparedChunkSource<'a> = dyn Fn(&ChunkId) -> Result<Option<layrs_core::scm::Chunk>> + 'a;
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
    /// Files proven closed in a Space by a durably admitted manifest, from
    /// the admission bitmaps (council s13 Q2), and those whose closure a
    /// finished walk already charged.
    /// Per Space, answered without cloning a key (council s21: a Tree of
    /// 10,000 Files asks 10,000 times).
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
    /// Reads no history (`bounded`, council s23).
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
    /// Per resulting View, the new Steps its new heads reach (bounded mode;
    /// council s23 review r3).
    new_observation_walks: Mutex<HashMap<RepositoryViewId, std::sync::Arc<HashSet<StepId>>>>,
    /// Per new Step asked about, the new Steps below it and the durable
    /// Steps they rest on (bounded mode; council s23 review r3).
    new_below: Mutex<HashMap<StepId, std::sync::Arc<NewBelow>>>,
}

/// The new Steps below a new Step, and the durable Steps they rest on.
type NewBelow = (HashSet<StepId>, Vec<StepId>);

/// The memo scope of the Store `store_id` at `root` (`with_memo_scope`).
/// The Steps one Operation's observations reached from its resulting
/// heads, and those still to walk.
type ObservationWalk = (HashSet<StepId>, Vec<StepId>);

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

    /// The resolver writes use (council s23): it reads no history, only what
    /// the batch carries and the durable records it names (`bounded.rs`), so
    /// a write costs the same however long the history is, with no bound on
    /// it. The complete resolver stays where history must be read: beside an
    /// unreadable pack (council s18: every historical Step is read) and for
    /// a batch carrying a Weave Product (merge bases need the Step DAG).
    pub fn bounded(reader: &'a dyn ScmReader, batch: &'a WriteBatch) -> Result<Self> {
        // A Product carried or admitted by id (council s23 review r1): its
        // context needs the Step DAG.
        let products = batch
            .canonical_objects()
            .iter()
            .any(|object| matches!(object, CanonicalObject::Product(_)))
            || batch
                .admissions()
                .iter()
                .any(|admission| matches!(admission.object_id(), StoreObjectId::Product(_)));
        let bounded = !products && reader.durable_admission_proves_closure()?;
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
                let proofs = EXISTENCE_PROOFS.with(|count| count.get());
                let expected = complete.validate_batch_in_mode();
                #[cfg(any(test, feature = "test-support"))]
                EXISTENCE_PROOFS.with(|count| count.set(proofs));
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
        // resolver, where history is small enough for it (council s23).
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
                    let proofs = EXISTENCE_PROOFS.with(|count| count.get());
                    let expected = complete.validate_batch_in_mode();
                    #[cfg(any(test, feature = "test-support"))]
                    EXISTENCE_PROOFS.with(|count| count.set(proofs));
                    // The complete resolver's budgets on history it walks
                    // give no verdict (council s23 review r2).
                    if !matches!(expected, Err(StoreError::AdmissionBudgetExceeded { .. })) {
                        assert_eq!(
                            expected.is_ok(),
                            result.is_ok(),
                            "bounded admission disagrees with the complete resolver: bounded {result:?}, complete {expected:?}"
                        );
                    }
                }
                // History beyond the complete resolver's bounds, history
                // its graph replay rejects (the integration order of
                // `OperationDag::from_history`, a known defect), or durable
                // history it cannot load (damage bounded admission trusts
                // by design; council s23 review r3): no verdict.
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
                // admitted, and `ensure_immutables` proves the bytes equal
                // (council s23 review r1: asking its ancestry walked all
                // history for each one).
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

    /// Whether `file_id` was proven closed in `space` from the bitmaps
    /// (council s13 Q2) and has no manifest in this batch.
    pub(super) fn durably_closed(&self, file_id: &FileId, space: &SpaceId) -> bool {
        !self.manifests_by_file.contains_key(file_id)
            && self.durably_closed_files.lock().is_ok_and(|proven| {
                proven
                    .get(space)
                    .is_some_and(|files| files.contains(file_id))
            })
    }

    /// Answers, in bulk, the per-File metadata questions that validating the
    /// batch's Trees asks one File at a time: presence (Tree validation) and
    /// the admission closure. Only Files without a manifest in this batch
    /// are prefetched, and only sound answers are cached. A File a durably
    /// admitted manifest closes (from the bitmaps, council s13 Q2) needs no
    /// manifest id; the others take the exact path, whose decisions are the
    /// per-File path's.
    fn prefetch_tree_files(&self) -> Result<()> {
        let _span = crate::perf::span("validate.prefetch_tree_files");
        let mut files: Vec<&FileId> = Vec::new();
        for object in self.batch.canonical_objects() {
            if let CanonicalObject::Tree(tree) = object {
                for entry in tree.entries() {
                    if let Some(file) = entry.target().file_id() {
                        if !self.manifests_by_file.contains_key(file) {
                            files.push(file);
                        }
                    }
                }
            }
        }
        if files.is_empty() {
            return Ok(());
        }
        // Sorted and unique, as a set would give, without its inserts.
        files.sort_unstable();
        files.dedup();
        let spaces: BTreeSet<&SpaceId> = self
            .batch
            .admissions()
            .iter()
            .map(|a| a.space_id())
            .collect();
        // A batch that admits manifests it does not carry charges their
        // closures as manifests: its Files take the exact path, so each
        // manifest is charged once (council s14 r1). A carried manifest's
        // File is not among `files` (its closure is the manifest's), so a
        // step admitting the manifests of its new content keeps the proof
        // by existence.
        let admits_manifests = self.batch.admissions().iter().any(|admission| {
            matches!(admission.object_id(), StoreObjectId::FileManifest(_))
                && self.overlay_object(admission.object_id()).is_none()
        });
        // Beside an unreadable pack, a durable admission does not prove a
        // manifest's chunks readable: every File takes the per-File path,
        // which checks them (council s18 r1).
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        let bases: Vec<(&SpaceId, HashSet<&FileId>)> = spaces
            .into_iter()
            .map(|space| {
                let proven = if self.trusts_bases && durable_proves && !admits_manifests {
                    self.files_of_durable_bases(space)
                } else {
                    HashSet::new()
                };
                (space, proven)
            })
            .collect();
        let asked: Vec<&FileId> = files
            .iter()
            .copied()
            .filter(|file| !bases.iter().any(|(_, proven)| proven.contains(file)))
            .collect();
        let present = self.reader.files_present_metadata(&asked)?;
        if let Ok(mut cache) = self.verified_files.lock() {
            let proven = bases.iter().flat_map(|(_, proven)| proven.iter().copied());
            cache.extend(proven.cloned().chain(present).map(|file| (file, true)));
        }
        if !durable_proves {
            return Ok(());
        }
        for (space, proven) in bases {
            // Files a durably admitted manifest closes need no manifest id
            // (council s13 Q2); the others take the exact path.
            if admits_manifests {
                self.prefetch_admitted_manifests(&files, space)?;
                continue;
            }
            let asked: Vec<&FileId> = files
                .iter()
                .copied()
                .filter(|file| !proven.contains(file))
                .collect();
            let closed = self.reader.files_durably_closed_metadata(&asked, space)?;
            #[cfg(any(test, feature = "test-support"))]
            EXISTENCE_PROOFS.with(|count| count.set(count.get() + proven.len() + closed.len()));
            let remaining: Vec<&FileId> = asked
                .into_iter()
                .filter(|file| !closed.contains(*file))
                .collect();
            if let Ok(mut files) = self.durably_closed_files.lock() {
                files
                    .entry(space.clone())
                    .or_default()
                    .extend(proven.into_iter().cloned().chain(closed));
            }
            self.prefetch_admitted_manifests(&remaining, space)?;
        }
        Ok(())
    }

    /// The Files without a manifest in this batch that its Trees share with
    /// a Tree durably admitted to `space`, at the same path below a parent
    /// of the batch's Step. That admission proved each present and closed in
    /// `space`, and nothing withdraws it (the induction `validate_admission`
    /// ends its walk on), so validation asks only for the Files a Step
    /// changed, not for its whole folders. A base that cannot be read proves
    /// nothing.
    fn files_of_durable_bases(&self, space: &SpaceId) -> HashSet<&'a FileId> {
        let _span = crate::perf::span("validate.durable_bases");
        let tree_of = |id: &TreeId| match self.objects.get(&StoreObjectId::Tree(id.clone())) {
            Some(&CanonicalObject::Tree(tree)) => Some(tree),
            _ => None,
        };
        let mut proven = HashSet::new();
        for object in self.batch.canonical_objects() {
            let CanonicalObject::Step(step) = object else {
                continue;
            };
            for parent in step.parent_step_ids() {
                let parent = StoreObjectId::Step(parent.clone());
                if self.overlay_object(&parent).is_some() {
                    continue;
                }
                let Ok(Some(CanonicalObject::Step(parent))) = self.object(&parent) else {
                    continue;
                };
                // Each Tree of the batch is compared once per parent, those of
                // one depth together.
                let mut compared = HashSet::new();
                let mut pending =
                    vec![(step.root_tree_id().clone(), parent.root_tree_id().clone())];
                while !pending.is_empty() {
                    let mut asked = Vec::new();
                    for (id, base) in std::mem::take(&mut pending) {
                        let Some(tree) = tree_of(&id).filter(|_| id != base) else {
                            continue;
                        };
                        // Asking for a few Files costs less than reading a base.
                        let (mut unproven, mut folders) = (0, false);
                        for entry in tree.entries() {
                            let target = entry.target();
                            unproven +=
                                usize::from(target.file_id().is_some_and(|f| !proven.contains(f)));
                            folders |= target.tree_id().is_some_and(|id| tree_of(id).is_some());
                        }
                        if unproven <= FILES_WORTH_A_BASE && !folders {
                            continue;
                        }
                        let admitted = StoreObjectId::Tree(base.clone());
                        if compared.insert(id)
                            && matches!(
                                self.reader.object_admitted_metadata(&admitted, space),
                                Ok(true)
                            )
                        {
                            asked.push((tree, base));
                        }
                    }
                    for (files, folders) in self.shared_with_bases(&asked) {
                        proven.extend(files);
                        pending.extend(folders);
                    }
                }
            }
        }
        proven
    }

    /// For each Tree and its base, read from the Store: the Files both hold
    /// under one name (without those with a manifest in this batch), and the
    /// folders both have there. On a few threads: reading a base is mostly
    /// hashing and decoding it.
    fn shared_with_bases(
        &self,
        asked: &[(&'a layrs_core::scm::Tree, TreeId)],
    ) -> Vec<SharedWithBase<'a>> {
        let (reader, carried) = (self.reader, &self.manifests_by_file);
        let compare = |(tree, base): &(&'a layrs_core::scm::Tree, TreeId)| {
            let base = reader.get_tree(base).ok().flatten()?;
            let (mut files, mut folders) = (Vec::new(), Vec::new());
            for entry in tree.entries() {
                let target = entry.target();
                let Some(old) = base.entry_named(entry.name().as_str()) else {
                    continue;
                };
                if let Some(file) = target.file_id() {
                    if old.target().file_id() == Some(file) && !carried.contains_key(file) {
                        files.push(file);
                    }
                } else if let (Some(id), Some(old)) = (target.tree_id(), old.target().tree_id()) {
                    folders.push((id.clone(), old.clone()));
                }
            }
            Some((files, folders))
        };
        let threads = crate::parallelism().clamp(1, 8).min(asked.len());
        if threads <= 1 {
            return asked.iter().filter_map(compare).collect();
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = asked
                .chunks(asked.len().div_ceil(threads))
                .map(|part| {
                    scope.spawn(move || part.iter().filter_map(compare).collect::<Vec<_>>())
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|handle| handle.join().unwrap_or_default())
                .collect()
        })
    }

    /// Caches, in one batched metadata query, the durably admitted manifest
    /// of each File without a manifest in this batch (the choice
    /// `admissible_manifest_for_file` makes for such a File). Files left out
    /// keep the per-File path.
    pub(super) fn prefetch_admitted_manifests(
        &self,
        files: &[&FileId],
        space: &SpaceId,
    ) -> Result<()> {
        // Beside an unreadable pack an admitted manifest's chunks may be
        // lost: every caller (Tree Files, Weave closure) takes the per-File
        // path, which checks them (council s18 r3).
        if !self.reader.durable_admission_proves_closure()? {
            return Ok(());
        }
        let unknown: Vec<&FileId> = {
            let cache = self.file_manifest_cache.lock().ok();
            let known = cache.as_ref().and_then(|cache| cache.get(space));
            files
                .iter()
                .copied()
                .filter(|file| !self.manifests_by_file.contains_key(*file))
                .filter(|file| known.is_none_or(|known| !known.contains_key(*file)))
                .collect()
        };
        if unknown.is_empty() {
            return Ok(());
        }
        let admitted = self.reader.admitted_manifests_metadata(&unknown, space)?;
        if let Ok(mut cache) = self.file_manifest_cache.lock() {
            cache.entry(space.clone()).or_default().extend(
                admitted
                    .into_iter()
                    .map(|(file, manifest)| (file, Some(manifest))),
            );
        }
        Ok(())
    }

    /// Validates only explicitly published Operations against the complete
    /// durable Space frontier. New Operations without a heads CAS are passive
    /// historical imports: they are in `operation_dag`, but never in this
    /// frontier candidate.
    fn validate_operation_frontiers(&self) -> Result<()> {
        for (space_id, operation_id) in &self.published_by_space {
            let cas = self
                .batch
                .mutations()
                .iter()
                .find_map(|mutation| match mutation {
                    StoreMutation::OperationHeads(cas) if cas.space_id() == space_id => Some(cas),
                    _ => None,
                })
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("published Operation index lost heads CAS for {space_id}"),
                })?;
            let operation = self
                .new_operations
                .get(operation_id)
                .ok_or_else(|| StoreError::InvalidOperationHeadsTransition {
                    operation_id: operation_id.clone(),
                    reason: "published Operation is already durable; a publication must introduce a new immutable Operation".into(),
                })?;
            let durable_heads = self
                .durable_operation_heads
                .get(space_id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if cas.expected_head_ids() != durable_heads {
                return Err(invalid_operation_frontier(
                    operation,
                    "expected heads must equal the complete durable Space head set",
                ));
            }

            self.validate_worktree_parent(operation, cas)?;

            let heads = match &self.lazy_frontier {
                Some(frontier) => frontier
                    .publish(self.reader, operation, durable_heads)?
                    .map_err(|reason| invalid_operation_frontier(operation, reason))?,
                None => {
                    let mut candidate = self.durable_operation_dag.clone();
                    let insertion = if operation.kind()
                        == layrs_core::scm::OperationKind::IntegrateOperations
                    {
                        candidate.insert_integration(operation, durable_heads)
                    } else {
                        candidate.insert_batch([operation])
                    };
                    insertion.map_err(|error| {
                        invalid_operation_frontier(operation, error.to_string())
                    })?;
                    candidate.heads_in_space(space_id)
                }
            };
            if heads != cas.new_head_ids() {
                return Err(invalid_operation_frontier(
                    operation,
                    "new heads do not equal the complete candidate Space frontier",
                ));
            }
        }
        Ok(())
    }

    fn validate_mutation(&self, mutation: &StoreMutation) -> Result<()> {
        match mutation {
            StoreMutation::RepositoryView(cas) => {
                if !self.repository_view_in_space_result(cas.new_view_id(), cas.space_id())? {
                    return Err(mutation_rejected("RepositoryViewCas", cas.new_view_id()));
                }
                if let Some(expected) = cas.expected_view_id() {
                    if !self.repository_view_in_space_result(expected, cas.space_id())? {
                        return Err(mutation_rejected("RepositoryViewCas", expected));
                    }
                }
            }
            StoreMutation::OperationHeads(cas) => {
                for operation in cas
                    .expected_head_ids()
                    .iter()
                    .chain(std::iter::once(cas.new_operation_id()))
                    .chain(cas.new_head_ids())
                {
                    if !self.operation_in_space_result(operation, cas.space_id())? {
                        return Err(mutation_rejected("OperationHeadsCas", operation));
                    }
                }
            }
            StoreMutation::WorktreeActiveOperation(cas) => {
                // Mutable Worktree state is anchored in the durable row. A
                // same-batch immutable Worktree record cannot manufacture a
                // mutable CAS target or redefine its Space.
                let Some(worktree) = self.reader.get_worktree(cas.worktree_id())? else {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.worktree_id(),
                    ));
                };
                let Some(published) = self.published_by_space.get(worktree.space_id()) else {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.new_operation_id(),
                    ));
                };
                if published != cas.new_operation_id() {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.new_operation_id(),
                    ));
                }
                let durable_active = self.reader.worktree_active_operation(cas.worktree_id())?;
                if durable_active.as_ref() != Some(cas.expected_operation_id()) {
                    return Err(mutation_rejected(
                        "WorktreeActiveOperationCas",
                        cas.expected_operation_id(),
                    ));
                }
                for operation in [cas.expected_operation_id(), published] {
                    if !self.operation_in_space_result(operation, worktree.space_id())? {
                        return Err(mutation_rejected("WorktreeActiveOperationCas", operation));
                    }
                }
            }
        }
        Ok(())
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

    fn overlay_object(&self, id: &StoreObjectId) -> Option<&CanonicalObject> {
        self.objects.get(id).copied()
    }

    /// `object`, without copying one the batch carries.
    fn borrowed_object(&self, id: &StoreObjectId) -> Result<Option<Cow<'_, CanonicalObject>>> {
        match self.overlay_object(id) {
            Some(object) => Ok(Some(Cow::Borrowed(object))),
            None => Ok(self.object(id)?.map(Cow::Owned)),
        }
    }

    fn admitted_by_batch(&self, object: &StoreObjectId, space: &SpaceId) -> bool {
        self.admissions
            .get(space)
            .is_some_and(|admitted| admitted.contains(object))
    }

    fn overlay_entity(&self, kind: &'static str, id: &str) -> Option<&EntityRecord> {
        self.entities.get(&(kind, id.to_owned())).copied()
    }

    fn view(&self, id: &RepositoryViewId) -> Result<Option<RepositoryView>> {
        match self.object(&StoreObjectId::RepositoryView(id.clone()))? {
            Some(CanonicalObject::RepositoryView(value)) => Ok(Some(value)),
            Some(_) => Err(StoreError::Corruption {
                message: format!("RepositoryView {id} resolved as another object kind"),
            }),
            None => Ok(None),
        }
    }

    fn object(&self, id: &StoreObjectId) -> Result<Option<CanonicalObject>> {
        if let Some(value) = self.overlay_object(id) {
            return Ok(Some(value.clone()));
        }
        if let (StoreObjectId::ChunkRaw(id), Some(source)) = (id, self.chunk_source) {
            if let Some(chunk) = source(id)? {
                if chunk.id() != id {
                    return Err(StoreError::Corruption {
                        message: "prepared chunk identity mismatch".into(),
                    });
                }
                return Ok(Some(CanonicalObject::ChunkRaw(chunk)));
            }
        }
        if let Some(value) = self
            .object_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(id).cloned())
        {
            return Ok(value);
        }
        let value = match id {
            StoreObjectId::ChunkRaw(id) => self
                .reader
                .get_chunk(id)
                .map(|value| value.map(CanonicalObject::ChunkRaw)),
            StoreObjectId::FileManifest(id) => self
                .reader
                .get_file_manifest(id)
                .map(|value| value.map(CanonicalObject::FileManifest)),
            StoreObjectId::Tree(id) => self
                .reader
                .get_tree(id)
                .map(|value| value.map(CanonicalObject::Tree)),
            StoreObjectId::Symlink(id) => self
                .reader
                .get_symlink(id)
                .map(|value| value.map(CanonicalObject::Symlink)),
            StoreObjectId::Tombstone(id) => self
                .reader
                .get_tombstone(id)
                .map(|value| value.map(CanonicalObject::Tombstone)),
            StoreObjectId::Step(id) => self
                .reader
                .get_step(id)
                .map(|value| value.map(CanonicalObject::Step)),
            StoreObjectId::RepositoryView(id) => self
                .reader
                .get_repository_view(id)
                .map(|value| value.map(CanonicalObject::RepositoryView)),
            StoreObjectId::Conflict(id) => self
                .reader
                .get_conflict(id)
                .map(|value| value.map(CanonicalObject::Conflict)),
            StoreObjectId::Product(id) => self
                .reader
                .get_product(id)
                .map(|value| value.map(CanonicalObject::Product)),
        }?;
        // Content must be released between chunks during streaming admission.
        // Cache only metadata; caching ChunkRaw would retain entire large files.
        if !matches!(id, StoreObjectId::ChunkRaw(_)) {
            if let Ok(mut cache) = self.object_cache.lock() {
                cache.insert(id.clone(), value.clone());
            }
        }
        Ok(value)
    }

    fn validate_admission(&self, space: &SpaceId, root: &StoreObjectId) -> Result<()> {
        if !self.space_exists(space) {
            if let Some(error) = self.take_failure() {
                return Err(error);
            }
            return Err(admission_rejected(root));
        }
        let mut pending = vec![root.clone()];
        let mut visited = HashSet::new();
        // Files closed from the bitmaps, charged one object visit each as
        // their manifest would have been (council s13 Q2).
        let mut visited_files: HashSet<FileId> = HashSet::new();
        // Beside an unreadable pack the induction below does not hold: a
        // durably admitted object's closure may have been in that pack, so
        // its dependencies are walked (council s18 r2).
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        while let Some(object_id) = pending.pop() {
            if self.closed_admissions.lock().is_ok_and(|closed| {
                closed
                    .get(space)
                    .is_some_and(|closed| closed.contains(&object_id))
            }) {
                continue;
            }
            if !visited.insert(object_id.clone()) {
                continue;
            }
            let visits = self.admission_visits.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("admission object visits", visits, MAX_ADMISSION_VISITS)?;
            // A durable admission row is only written by `insert_admissions`
            // after this same closure validation (including product context)
            // succeeded in its batch, and nothing deletes admissions or CAS
            // objects, so a durably admitted dependency is already closed
            // (induction). fsck re-checks edge closure (fsck/graphs.rs), not
            // the FileId->manifest->chunk closure. Decided from metadata before
            // reading the object; re-walking durable objects made batches O(repo).
            // An object carried by this batch is validated from memory below
            // (strictly more checking than skipping it as durably closed), so
            // only objects outside the batch cost a metadata query.
            // A durable Step stays closed by induction even beside an
            // unreadable pack: `load_step_closure` read every Step this
            // batch's Views reach, and their history is not this batch's to
            // prove (council s18 r3); its Trees and Files are re-walked only
            // when reached from what the batch carries.
            if (durable_proves || matches!(object_id, StoreObjectId::Step(_)))
                && &object_id != root
                && self.overlay_object(&object_id).is_none()
                && self.reader.object_admitted_metadata(&object_id, space)?
            {
                crate::perf::count("admission.durable_closed", 1);
                continue;
            }
            // A chunk has no dependencies and no context: its presence is all
            // closure needs. Installed chunks were verified against their id
            // on installation and are verified again at every read, so their
            // bytes are not re-read here (that made a capture re-read itself).
            if matches!(object_id, StoreObjectId::ChunkRaw(_)) {
                if !self.object_admitted_result(&object_id, space)? {
                    return Err(admission_rejected(&object_id));
                }
                continue;
            }
            let object = self
                .borrowed_object(&object_id)?
                .ok_or_else(|| admission_rejected(&object_id))?;
            if let CanonicalObject::Product(product) = &*object {
                self.validate_product_context(space, product)?;
            }
            if !self.object_admitted_result(&object_id, space)? {
                return Err(admission_rejected(&object_id));
            }
            let dependencies = admission_dependencies(&object);
            let edge_visits = self
                .admission_edge_visits
                .fetch_add(dependencies.len(), Ordering::Relaxed)
                .saturating_add(dependencies.len());
            require_budget(
                "admission edge visits",
                edge_visits,
                MAX_ADMISSION_EDGE_VISITS,
            )?;
            pending.extend(dependencies);
            if let CanonicalObject::Tree(tree) = &*object {
                let file_ids: Vec<_> = tree
                    .entries()
                    .iter()
                    .filter_map(|entry| entry.target().file_id())
                    .collect();
                let edge_visits = self
                    .admission_edge_visits
                    .fetch_add(file_ids.len(), Ordering::Relaxed)
                    .saturating_add(file_ids.len());
                require_budget(
                    "admission edge visits",
                    edge_visits,
                    MAX_ADMISSION_EDGE_VISITS,
                )?;
                // Each lock once per Tree, not once per File.
                let mut open = Vec::new();
                {
                    let closed_files = self.durably_closed_files.lock().ok();
                    let closed_here = closed_files.as_ref().and_then(|closed| closed.get(space));
                    let charged_files = self.charged_files.lock().ok();
                    let charged_here = charged_files
                        .as_ref()
                        .and_then(|charged| charged.get(space));
                    for file_id in file_ids {
                        let closed = !self.manifests_by_file.contains_key(file_id)
                            && closed_here.is_some_and(|closed| closed.contains(file_id));
                        if !closed {
                            open.push(file_id);
                            continue;
                        }
                        let charged = charged_here.is_some_and(|charged| charged.contains(file_id));
                        if !charged && visited_files.insert(file_id.clone()) {
                            let visits = self.admission_visits.fetch_add(1, Ordering::Relaxed) + 1;
                            require_budget(
                                "admission object visits",
                                visits,
                                MAX_ADMISSION_VISITS,
                            )?;
                            crate::perf::count("admission.durable_closed", 1);
                        }
                    }
                }
                for file_id in open {
                    let manifest = self
                        .admissible_manifest_for_file(file_id, space)?
                        .ok_or_else(|| admission_rejected(&object_id))?;
                    pending.push(StoreObjectId::FileManifest(manifest));
                }
            }
        }
        if let Ok(mut closed) = self.closed_admissions.lock() {
            closed.entry(space.clone()).or_default().extend(visited);
        }
        if let Ok(mut charged) = self.charged_files.lock() {
            charged
                .entry(space.clone())
                .or_default()
                .extend(visited_files);
        }
        Ok(())
    }

    /// A FileId in an admitted Tree is existentially closed by the
    /// lexicographically smallest verified manifest that is itself admitted to
    /// the same Space and whose complete chunk list is admitted there.
    fn admissible_manifest_for_file(
        &self,
        file_id: &FileId,
        space: &SpaceId,
    ) -> Result<Option<FileManifestId>> {
        if let Some(cached) = self
            .file_manifest_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(space)?.get(file_id).cloned())
        {
            return Ok(cached);
        }
        let mut candidates = self
            .manifests_by_file
            .get(file_id)
            .cloned()
            .unwrap_or_default();
        // Durable manifests were verified (with their chunks) when installed;
        // list them from metadata instead of re-hashing every chunk.
        candidates.extend(self.reader.file_manifest_ids_metadata(file_id)?);
        let durable_proves = self.reader.durable_admission_proves_closure()?;
        let mut selected = None;
        for manifest_id in candidates {
            let object_id = StoreObjectId::FileManifest(manifest_id.clone());
            // A durably admitted manifest had this exact check (file identity,
            // manifest validity, every chunk admitted) when its batch was
            // validated; admissions are never deleted. Same selection, decided
            // from metadata before reading the object; beside an unreadable
            // pack, the chunks are checked again (council s18 r1).
            if durable_proves && self.reader.object_admitted_metadata(&object_id, space)? {
                selected = Some(manifest_id);
                break;
            }
            if !self.object_admitted_result(&object_id, space)? {
                continue;
            }
            let object = self.borrowed_object(&object_id)?;
            let Some(CanonicalObject::FileManifest(manifest)) = object.as_deref() else {
                continue;
            };
            if manifest.file_id() != file_id
                || validate_file_manifest_admission(manifest, self).is_err()
            {
                if let Some(error) = self.take_failure() {
                    return Err(error);
                }
                continue;
            }
            let mut chunks_closed = true;
            for chunk in manifest.chunks() {
                if !self.object_admitted_result(
                    &StoreObjectId::ChunkRaw(chunk.chunk_id().clone()),
                    space,
                )? {
                    chunks_closed = false;
                    break;
                }
            }
            if chunks_closed {
                selected = Some(manifest_id);
                break;
            }
        }
        if let Ok(mut cache) = self.file_manifest_cache.lock() {
            cache
                .entry(space.clone())
                .or_default()
                .insert(file_id.clone(), selected.clone());
        }
        Ok(selected)
    }

    fn operation_reaches_step_result(
        &self,
        operation: &OperationId,
        step: &StepId,
    ) -> Result<bool> {
        if let Some(result) = self
            .operation_step_closures
            .lock()
            .ok()
            .and_then(|cache| cache.get(operation).map(|closure| closure.contains(step)))
        {
            return Ok(result);
        }
        let overlay = match self.overlay_entity("Operation", operation.as_str()) {
            Some(EntityRecord::Operation(value)) => Some(value.clone()),
            _ => None,
        };
        let operation_value = match overlay {
            Some(value) => Some(value),
            None => self.reader.get_operation(operation)?,
        };
        let Some(operation_value) = operation_value else {
            return Ok(false);
        };
        let Some(view) = self.view(operation_value.resulting_view_id())? else {
            return Ok(false);
        };
        let heads = view.layer_heads().iter().flat_map(|heads| heads.step_ids());
        if self.bounded {
            return self.bounded_operation_reaches(
                operation_value.resulting_view_id(),
                heads,
                step,
            );
        }
        if heads.clone().all(|head| self.step_dag.contains(head)) {
            // Observations share the Operation's immutable resulting View. Walk
            // its union closure once, rather than charging every observation x
            // head pair. Both cached relations and graph work stay bounded.
            let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
            let mut closure = BTreeSet::new();
            let mut pending: Vec<_> = heads.cloned().collect();
            while let Some(id) = pending.pop() {
                if !closure.insert(id.clone()) {
                    continue;
                }
                let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
                require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
                pending.extend(self.step_dag.parents(&id).map_err(graph_corruption)?);
            }
            let result = closure.contains(step);
            if let Ok(mut cache) = self.operation_step_closures.lock() {
                cache.insert(operation.clone(), closure);
            }
            return Ok(result);
        }
        // A capture observes its own new head: equality first, ancestry only
        // when no head is the Step (council s23).
        if view
            .layer_heads()
            .iter()
            .flat_map(|heads| heads.step_ids())
            .any(|head| head == step)
        {
            return Ok(true);
        }
        for head in view.layer_heads().iter().flat_map(|heads| heads.step_ids()) {
            if self.is_step_ancestor_result(step, head)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn is_step_ancestor_result(&self, ancestor: &StepId, descendant: &StepId) -> Result<bool> {
        let key = (ancestor.clone(), descendant.clone());
        if let Some(value) = self
            .ancestor_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(&key).copied())
        {
            return Ok(value);
        }
        let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
        require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
        let value = if self.bounded {
            self.bounded_is_step_ancestor(ancestor, descendant)?
        } else if let (Some(ancestor_rank), Some(descendant_rank)) = (
            self.step_ranks.get(ancestor),
            self.step_ranks.get(descendant),
        ) {
            if ancestor_rank >= descendant_rank {
                false
            } else if let Some(value) = self
                .ancestor_sets
                .lock()
                .ok()
                .and_then(|cache| cache.get(descendant).map(|set| set.contains(ancestor)))
            {
                value
            } else {
                let ancestors: BTreeSet<_> = self
                    .step_dag
                    .ancestors(descendant)
                    .map_err(graph_corruption)?
                    .into_iter()
                    .collect();
                let relations = self
                    .ancestor_relations
                    .fetch_add(ancestors.len(), Ordering::Relaxed)
                    .saturating_add(ancestors.len());
                require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
                let value = ancestors.contains(ancestor);
                if let Ok(mut cache) = self.ancestor_sets.lock() {
                    cache.insert(descendant.clone(), ancestors);
                }
                value
            }
        } else {
            self.reader.is_step_ancestor(ancestor, descendant)?
        };
        if let Ok(mut cache) = self.ancestor_cache.lock() {
            cache.insert(key, value);
        }
        Ok(value)
    }

    /// The durably admitted View that `view` replaces, in bounded mode: the
    /// expected View of the batch's compare-and-swap that publishes `view`
    /// in its Space, read from the Store. Its unchanged parts need no check
    /// again (`validate_repository_view_admission_beside`). The complete
    /// resolver checks every part.
    fn replaced_view(&self, view: &RepositoryView) -> Result<Option<RepositoryView>> {
        if !self.bounded {
            return Ok(None);
        }
        let Some(previous) = self
            .batch
            .mutations()
            .iter()
            .find_map(|mutation| match mutation {
                StoreMutation::RepositoryView(cas)
                    if cas.new_view_id() == view.id() && cas.space_id() == view.space_id() =>
                {
                    cas.expected_view_id().cloned()
                }
                _ => None,
            })
        else {
            return Ok(None);
        };
        let id = StoreObjectId::RepositoryView(previous.clone());
        if self.overlay_object(&id).is_some()
            || !self.reader.object_admitted_metadata(&id, view.space_id())?
        {
            return Ok(None);
        }
        Ok(self
            .reader
            .get_repository_view(&previous)?
            .filter(|previous| previous.space_id() == view.space_id()))
    }

    /// Ancestry without the Step DAG (council s23): a Step this batch
    /// introduces is never an ancestor of a durable one; otherwise the new
    /// Steps below the descendant (found once per descendant) and the
    /// durable history they rest on are walked, every Step visited charged
    /// to the ancestor relations budget (council s23 review r3).
    fn bounded_is_step_ancestor(&self, ancestor: &StepId, descendant: &StepId) -> Result<bool> {
        if ancestor == descendant {
            return Ok(false);
        }
        let new_ancestor = self.new_steps.contains_key(ancestor);
        if !self.new_steps.contains_key(descendant) {
            return if new_ancestor {
                Ok(false)
            } else {
                self.durable_reaches(ancestor, [descendant.clone()])
            };
        }
        // Both new: a topological order of the new Steps answers the
        // impossible cases (an admission's cycle check among them) without
        // a walk (council s23 review r2).
        if let (Some(a), Some(d)) = (
            self.new_step_ranks.get(ancestor),
            self.new_step_ranks.get(descendant),
        ) {
            if a >= d {
                return Ok(false);
            }
        }
        let below = self.new_below(descendant)?;
        if new_ancestor {
            return Ok(below.0.contains(ancestor));
        }
        // A durable ancestor: one of the durable Steps the new ones rest on,
        // or below them.
        if below.1.contains(ancestor) {
            return Ok(true);
        }
        self.durable_reaches(ancestor, below.1.iter().cloned())
    }

    /// The new Steps below the new Step `descendant`, and the durable Steps
    /// they rest on: walked once per descendant, each new Step charged.
    fn new_below(&self, descendant: &StepId) -> Result<std::sync::Arc<NewBelow>> {
        let poisoned = || StoreError::Backend {
            message: "new Step ancestry poisoned".into(),
        };
        if let Some(found) = self
            .new_below
            .lock()
            .map_err(|_| poisoned())?
            .get(descendant)
        {
            return Ok(std::sync::Arc::clone(found));
        }
        let mut new = HashSet::new();
        let mut durable = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = vec![descendant];
        while let Some(id) = pending.pop() {
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            let Some(step) = self.new_steps.get(id) else {
                continue;
            };
            for parent in step.parent_step_ids() {
                if !seen.insert(parent) {
                    continue;
                }
                if self.new_steps.contains_key(parent) {
                    new.insert(parent.clone());
                    pending.push(parent);
                } else {
                    durable.push(parent.clone());
                }
            }
        }
        let found = std::sync::Arc::new((new, durable));
        self.new_below
            .lock()
            .map_err(|_| poisoned())?
            .insert(descendant.clone(), std::sync::Arc::clone(&found));
        Ok(found)
    }

    /// Whether the durable `ancestor` is strictly below one of the durable
    /// Steps `from`: one walk of durable history shared by all of them,
    /// each Step visited charged to the ancestor relations budget (council
    /// s23 review r3). A Step it cannot read is corruption.
    fn durable_reaches(
        &self,
        ancestor: &StepId,
        from: impl IntoIterator<Item = StepId>,
    ) -> Result<bool> {
        let mut seen = HashSet::new();
        let mut pending: Vec<StepId> = from.into_iter().collect();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            let step = self
                .reader
                .get_step(&id)?
                .ok_or_else(|| StoreError::Corruption {
                    message: format!("Step DAG references Step {id} that cannot be read"),
                })?;
            for parent in step.parent_step_ids() {
                if parent == ancestor {
                    return Ok(true);
                }
                if !seen.contains(parent) {
                    pending.push(parent.clone());
                }
            }
        }
        Ok(false)
    }

    /// `operation_reaches_step` without the Step DAG: equality with a head
    /// first, then one walk per resulting View down from its heads, shared
    /// by all its observations and charged as the complete resolver's
    /// union closure is (council s23 review r1).
    fn bounded_operation_reaches<'h>(
        &self,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId> + Clone,
        step: &StepId,
    ) -> Result<bool> {
        if heads.clone().any(|head| head == step) {
            return Ok(true);
        }
        // A durable Step never leads to a new one: for a new Step, only the
        // new Steps are walked (council s23 review r2), once per resulting
        // View and charged (council s23 review r3).
        if self.new_steps.contains_key(step) {
            return Ok(self.new_reached_from(view, heads)?.contains(step));
        }
        let mut walks = self
            .observation_walks
            .lock()
            .map_err(|_| StoreError::Backend {
                message: "observation walk poisoned".into(),
            })?;
        // One walk per resulting View, shared by every Operation that has
        // it (council s23 review r2).
        let walk = match walks.entry(view.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
                require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
                entry.insert((HashSet::new(), heads.cloned().collect::<Vec<_>>()))
            }
        };
        let (reached, pending) = walk;
        loop {
            if reached.contains(step) {
                return Ok(true);
            }
            let Some(next) = pending.pop() else {
                return Ok(false);
            };
            if !reached.insert(next.clone()) {
                continue;
            }
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            let parents = match self.new_steps.get(&next) {
                Some(step) => step.parent_step_ids().to_vec(),
                // A durable Step it cannot read is corruption, as the
                // complete resolver reports it (council s23 review r3).
                None => self
                    .reader
                    .get_step(&next)?
                    .ok_or_else(|| StoreError::Corruption {
                        message: format!("Step DAG references Step {next} that cannot be read"),
                    })?
                    .parent_step_ids()
                    .to_vec(),
            };
            pending.extend(
                parents
                    .into_iter()
                    .filter(|parent| !reached.contains(parent)),
            );
        }
    }

    /// The new Steps a resulting View's new heads reach (themselves
    /// included), walked once per View: one query and a relation per Step.
    fn new_reached_from<'h>(
        &self,
        view: &RepositoryViewId,
        heads: impl Iterator<Item = &'h StepId>,
    ) -> Result<std::sync::Arc<HashSet<StepId>>> {
        let poisoned = || StoreError::Backend {
            message: "observation walk poisoned".into(),
        };
        if let Some(found) = self
            .new_observation_walks
            .lock()
            .map_err(|_| poisoned())?
            .get(view)
        {
            return Ok(std::sync::Arc::clone(found));
        }
        let query = self.ancestor_queries.fetch_add(1, Ordering::Relaxed) + 1;
        require_budget("ancestor queries", query, MAX_ANCESTOR_QUERIES)?;
        let mut reached = HashSet::new();
        let mut pending: Vec<&StepId> = heads
            .filter(|head| self.new_steps.contains_key(*head))
            .collect();
        while let Some(id) = pending.pop() {
            if !reached.insert(id.clone()) {
                continue;
            }
            let relations = self.ancestor_relations.fetch_add(1, Ordering::Relaxed) + 1;
            require_budget("ancestor relations", relations, MAX_ANCESTOR_RELATIONS)?;
            if let Some(step) = self.new_steps.get(id) {
                pending.extend(
                    step.parent_step_ids()
                        .iter()
                        .filter(|parent| self.new_steps.contains_key(*parent)),
                );
            }
        }
        let found = std::sync::Arc::new(reached);
        self.new_observation_walks
            .lock()
            .map_err(|_| poisoned())?
            .insert(view.clone(), std::sync::Arc::clone(&found));
        Ok(found)
    }

    /// Whether the durable Operation `id` is in its Space's durable
    /// publication frontier (a head or an ancestor of one).
    pub(super) fn frontier_retains(&self, id: &OperationId) -> Result<bool> {
        match &self.lazy_frontier {
            None => Ok(self.durable_operation_dag.contains(id)),
            Some(frontier) => match self.reader.get_operation(id)? {
                Some(operation) => frontier.retains(self.reader, &operation),
                None => Ok(false),
            },
        }
    }

    /// Whether durable `ancestor` is `descendant` or one of its ancestors.
    pub(super) fn frontier_is_ancestor_or_equal(
        &self,
        ancestor: &OperationId,
        descendant: &OperationId,
    ) -> Result<std::result::Result<bool, String>> {
        match &self.lazy_frontier {
            None => Ok(self
                .durable_operation_dag
                .is_ancestor_or_equal(ancestor, descendant)
                .map_err(|error| error.to_string())),
            Some(frontier) => {
                // Reader failures stay the Store's errors; only the rule's
                // answer becomes a frontier refusal.
                if !self.frontier_retains(ancestor)? || !self.frontier_retains(descendant)? {
                    return Ok(Err(format!(
                        "{ancestor} or {descendant} is outside the durable frontier"
                    )));
                }
                Ok(Ok(frontier.is_ancestor_or_equal(
                    self.reader,
                    ancestor,
                    descendant,
                )?))
            }
        }
    }

    fn operation(&self, id: &OperationId) -> Result<Option<Operation>> {
        if let Some(EntityRecord::Operation(value)) = self.overlay_entity("Operation", id.as_str())
        {
            return Ok(Some(value.clone()));
        }
        self.reader.get_operation(id)
    }

    fn operation_in_space_result(&self, id: &OperationId, space: &SpaceId) -> Result<bool> {
        Ok(self
            .operation(id)?
            .is_some_and(|value| value.space_id() == space))
    }

    fn repository_view_in_space_result(
        &self,
        id: &RepositoryViewId,
        space: &SpaceId,
    ) -> Result<bool> {
        let object_id = StoreObjectId::RepositoryView(id.clone());
        Ok(self
            .view(id)?
            .is_some_and(|value| value.space_id() == space)
            && self.object_admitted_result(&object_id, space)?)
    }
}

/// Pure static preflight, before CAS preparation as well as inside admission.
/// This does not relax Step/Operation DAG limits or validate authority/closure.
pub fn preflight_batch_budgets(batch: &WriteBatch) -> Result<()> {
    require_budget(
        "batch objects",
        batch.canonical_objects().len(),
        MAX_BATCH_OBJECTS,
    )?;
    require_budget(
        "batch entities",
        batch.entity_records().len(),
        MAX_BATCH_ENTITIES,
    )?;
    require_budget(
        "batch admissions",
        batch.admissions().len(),
        MAX_BATCH_ADMISSIONS,
    )?;
    require_budget(
        "batch mutations",
        batch.mutations().len(),
        MAX_BATCH_MUTATIONS,
    )?;
    let object_edges = batch
        .canonical_objects()
        .iter()
        .try_fold(0_usize, |count, object| {
            count.checked_add(admission_dependency_count(object)).ok_or(
                StoreError::AdmissionBudgetExceeded {
                    resource: "object graph edges",
                    limit: MAX_OBJECT_DEPENDENCIES,
                },
            )
        })?;
    require_budget("object graph edges", object_edges, MAX_OBJECT_DEPENDENCIES)
}

impl CompositeAdmissionResolver<'_> {
    fn object_admitted(&self, object: &StoreObjectId, space: &SpaceId) -> bool {
        let result = self.object_admitted_result(object, space);
        self.resolve(result, false)
    }

    fn object_admitted_result(&self, object: &StoreObjectId, space: &SpaceId) -> Result<bool> {
        if let Some(value) = self
            .admitted_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(space)?.get(object).copied())
        {
            return Ok(value);
        }
        let present = match object {
            // Presence only: a chunk's bytes are verified where installed or read.
            StoreObjectId::ChunkRaw(chunk) => {
                self.overlay_object(object).is_some()
                    || self.reader.chunk_present_metadata(chunk)?
                    || self.object(object)?.is_some()
            }
            // A stored Tree: its verified row, as for chunks (its bytes and
            // edges are checked wherever it is read). Decoding every durable
            // Tree of a Weave's closure dominated product validation.
            StoreObjectId::Tree(tree) if self.overlay_object(object).is_none() => {
                self.reader.tree_present_metadata(tree)? || self.object(object)?.is_some()
            }
            _ => self.borrowed_object(object)?.is_some(),
        };
        if !present {
            return Ok(false);
        }
        let durable_tree =
            matches!(object, StoreObjectId::Tree(_)) && self.overlay_object(object).is_none();
        let value = self.admitted_by_batch(object, space)
            || if durable_tree {
                self.reader.object_admitted_metadata(object, space)?
            } else {
                self.reader.object_admitted_to_space(object, space)?
            };
        if let Ok(mut cache) = self.admitted_cache.lock() {
            cache
                .entry(space.clone())
                .or_default()
                .insert(object.clone(), value);
        }
        Ok(value)
    }
}

mod bounded;
mod closure;
mod resolver;
mod worktree_parents;
use closure::*;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static EXISTENCE_PROOFS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test support: Files that batch validation on this thread proved closed
/// by existence (council s13 Q2), since the thread started.
#[cfg(any(test, feature = "test-support"))]
pub fn existence_proofs_on_this_thread() -> usize {
    EXISTENCE_PROOFS.with(std::cell::Cell::get)
}
