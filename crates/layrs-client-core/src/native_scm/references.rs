use super::{
    prepare,
    worktree_operations::{own_worktree, Frontier},
    MutationStamp, NativeClient, NativeClientError, NativeWorkspace, PreparedMutation, Result,
    WorkspaceState,
};
use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::NativeScmReader;

impl NativeClient {
    /// Metadata-only mutation. Worktree materialization claims cannot change here.
    pub(super) fn prepare_metadata_change(
        &self,
        source: &WorkspaceState,
        next: RepositoryView,
        records: Vec<EntityRecord>,
        kind: OperationKind,
        summary: &str,
        stamp: MutationStamp,
    ) -> Result<PreparedMutation> {
        if next.space_id() != source.space.id() || next.worktrees() != source.view.worktrees() {
            return Err(NativeClientError::InvalidState(
                "metadata change cannot materialize a Worktree",
            ));
        }
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let frontier = Frontier::read(&reader, source)?;
        let operation = prepare::operation(
            &stamp,
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            &next,
            kind,
            summary,
        )?;
        let objects = vec![CanonicalObject::RepositoryView(next.clone())];
        let admissions = prepare::admissions(source.space.id(), &objects);
        let mut records = records;
        records.push(EntityRecord::Operation(operation.clone()));
        let step_id = base_step(source)?;
        let batch = WriteBatch::new(
            stamp.transaction_id,
            objects,
            records,
            admissions,
            frontier.advance(&next, operation.id())?,
        )?;
        Ok(PreparedMutation {
            batch,
            step_id,
            chunks: None,
        })
    }
}

impl NativeWorkspace {
    /// Captures the folder, then answers the state after it and what `make`
    /// makes there. `make` sees the state before first: input it refuses
    /// captures nothing.
    fn capture_to_make<T>(
        &self,
        make: impl Fn(&WorkspaceState) -> Result<T>,
    ) -> Result<(WorkspaceState, T)> {
        let store = self.open_store()?;
        let state = self.state_with(&store)?;
        make(&state)?;
        self.capture_in(store, state)?;
        let state = self.state()?;
        let made = make(&state)?;
        Ok((state, made))
    }

