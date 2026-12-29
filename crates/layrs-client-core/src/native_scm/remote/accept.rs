//! Accepts a downloaded state of the server. One Operation joins its heads and
//! references to the local ones, and moves the checkout when one head tells where.
use super::graph::verify_files;
use super::*;
use crate::native_scm::restore_projection;
use crate::native_scm::worktree_operations::{own_worktree, ready_on, waiting, Frontier};
use layrs_graph::scm::Ancestry;
use layrs_store::scm::SpaceObjectAdmission;
use layrs_store_local::scm_v1::checkout::{
    projection_tree_id, CheckoutProjectionContent, CheckoutProjectionEntry,
};
use layrs_store_local::scm_v1::materialize::{
    apply_checkout, CheckoutSources, FileSource, MaterializationFaults,
};
use layrs_store_local::scm_v1::NativeStoreOpen;

/// What the server has, and the local state that receives it.
pub(super) struct Reception<'a> {
    pub(super) workspace: &'a NativeWorkspace,
    pub(super) source: &'a WorkspaceState,
    pub(super) remote: &'a SpaceBootstrap,
    pub(super) graph: &'a GraphObjects,
    pub(super) clone_pending: bool,
}

type ChunkLengths = Vec<(ChunkId, u64)>;

/// One acceptance, ready to be written.
struct Accepted {
    report: ReceiveReport,
    batch: WriteBatch,
    chunks: ChunkLengths,
    checkout: Option<CheckoutMove>,
}

/// The files of a checkout, before and after.
struct CheckoutMove {
    before: Vec<CheckoutProjectionEntry>,
    after: Vec<CheckoutProjectionEntry>,
}

impl NativeRemote {
    pub(super) fn accept_remote(
        &self,
        reception: &Reception,
        faults: &dyn MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        let Some(accepted) = reception.prepare(self)? else {
            return Ok(unchanged::report(reception.source));
        };
        reception.write(&accepted, faults)?;
        Ok(accepted.report)
    }
}

