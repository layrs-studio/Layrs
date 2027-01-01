use super::snapshot::Lot;
use super::worktree_operations::{capture_layer_heads, check_ready, moved_view, Frontier};
use super::{NativeClientError, PreparedSnapshot, Result, SnapshotChunkSpool};
use layrs_core::scm::{
    CaptureReason, ChunkId, FileManifest, Layer, LayerHeadSet, LayerId, Metadata, ObservationId,
    Operation, OperationId, OperationKind, RepositoryView, RepositoryViewId, Space, SpaceId, Step,
    StepId, StepObservation, StoreId, Timestamp, Worktree, WorktreeId, WorktreeStatus,
    WorktreeViewState,
};
use layrs_store::scm::{
    ApplyBatchOutcome, CanonicalObject, EntityRecord, OperationHeadsCas, RepositoryViewCas,
    ScmReader, SpaceObjectAdmission, StoreMutation, StoreObjectId, TransactionId, WriteBatch,
};
use layrs_store_local::scm_v1::{NativeScmReader, NativeScmRepository, SpaceContent};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Wait only for transient Store lock contention. A failed open releases its
/// capabilities before sleeping; corruption, identity and recovery errors escape.
pub(super) fn open_store_for_read(
    root: &Path,
) -> Result<layrs_store_local::scm_v1::NativeStoreOpen> {
    Ok(layrs_store_local::scm_v1::open_for_read_with_retry(root)?)
}

#[cfg(test)]
#[path = "open_store_tests.rs"]
mod open_store_tests;

/// Generated once by the caller and retained with a prepared batch for retries.
/// Time and observations never participate in Step identity.
#[derive(Clone, Debug)]
pub struct MutationStamp {
    pub transaction_id: TransactionId,
    pub operation_id: OperationId,
    pub observation_id: ObservationId,
    pub timestamp: Timestamp,
}

#[derive(Debug)]
pub struct PreparedMutation {
    pub(super) batch: WriteBatch,
    pub(super) step_id: StepId,
    pub(super) chunks: NewChunks,
}

/// The chunks that a batch stores, with their lengths, and where they are read.
#[derive(Debug, Default)]
pub(super) struct NewChunks {
    descriptors: Vec<(ChunkId, u64)>,
    content: Arc<SnapshotChunkSpool>,
}

impl NewChunks {
    /// The chunks of `content` that are not `known`.
    fn new(
        content: Arc<SnapshotChunkSpool>,
        known: impl FnMut(&ChunkId) -> Result<bool>,
    ) -> Result<Self> {
        Ok(Self {
            descriptors: content.unknown(known)?,
            content,
        })
    }

    /// Applies `batch`, which stores them.
    fn apply(
        &self,
        batch: &WriteBatch,
        mut repository: NativeScmRepository,
    ) -> Result<ApplyBatchOutcome> {
        #[cfg(test)]
        super::overtaken_tests::before_write();
        let read = |id: &ChunkId| self.content.read(id);
        Ok(repository.apply_batch_with_chunks(batch, &self.descriptors, read)?)
    }
}

impl PreparedMutation {
    pub fn batch(&self) -> &WriteBatch {
        &self.batch
    }
    pub fn step_id(&self) -> &StepId {
        &self.step_id
    }
}

#[derive(Debug)]
pub enum CapturePlan {
    Unchanged { step_id: StepId },
    Change(PreparedMutation),
}

/// Read BEFORE scanning. Opaque expectations prevent accepting bytes captured
/// against an older Worktree state after a concurrent switch/capture/receive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureBase {
    store_id: StoreId,
    worktree_id: WorktreeId,
    operation_id: OperationId,
    view_id: RepositoryViewId,
    generation: u64,
    heads: Vec<OperationId>,
}

impl CaptureBase {
    fn of(store: &StoreId, active: &Operation, frontier: &Frontier<'_>) -> Self {
        Self {
            store_id: store.clone(),
            worktree_id: frontier.worktree.id().clone(),
            operation_id: active.id().clone(),
            view_id: active.resulting_view_id().clone(),
            generation: frontier.current.generation(),
            heads: frontier.heads.clone(),
        }
    }