    pub fn create_layer(&self, name: &str) -> Result<Layer> {
        let stamp = MutationStamp::fresh()?;
        let id = LayerId::parse(format!("layer:{}", uuid::Uuid::new_v4()))?;
        let (source, layer) = self.capture_to_make(|source| {
            if source.layers.iter().any(|l| l.name() == name) {
                return Err(NativeClientError::InvalidState(
                    "Layer name already visible",
                ));
            }
            let active = own_worktree(source)?.active_layer_id();
            Ok(Layer::new(
                id.clone(),
                source.space.id().clone(),
                name,
                LayerKind::Exploration,
                LayerStatus::Active,
                active.cloned().into_iter().collect(),
                LayerSettings::new(true, 500)?,
                stamp.timestamp.clone(),
                Metadata::empty(),
            )?)
        })?;
        let mut heads = source.view.layer_heads().to_vec();
        heads.push(LayerHeadSet::new(
            layer.id().clone(),
            vec![base_step(&source)?],
        )?);
        let next = RepositoryView::new(
            source.space.id().clone(),
            heads,
            source.view.marker_ids().to_vec(),
            source.view.release_ids().to_vec(),
            source.view.worktrees().to_vec(),
        )?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![EntityRecord::Layer(layer.clone())],
            OperationKind::MoveLayerHeads,
            "Create Layer",
            stamp,
        )?;
        self.client().accept(&change)?;
        Ok(layer)
    }

    pub fn markers(&self) -> Result<Vec<Marker>> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        let reader = NativeScmReader::new(&store)?;
        state
            .view
            .marker_ids()
            .iter()
            .map(|id| {
                reader
                    .get_marker(id)?
                    .ok_or(NativeClientError::Missing("Marker"))
            })
            .collect()
    }

    pub fn releases(&self) -> Result<Vec<Release>> {
        let store = self.session_store()?;
        let state = self.state_with(&store)?;
        let reader = NativeScmReader::new(&store)?;
        state
            .view
            .release_ids()
            .iter()
            .map(|id| {
                reader
                    .get_release(id)?
                    .ok_or(NativeClientError::Missing("Release"))
            })
            .collect()
    }

    pub fn create_marker(&self, name: &str, notes: &str) -> Result<Marker> {
        let stamp = MutationStamp::fresh()?;
        let id = MarkerId::parse(format!("marker:{}", uuid::Uuid::new_v4()))?;
        let (source, marker) = self.capture_to_make(|source| {
            Ok(Marker::new(
                id.clone(),
                source.space.id().clone(),
                base_step(source)?,
                MarkerKind::Checkpoint,
                name,
                name,
                notes,
                None,
                stamp.timestamp.clone(),
                vec![],
                Metadata::empty(),
            )?)
        })?;
        let mut ids = source.view.marker_ids().to_vec();
        ids.push(marker.id().clone());
        let next = RepositoryView::new(
            source.space.id().clone(),
            source.view.layer_heads().to_vec(),
            ids,
            source.view.release_ids().to_vec(),
            source.view.worktrees().to_vec(),
        )?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![EntityRecord::Marker(marker.clone())],
            OperationKind::CreateMarker,
            "Create Marker",
            stamp,
        )?;
        self.client().accept(&change)?;
        Ok(marker)
    }

    pub fn hide_marker(&self, id: &MarkerId) -> Result<()> {
        let source = self.state()?;
        if !source.view.marker_ids().contains(id) {
            return Err(NativeClientError::Missing("visible Marker"));
        }
        let next = RepositoryView::new(
            source.space.id().clone(),
            source.view.layer_heads().to_vec(),
            source
                .view
                .marker_ids()
                .iter()
                .filter(|m| *m != id)
                .cloned()
                .collect(),
            source.view.release_ids().to_vec(),
            source.view.worktrees().to_vec(),
        )?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![],
            OperationKind::HideMarker,
            "Hide Marker",
            MutationStamp::fresh()?,
        )?;
        self.client().accept(&change)?;
        Ok(())
    }

    /// Restore visibility of this exact immutable Marker without moving any
    /// Layer, restoring an old View, or capturing the current worktree.
    pub fn show_marker(&self, id: &MarkerId) -> Result<Marker> {
        let source = self.state()?;
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let marker = reader
            .get_marker(id)?
            .ok_or(NativeClientError::Missing("Marker"))?;
        if marker.space_id() != source.space.id()
            || !reader.object_admitted_to_space(
                &StoreObjectId::Step(marker.target_step_id().clone()),
                source.space.id(),
            )?
        {
            return Err(NativeClientError::Missing("Marker admitted to this Space"));
        }
        if source.view.marker_ids().contains(id) {
            return Ok(marker);
        }
        let mut ids = source.view.marker_ids().to_vec();
        ids.push(id.clone());
        let next = RepositoryView::new(
            source.space.id().clone(),
            source.view.layer_heads().to_vec(),
            ids,
            source.view.release_ids().to_vec(),
            source.view.worktrees().to_vec(),
        )?;
        drop(reader);
        drop(store);
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![],
            OperationKind::Restore,
            "Restore Marker visibility",
            MutationStamp::fresh()?,
        )?;
        self.client().accept(&change)?;
        Ok(marker)
    }

    pub fn create_release(&self, version: &str, notes: &str) -> Result<Release> {
        if self.releases()?.iter().any(|r| r.version() == version) {
            return Err(NativeClientError::InvalidState(
                "Release version already visible",
            ));
        }
        let stamp = MutationStamp::fresh()?;
        let id = ReleaseId::parse(format!("release:{}", uuid::Uuid::new_v4()))?;
        let (source, release) = self.capture_to_make(|source| {
            Ok(Release::new(
                id.clone(),
                source.space.id().clone(),
                base_step(source)?,
                version,
                version,
                notes,
                None,
                stamp.timestamp.clone(),
                vec![],
                Metadata::empty(),
            )?)
        })?;
        if self.releases()?.iter().any(|r| r.version() == version) {
            return Err(NativeClientError::InvalidState(
                "Release version already visible",
            ));
        }
        let mut ids = source.view.release_ids().to_vec();
        ids.push(release.id().clone());
        let next = RepositoryView::new(
            source.space.id().clone(),
            source.view.layer_heads().to_vec(),
            source.view.marker_ids().to_vec(),
            ids,
            source.view.worktrees().to_vec(),
        )?;
        let change = self.client().prepare_metadata_change(
            &source,
            next,
            vec![EntityRecord::Release(release.clone())],
            OperationKind::CreateRelease,
            "Create Release",
            stamp,
        )?;
        self.client().accept(&change)?;
        Ok(release)
    }
}

/// A Step of the history of `space`.
pub(super) fn admitted_step(
    reader: &NativeScmReader<'_>,
    space: &SpaceId,
    step: &StepId,
) -> Result<Step> {
    if !reader.object_admitted_to_space(&StoreObjectId::Step(step.clone()), space)? {
        return Err(NativeClientError::Missing("Step admitted to this Space"));
    }
    reader
        .get_step(step)?
        .ok_or(NativeClientError::Missing("Step"))
}

/// The heads of a Layer visible in `state`.
pub(super) fn layer_heads<'s>(state: &'s WorkspaceState, layer: &LayerId) -> Result<&'s [StepId]> {
    let mut layers = state.view.layer_heads().iter();
    let heads = layers.find(|heads| heads.layer_id() == layer);
    Ok(heads
        .ok_or(NativeClientError::Missing("Layer heads"))?
        .step_ids())
}

/// Whether one of `heads` is `step` or descends from it.
pub(super) fn holds_step(
    reader: &NativeScmReader<'_>,
    heads: &[StepId],
    step: &StepId,
) -> Result<bool> {
    for head in heads {
        if head == step || reader.is_step_ancestor(step, head)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn base_step(source: &WorkspaceState) -> Result<StepId> {
    let step = own_worktree(source)?.base_step_id().cloned();
    step.ok_or(NativeClientError::Missing("Worktree base Step"))
}