impl Reception<'_> {
    /// Nothing when the local state has all of it already.
    fn prepare(&self, server: &NativeRemote) -> RemoteResult<Option<Accepted>> {
        let source = self.source;
        let space = source.space.id();
        // The Store admits what the graph leaves out.
        let store = self.workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let frontier = Frontier::read(&reader, source)?;
        let heads = self.joined_heads(&reader)?;
        let (worktree, files) = self.moved_worktree(&reader, &heads)?;
        let view = self.joined_view(heads, worktree)?;
        if self.clone_pending
            && source.operation.kind() != OperationKind::Initialize
            && source.view.layer_heads() != view.layer_heads()
        {
            return Err(NativeRemoteError::Invalid(
                "interrupted clone has acquired local changes",
            ));
        }
        if view.id() == source.view.id() && !self.has_new_product(&reader)? {
            return Ok(None);
        }
        let stamp = MutationStamp::fresh()?;
        let operation = Operation::new(
            stamp.operation_id.clone(),
            space.clone(),
            vec![source.operation.id().clone()],
            view.id().clone(),
            OperationKind::ReceiveRemoteState,
            "Receive native remote state",
            vec![],
            None,
            None,
            stamp.timestamp,
            server.receive_metadata(
                self.workspace,
                source,
                &stamp.operation_id,
                view.id(),
                self.remote,
            )?,
        )?;
        let (mut objects, chunks) = self.new_objects(&reader)?;
        objects.push(CanonicalObject::RepositoryView(view.clone()));
        let mut admissions = prepare::admissions(space, &objects);
        admissions.extend(chunks.iter().map(|(id, _)| {
            SpaceObjectAdmission::new(space.clone(), StoreObjectId::ChunkRaw(id.clone()))
        }));
        let mut entities = vec![EntityRecord::Operation(operation.clone())];
        entities.extend(self.new_records(&reader)?);
        let moves = frontier.advance(&view, operation.id())?;
        let checkout = files
            .map(|after| self.checkout_move(&store, &reader, after))
            .transpose()?;
        Ok(Some(Accepted {
            report: ReceiveReport {
                operation_id: operation.id().clone(),
                divergent: source::is_divergent(view.layer_heads()),
                materialized: checkout.is_some(),
            },
            batch: WriteBatch::new(stamp.transaction_id, objects, entities, admissions, moves)?,
            chunks,
            checkout,
        }))
    }

    /// The local heads and those of the server, without the ancestors of others.
    fn joined_heads(&self, reader: &NativeScmReader) -> RemoteResult<Vec<LayerHeadSet>> {
        let mut heads: BTreeMap<LayerId, BTreeSet<StepId>> = BTreeMap::new();
        if !self.clone_pending {
            for h in self.source.view.layer_heads() {
                heads.insert(h.layer_id().clone(), h.step_ids().iter().cloned().collect());
            }
        } else if receive::is_empty_project(self.remote) {
            // Retain the deterministic empty genesis created by prepare_initialize
            // as an unpublished local head. Without it, the checkout has a base
            // Step outside its Layer heads and the first Capture cannot proceed.
            // Reconstruct only that head, so that an interrupted clone is still
            // refused once it has local changes. No remote mutation occurs.
            let genesis = Step::new(vec![], Tree::new(vec![])?.id().clone())?;
            heads.insert(
                self.remote.layers[0].record.id().clone(),
                BTreeSet::from([genesis.id().clone()]),
            );
        }
        for h in self.remote.current_repository_view.record.layer_heads() {
            heads
                .entry(h.layer_id().clone())
                .or_default()
                .extend(h.step_ids().iter().cloned());
        }
        let parents_of = |id: &StepId| {
            let step = self.graph.step(id, Some(reader))?;
            RemoteResult::Ok(step.parent_step_ids().to_vec())
        };
        heads
            .into_iter()
            .map(|(layer, steps)| {
                let ancestry = Ancestry::read(&Vec::from_iter(steps), parents_of)?;
                Ok(LayerHeadSet::new(layer, ancestry.maximal())?)
            })
            .collect()
    }

    /// The state of the own Worktree among `heads`, with the files it moves to.
    /// It stays where it is while its Layer has several heads; on a head with
    /// conflicts it keeps its files and waits for their resolution.
    fn moved_worktree(
        &self,
        reader: &NativeScmReader,
        heads: &[LayerHeadSet],
    ) -> RemoteResult<(WorktreeViewState, Option<Vec<CheckoutProjectionEntry>>)> {
        let own = own_worktree(self.source)?;
        let own_heads = heads
            .iter()
            .find(|heads| Some(heads.layer_id()) == own.active_layer_id());
        let Some((layer, [step])) = own_heads.map(|h| (h.layer_id(), h.step_ids())) else {
            return Ok((own.clone(), None));
        };
        if self.graph.has_conflicts(step, Some(reader))? {
            return Ok((waiting(own), None));
        }
        if own.base_step_id() == Some(step) {
            return Ok((own.clone(), None));
        }
        let files = self.graph.projection(step, Some(reader))?;
        let tree = projection_tree_id(&files)?;
        Ok((ready_on(self.source, layer, step, &tree), Some(files)))
    }

    fn joined_view(
        &self,
        heads: Vec<LayerHeadSet>,
        worktree: WorktreeViewState,
    ) -> RemoteResult<RepositoryView> {
        let (ours, theirs) = (&self.source.view, &self.remote.current_repository_view);
        let mut worktrees = ours.worktrees().to_vec();
        worktrees.retain(|state| state.worktree_id() != worktree.worktree_id());
        worktrees.push(worktree);
        Ok(RepositoryView::new(
            self.source.space.id().clone(),
            heads,
            union(ours.marker_ids(), theirs.record.marker_ids()),
            union(ours.release_ids(), theirs.record.release_ids()),
            worktrees,
        )?)
    }

    fn has_new_product(&self, reader: &NativeScmReader) -> RemoteResult<bool> {
        for object in self.graph.objects.values() {
            if let CanonicalObject::Product(product) = object {
                if reader.get_product(product.id())?.is_none() {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn new_records(&self, reader: &NativeScmReader) -> RemoteResult<Vec<EntityRecord>> {
        let mut records = Vec::new();
        for layer in &self.remote.layers {
            if is_new(reader.get_layer(layer.record.id())?, &layer.record)? {
                records.push(EntityRecord::Layer(layer.record.clone()));
            }
        }
        for marker in &self.remote.markers {
            if is_new(reader.get_marker(marker.record.id())?, &marker.record)? {
                records.push(EntityRecord::Marker(marker.record.clone()));
            }
        }
        for release in &self.remote.releases {
            if is_new(reader.get_release(release.record.id())?, &release.record)? {
                records.push(EntityRecord::Release(release.record.clone()));
            }
        }
        Ok(records)
    }

    /// The objects and the chunks to store. As for a capture, what this Space
    /// admits is not stored again, nor are Files this Store has in another form.
    fn new_objects(
        &self,
        reader: &NativeScmReader,
    ) -> RemoteResult<(Vec<CanonicalObject>, ChunkLengths)> {
        let space = self.source.space.id();
        let held = |id: &StoreObjectId| reader.object_admitted_metadata(id, space);
        let mut received = Vec::new();
        for (id, object) in &self.graph.objects {
            if !matches!(object, CanonicalObject::Step(_)) || !held(id)? {
                received.push(object.clone());
            }
        }
        let received = prepare::new_objects(reader, space, received)?;
        let mut chunks = Vec::new();
        for (id, length) in self.graph.chunk_descriptors() {
            if !received.redundant_chunks.contains(&id)
                && !held(&StoreObjectId::ChunkRaw(id.clone()))?
            {
                chunks.push((id, length));
            }
        }
        Ok((received.in_one_form(), chunks))
    }

    fn checkout_move(
        &self,
        store: &NativeStoreOpen,
        reader: &NativeScmReader,
        after: Vec<CheckoutProjectionEntry>,
    ) -> RemoteResult<CheckoutMove> {
        let base = own_worktree(self.source)?
            .base_step_id()
            .ok_or(NativeRemoteError::Invalid("missing Worktree base"))?;
        let before =
            self.workspace
                .read_step_projection_with(store, self.source.space.id(), base)?;
        verify_stored_targets(reader, self.graph, &before, &after)?;
        Ok(CheckoutMove { before, after })
    }

    fn write(&self, accepted: &Accepted, faults: &dyn MaterializationFaults) -> RemoteResult<()> {
        let Some(checkout) = &accepted.checkout else {
            let mut repository = self.workspace.client.repository();
            repository.apply_batch_with_chunks(&accepted.batch, &accepted.chunks, |id| {
                self.graph.read_chunk(id)
            })?;
            return Ok(());
        };
        let CheckoutMove { before, after } = checkout;
        // Every target byte is proven while staging; the Store copy of each
        // displaced base file must be intact before the journal, or its backup
        // would be the only copy.
        self.workspace.verify_displaced_content(before, after)?;
        let files: BTreeMap<_, _> = after.iter().map(|e| (e.path.as_str(), e)).collect();
        let stored = restore_projection::SharedStagingStore::new(|| self.workspace.open_store());
        let mut write_file = |path: &str, output: &mut dyn std::io::Write| {
            let entry = *files
                .get(path)
                .ok_or_else(|| std::io::Error::other("missing prepared checkout file"))?;
            match &entry.content {
                CheckoutProjectionContent::File { file_id, .. } if self.graph.has_file(file_id) => {
                    let written = self.graph.write_file(file_id, output);
                    written.map(|_| ()).map_err(std::io::Error::other)
                }
                _ => stored.with_reader(|reader| {
                    restore_projection::write_files(
                        reader,
                        &[],
                        None,
                        &[entry],
                        &mut |_, content| content(&mut *output),
                    )
                }),
            }
        };
        let mut end_staging = || stored.end();
        let mut sources = CheckoutSources {
            files: FileSource::Single(&mut write_file),
            chunks: &accepted.chunks,
            read_chunk: &mut |id| self.graph.read_chunk(id),
            end_staging: Some(&mut end_staging),
            session: None,
        };
        apply_checkout(
            &self.workspace.checkout_target(),
            before,
            after,
            &accepted.batch,
            None,
            faults,
            &mut sources,
        )?;
        Ok(())
    }
}

/// Whether the Store lacks `record`. A record never changes: another one under
/// its identity is refused.
fn is_new<T: PartialEq>(held: Option<T>, record: &T) -> RemoteResult<bool> {
    if held.as_ref().is_some_and(|held| held != record) {
        return Err(NativeRemoteError::Invalid(
            "remote record differs from the immutable local one",
        ));
    }
    Ok(held.is_none())
}

/// Refuses a checkout to which a damaged Store copy would be written. The files
/// of `graph` were verified when they arrived.
fn verify_stored_targets(
    reader: &NativeScmReader,
    graph: &GraphObjects,
    before: &[CheckoutProjectionEntry],
    after: &[CheckoutProjectionEntry],
) -> RemoteResult<()> {
    let unchanged: BTreeMap<_, _> = before.iter().map(|e| (&e.path, &e.content)).collect();
    let written = after
        .iter()
        .filter(|entry| unchanged.get(&entry.path) != Some(&&entry.content));
    let files: BTreeSet<_> = written
        .filter_map(|entry| match &entry.content {
            CheckoutProjectionContent::File { file_id, .. } => Some(file_id),
            CheckoutProjectionContent::Symlink { .. } => None,
        })
        .filter(|id| !graph.has_file(id))
        .collect();
    verify_files(reader, files)
}