    #[cfg(windows)]
    pub(super) fn operation_id(&self) -> &OperationId {
        &self.operation_id
    }
}

/// Initializes metadata in an already-created, fresh native Store. The Worktree
/// path/identity and snapshot must have been validated by the capture caller.
/// No checkout is written and no old store is converted by this function.
pub fn prepare_initialize(
    space: Space,
    layer: Layer,
    worktree: Worktree,
    snapshot: PreparedSnapshot,
    stamp: MutationStamp,
) -> Result<PreparedMutation> {
    if layer.space_id() != space.id()
        || worktree.space_id() != space.id()
        || worktree.active_operation_id() != &stamp.operation_id
        || !layer.parent_layer_ids().is_empty()
    {
        return Err(NativeClientError::InvalidState(
            "initial Space, Layer, Worktree and Operation disagree",
        ));
    }
    let step = Step::new(vec![], snapshot.root_tree_id().clone())?;
    let view = RepositoryView::new(
        space.id().clone(),
        vec![LayerHeadSet::new(
            layer.id().clone(),
            vec![step.id().clone()],
        )?],
        vec![],
        vec![],
        vec![WorktreeViewState::new(
            worktree.id().clone(),
            Some(layer.id().clone()),
            Some(step.id().clone()),
            Some(snapshot.root_tree_id().clone()),
            WorktreeStatus::Ready,
        )],
    )?;
    let operation = operation(
        &stamp,
        space.id().clone(),
        vec![],
        &view,
        OperationKind::Initialize,
        "Initialize native Space",
    )?;
    let observation = observation(&stamp, &step, &worktree);
    let (objects, content) = step_content(snapshot, &step, &view);
    let chunks = NewChunks::new(content, |_| Ok(false))?;
    let admissions = admissions_with_chunks(space.id(), &objects, &chunks);
    let batch = WriteBatch::new(
        stamp.transaction_id,
        objects,
        vec![
            EntityRecord::Space(space),
            EntityRecord::Layer(layer),
            EntityRecord::Worktree(worktree),
            EntityRecord::Operation(operation.clone()),
            EntityRecord::StepObservation(observation),
        ],
        admissions,
        vec![
            StoreMutation::RepositoryView(RepositoryViewCas::new(
                view.space_id().clone(),
                0,
                None,
                view.id().clone(),
            )?),
            StoreMutation::OperationHeads(OperationHeadsCas::new(
                view.space_id().clone(),
                vec![],
                operation.id().clone(),
                vec![operation.id().clone()],
            )?),
        ],
    )?;
    Ok(PreparedMutation {
        batch,
        step_id: step.id().clone(),
        chunks,
    })
}

/// Path-owned facade: reads are pinned under one shared Store capability;
/// preparation releases it before the caller performs acceptance.
#[derive(Clone)]
pub struct NativeClient {
    pub(super) root: PathBuf,
    pub(super) store_identity: String,
    pub(super) metadata_identity: String,
    store_id: StoreId,
}
impl NativeClient {
    pub fn metadata_identity(&self) -> &str {
        &self.metadata_identity
    }
    pub(super) fn store_id(&self) -> &StoreId {
        &self.store_id
    }
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::open_with_store(root)?.0)
    }

    /// `open`, also returning the bound Store capability it acquired, for a
    /// caller whose next step reads the Store (one opening instead of two).
    pub fn open_with_store(
        root: impl AsRef<Path>,
    ) -> Result<(Self, layrs_store_local::scm_v1::NativeStoreOpen)> {
        let directory =
            layrs_store_local::scm_v1::checkout::CheckoutReader::open(root.as_ref(), None)?;
        // Bound to the root just pinned and to `metadata` opened through it
        // (no second walk of either path).
        let (store, store_identity, metadata_identity) =
            open_store_for_read(root.as_ref())?.bound_to_pinned_root(&directory)?;
        let client = Self {
            root: store.layout().root().to_path_buf(),
            store_identity,
            metadata_identity,
            store_id: store.store_id().clone(),
        };
        Ok((client, store))
    }

    /// Check the original binding on the acquired shared capability. Acquisition
    /// may wait up to sixty seconds.
    pub fn open_store(&self) -> Result<layrs_store_local::scm_v1::NativeStoreOpen> {
        let store = open_store_for_read(&self.root)?
            .with_identities(&self.store_identity, &self.metadata_identity)?;
        if store.store_id() != &self.store_id {
            return Err(NativeClientError::InvalidState("Store identity changed"));
        }
        Ok(store)
    }

    pub(super) fn repository(&self) -> NativeScmRepository {
        NativeScmRepository::new(&self.root)
            .with_identities(&self.store_identity, &self.metadata_identity)
            .with_store_id(self.store_id.clone())
    }

    /// Applies exactly `change`: refuses once any Worktree has moved.
    pub fn accept(&self, change: &PreparedMutation) -> Result<ApplyBatchOutcome> {
        change.chunks.apply(change.batch(), self.repository())
    }

    /// Applies `change`, on the references as other Worktrees left them if they
    /// overtook it.
    pub(super) fn record(&self, change: &PreparedMutation) -> Result<ApplyBatchOutcome> {
        let repository = self.repository().following_others();
        change.chunks.apply(change.batch(), repository)
    }

    /// Stores a lot of a capture in `space`. If the command stops, no Step names
    /// this content, and the next capture finds it.
    pub(super) fn store_lot(&self, space: &SpaceId, lot: Lot) -> Result<()> {
        let _span = layrs_store_local::perf::span("capture.store_lot");
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let content = Arc::new(lot.chunks);
        let (objects, chunks) = new_content(&reader, space, lot.objects, content)?;
        drop(reader);
        drop(store);
        let admissions = admissions_with_chunks(space, &objects, &chunks);
        if admissions.is_empty() {
            return Ok(());
        }
        let transaction = TransactionId::new(format!("transaction:{}", uuid::Uuid::new_v4()))?;
        let batch = WriteBatch::new(transaction, objects, vec![], admissions, vec![])?;
        chunks.apply(&batch, self.repository())?;
        Ok(())
    }

    /// What `space` holds in this Store.
    pub(super) fn space_content(&self, space: &SpaceId) -> Result<SpaceContent> {
        let store = self.open_store()?;
        Ok(NativeScmReader::new(&store)?.space_content(space)?)
    }

    pub fn capture_base(&self, worktree_id: &WorktreeId) -> Result<CaptureBase> {
        self.capture_base_with(&self.open_store()?, worktree_id)
    }

    /// What the active Operation of `worktree_id` records of it.
    pub(super) fn worktree_state_with(
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        worktree_id: &WorktreeId,
    ) -> Result<WorktreeViewState> {
        let view = Self::view_of_worktree(store, worktree_id)?;
        let state = view.worktree(worktree_id);
        let state = state.ok_or(NativeClientError::Missing("Worktree View state"))?;
        Ok(state.clone())
    }

    /// What `worktree_id` sees: the View of its active Operation.
    pub(super) fn view_of_worktree(
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        worktree_id: &WorktreeId,
    ) -> Result<RepositoryView> {
        let reader = NativeScmReader::new(store)?;
        let worktree = reader
            .get_worktree(worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        let operation = reader
            .get_operation(worktree.active_operation_id())?
            .ok_or(NativeClientError::Missing("Operation"))?;
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("RepositoryView"))?;
        if operation.space_id() != worktree.space_id() || view.space_id() != worktree.space_id() {
            return Err(NativeClientError::InvalidState(
                "the Room's Operation or View belongs to another Space",
            ));
        }
        Ok(view)
    }

    /// `capture_base` on an already open Store.
    pub fn capture_base_with(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        worktree_id: &WorktreeId,
    ) -> Result<CaptureBase> {
        if layrs_store_local::scm_v1::materialize::recovery_pending(store, worktree_id)? {
            return Err(NativeClientError::NeedsRepair);
        }
        let reader = NativeScmReader::new(store)?;
        let worktree = reader
            .get_worktree(worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        let operation = reader
            .get_operation(worktree.active_operation_id())?
            .ok_or(NativeClientError::Missing("Operation"))?;
        let frontier = Frontier::of(&reader, &worktree)?;
        Ok(CaptureBase::of(store.store_id(), &operation, &frontier))
    }

    pub fn prepare_capture(
        &self,
        expected: &CaptureBase,
        snapshot: PreparedSnapshot,
        stamp: MutationStamp,
    ) -> Result<CapturePlan> {
        let reason = CaptureReason::ManualSnapshot;
        self.prepare_capture_recovering(None, expected, snapshot, stamp, reason, false)
    }

    /// `prepare_capture` with a `reason`; with `recovery_required` (the folder is
    /// about to be rewritten or deleted, and may hold the last copy), the
    /// recovery batch of a Store with an unreadable pack must succeed: its
    /// failure fails the capture. `session`, opened after the snapshot's scan,
    /// serves its reads; else it opens one.
    pub(super) fn prepare_capture_recovering(
        &self,
        session: Option<layrs_store_local::scm_v1::NativeStoreOpen>,
        expected: &CaptureBase,
        snapshot: PreparedSnapshot,
        stamp: MutationStamp,
        reason: CaptureReason,
        recovery_required: bool,
    ) -> Result<CapturePlan> {
        let store = match session {
            Some(store) => store,
            None => self.open_store()?,
        };
        let reader = NativeScmReader::new(&store)?.with_positive_evidence();
        let worktree = reader
            .get_worktree(&expected.worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        let active = reader
            .get_operation(worktree.active_operation_id())?
            .ok_or(NativeClientError::Missing("Operation"))?;
        let frontier = Frontier::of(&reader, &worktree)?;
        if &CaptureBase::of(store.store_id(), &active, &frontier) != expected {
            return Err(NativeClientError::StaleCapture);
        }
        let view = reader
            .get_repository_view(active.resulting_view_id())?
            .ok_or(NativeClientError::Missing("RepositoryView"))?;
        let (layer, base) = captured_layer(&reader, &view, &worktree)?;
        if snapshot.root_tree_id() == base.root_tree_id() {
            // Beside an unreadable pack, what this capture read and the Store
            // cannot prove goes back in, so a full capture (`step --full`)
            // restores lost content from the folder. A snapshot that carries
            // no object recovers nothing: it does not load the catalog.
            if !snapshot.objects().is_empty() && reader.catalog_damaged()? {
                let recovery =
                    recovery_batch(&reader, &base, worktree.space_id(), snapshot, &stamp)?;
                drop(reader);
                drop(store);
                if let Some(recovery) = recovery {
                    self.accept_recovery(&recovery, recovery_required)?;
                }
            }
            return Ok(CapturePlan::Unchanged {
                step_id: base.id().clone(),
            });
        }
        let step = Step::new(vec![base.id().clone()], snapshot.root_tree_id().clone())?;
        let next = view_on_capture(&reader, &view, &frontier, &layer, &step)?;
        let identity = layrs_store_local::scm_v1::local_identity(&store)?;
        let summary = match reason {
            CaptureReason::BeforeOperation => super::undo::CAPTURED_FIRST,
            _ => "Capture Worktree",
        };
        let operation = operation_with_identity(
            &stamp,
            worktree.space_id().clone(),
            vec![active.id().clone()],
            &next,
            OperationKind::CaptureWorktree,
            summary,
            identity.as_ref(),
        )?;
        let observation =
            observation_with_identity(&stamp, &step, &worktree, reason, identity.as_ref());
        let (objects, content) = step_content(snapshot, &step, &next);
        let space = worktree.space_id();
        let (objects, chunks) = new_content(&reader, space, objects, content)?;
        let _batch_span = layrs_store_local::perf::span("prepare.write_batch");
        let admissions = admissions_with_chunks(space, &objects, &chunks);
        let mutations = frontier.advance(&next, operation.id())?;
        let batch = WriteBatch::new(
            stamp.transaction_id,
            objects,
            vec![
                EntityRecord::Operation(operation),
                EntityRecord::StepObservation(observation),
            ],
            admissions,
            mutations,
        )?;
        Ok(CapturePlan::Change(PreparedMutation {
            batch,
            step_id: step.id().clone(),
            chunks,
        }))
    }

    /// Best effort unless `required`: a capture that trusted its index did not
    /// read the files an unproven Tree names, so its recovery can be refused;
    /// the folder is still unchanged. `step --full` reads every file and
    /// carries them.
    fn accept_recovery(&self, recovery: &PreparedMutation, required: bool) -> Result<()> {
        match self.accept(recovery) {
            Ok(_) => {}
            Err(error) if required => return Err(error),
            Err(_) => layrs_store_local::perf::count("capture.recovery_refused", 1),
        }
        Ok(())
    }
}

/// The Layer a capture of `worktree` moves, and the Step it starts from.
fn captured_layer(
    reader: &NativeScmReader<'_>,
    view: &RepositoryView,
    worktree: &Worktree,
) -> Result<(LayerId, Step)> {
    let state = view
        .worktree(worktree.id())
        .ok_or(NativeClientError::Missing("Worktree View state"))?;
    check_ready(state)?;
    let layer = state
        .active_layer_id()
        .ok_or(NativeClientError::Missing("active Layer"))?;
    let base = state
        .base_step_id()
        .ok_or(NativeClientError::Missing("base Step"))?;
    if !view.layer_heads().iter().any(|h| h.layer_id() == layer) {
        return Err(NativeClientError::Missing("Layer heads"));
    }
    let base = reader
        .get_step(base)?
        .ok_or(NativeClientError::Missing("base Step"))?;
    Ok((layer.clone(), base))
}

/// `view` once the Worktree of `frontier` captured `step` on `layer`.
fn view_on_capture(
    reader: &NativeScmReader<'_>,
    view: &RepositoryView,
    frontier: &Frontier<'_>,
    layer: &LayerId,
    step: &Step,
) -> Result<RepositoryView> {
    let base = &step.parent_step_ids()[0];
    let layers = view.layer_heads().iter().map(|held| {
        if held.layer_id() == layer {
            capture_layer_heads(reader, view, &frontier.heads, layer, base, step.id())
        } else {
            Ok(held.clone())
        }
    });
    let captured = WorktreeViewState::new(
        frontier.worktree.id().clone(),
        Some(layer.clone()),
        Some(step.id().clone()),
        Some(step.root_tree_id().clone()),
        WorktreeStatus::Ready,
    );
    moved_view(view, layers.collect::<Result<_>>()?, captured)
}

/// What of `objects` and `content` a capture has to store: only new objects, and no
/// second form of a File the Space already holds.
fn new_content(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    objects: Vec<CanonicalObject>,
    content: Arc<SnapshotChunkSpool>,
) -> Result<(Vec<CanonicalObject>, NewChunks)> {
    let _span = layrs_store_local::perf::span("prepare.new_objects");
    let new = new_objects(reader, space, objects)?;
    // Spooled chunks already admitted to the Space (unchanged parts of a
    // changed file) are durable, verified and closed, like the objects
    // `new_objects` drops: the batch carries only new content.
    let chunks = NewChunks::new(content, |id| {
        if new.redundant_chunks.contains(id) {
            return Ok(true);
        }
        Ok(reader.object_admitted_metadata(&StoreObjectId::ChunkRaw(id.clone()), space)?)
    })?;
    Ok((new.in_one_form(), chunks))
}

pub(super) fn operation(
    stamp: &MutationStamp,
    space: SpaceId,
    parents: Vec<OperationId>,
    view: &RepositoryView,
    kind: OperationKind,
    summary: &str,
) -> Result<Operation> {
    operation_with_identity(stamp, space, parents, view, kind, summary, None)
}
fn operation_with_identity(
    stamp: &MutationStamp,
    space: SpaceId,
    parents: Vec<OperationId>,
    view: &RepositoryView,
    kind: OperationKind,
    summary: &str,
    identity: Option<&layrs_store_local::scm_v1::LocalIdentity>,
) -> Result<Operation> {
    Ok(Operation::new(
        stamp.operation_id.clone(),
        space,
        parents,
        view.id().clone(),
        kind,
        summary,
        vec![],
        identity.map(|i| i.actor_id.clone()),
        identity.and_then(|i| i.device_id.clone()),
        stamp.timestamp.clone(),
        Metadata::empty(),
    )?)
}
fn observation(stamp: &MutationStamp, step: &Step, worktree: &Worktree) -> StepObservation {
    observation_with_identity(stamp, step, worktree, CaptureReason::ManualSnapshot, None)
}
fn observation_with_identity(
    stamp: &MutationStamp,
    step: &Step,
    worktree: &Worktree,
    reason: CaptureReason,
    identity: Option<&layrs_store_local::scm_v1::LocalIdentity>,
) -> StepObservation {
    StepObservation::new(
        stamp.observation_id.clone(),
        step.id().clone(),
        Some(worktree.space_id().clone()),
        Some(stamp.operation_id.clone()),
        Some(worktree.id().clone()),
        identity.map(|i| i.actor_id.clone()),
        identity.and_then(|i| i.device_id.clone()),
        stamp.timestamp.clone(),
        reason,
        Metadata::empty(),
    )
}
/// What an unchanged capture read that a Store with an unreadable pack cannot
/// prove, as a batch of content and admissions without a Step or a View: its
/// objects without a readable admitted copy, and the spooled chunks likewise.
/// `None` when the Store proves everything.
fn recovery_batch(
    reader: &NativeScmReader<'_>,
    base: &Step,
    space: &SpaceId,
    snapshot: PreparedSnapshot,
    stamp: &MutationStamp,
) -> Result<Option<PreparedMutation>> {
    let proven = |id: &StoreObjectId| -> Result<bool> {
        Ok(reader.stored_copy_proven(id)? && reader.object_admitted_metadata(id, space)?)
    };
    let mut unproven = Vec::new();
    for object in snapshot.objects {
        if !proven(&object.object_id())? {
            unproven.push(object);
        }
    }
    let chunks = NewChunks::new(snapshot.chunks, |id| {
        proven(&StoreObjectId::ChunkRaw(id.clone()))
    })?;
    let admissions = admissions_with_chunks(space, &unproven, &chunks);
    if admissions.is_empty() {
        return Ok(None);
    }
    layrs_store_local::perf::count("capture.recovered_objects", unproven.len() as u64);
    let batch = WriteBatch::new(
        stamp.transaction_id.clone(),
        unproven,
        vec![],
        admissions,
        vec![],
    )?;
    Ok(Some(PreparedMutation {
        batch,
        step_id: base.id().clone(),
        chunks,
    }))
}

fn admissions_with_chunks(
    space: &SpaceId,
    objects: &[CanonicalObject],
    chunks: &NewChunks,
) -> Vec<SpaceObjectAdmission> {
    let chunks = chunks.descriptors.iter();
    let chunks = chunks.map(|(id, _)| StoreObjectId::ChunkRaw(id.clone()));
    let ids = objects.iter().map(CanonicalObject::object_id).chain(chunks);
    ids.map(|id| SpaceObjectAdmission::new(space.clone(), id))
        .collect()
}

/// What a batch installing prepared content carries, from one admission
/// lookup per object: the `objects` not yet admitted to `space` (a Step and
/// a RepositoryView always), and which of them are redundant: the manifests of
/// a File durably closed in `space` (an admitted manifest whose closure is
/// admitted), and the chunks only those manifests name. A Store keeps one form
/// of such a File, since two would store its bytes twice. Trees name FileIds,
/// which the admitted manifest already closes.
pub(super) struct NewObjects {
    pub(super) objects: Vec<CanonicalObject>,
    redundant: BTreeSet<StoreObjectId>,
    pub(super) redundant_chunks: BTreeSet<ChunkId>,
}

impl NewObjects {
    /// The new objects without the redundant ones: one form per File.
    pub(super) fn in_one_form(self) -> Vec<CanonicalObject> {
        let Self {
            objects,
            redundant,
            redundant_chunks,
        } = self;
        objects
            .into_iter()
            .filter(|object| !redundant_object(object, &redundant, &redundant_chunks))
            .collect()
    }
}

/// `objects` reduced to what a batch carries, so its installation, validation
/// and admission follow the change, not the checkout. An object admitted to the
/// Space is durable, verified and closed already: admissions are only written
/// after closure validation, and never deleted. A new manifest of a File the
/// Space durably closes is redundant.
pub(super) fn new_objects(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    objects: Vec<CanonicalObject>,
) -> Result<NewObjects> {
    let _span = layrs_store_local::perf::span("capture.retain_new_objects");
    let mut kept = Vec::with_capacity(objects.len());
    // Chunks a manifest that stays names (admitted, or new and needed).
    let mut kept_chunks = BTreeSet::new();
    for object in objects {
        let always = matches!(
            object,
            CanonicalObject::Step(_) | CanonicalObject::RepositoryView(_)
        );
        if always || !reader.object_admitted_metadata(&object.object_id(), space)? {
            kept.push(object);
        } else if let CanonicalObject::FileManifest(manifest) = &object {
            kept_chunks.extend(manifest.chunks().iter().map(|c| c.chunk_id().clone()));
        }
    }
    let mut redundant = BTreeSet::new();
    let mut redundant_chunks = BTreeSet::new();
    let manifests: Vec<&FileManifest> = kept
        .iter()
        .filter_map(|object| match object {
            CanonicalObject::FileManifest(manifest) => Some(manifest),
            _ => None,
        })
        .collect();
    if !manifests.is_empty() {
        let _span = layrs_store_local::perf::span("capture.redundant_files");
        let files = manifests.iter().map(|manifest| manifest.file_id());
        let closed = reader.files_durably_closed_metadata(files, space)?;
        for manifest in manifests {
            let chunks = manifest
                .chunks()
                .iter()
                .map(|chunk| chunk.chunk_id().clone());
            if closed.contains(manifest.file_id()) {
                redundant.insert(StoreObjectId::FileManifest(manifest.id().clone()));
                redundant_chunks.extend(chunks);
            } else {
                kept_chunks.extend(chunks);
            }
        }
        redundant_chunks.retain(|chunk| !kept_chunks.contains(chunk));
    }
    Ok(NewObjects {
        objects: kept,
        redundant,
        redundant_chunks,
    })
}

/// Whether `object` is one of the redundant ones of `NewObjects`.
fn redundant_object(
    object: &CanonicalObject,
    manifests: &BTreeSet<StoreObjectId>,
    chunks: &BTreeSet<ChunkId>,
) -> bool {
    match object {
        CanonicalObject::ChunkRaw(chunk) => chunks.contains(chunk.id()),
        CanonicalObject::FileManifest(_) => manifests.contains(&object.object_id()),
        _ => false,
    }
}

/// What the new `step` stores, seen by `view`.
fn step_content(
    snapshot: PreparedSnapshot,
    step: &Step,
    view: &RepositoryView,
) -> (Vec<CanonicalObject>, Arc<SnapshotChunkSpool>) {
    let mut objects = snapshot.objects;
    objects.push(CanonicalObject::Step(step.clone()));
    objects.push(CanonicalObject::RepositoryView(view.clone()));
    (objects, snapshot.chunks)
}
pub(super) fn admissions(
    space: &SpaceId,
    objects: &[CanonicalObject],
) -> Vec<SpaceObjectAdmission> {
    objects
        .iter()
        .map(|o| SpaceObjectAdmission::new(space.clone(), o.object_id()))
        .collect()
}
