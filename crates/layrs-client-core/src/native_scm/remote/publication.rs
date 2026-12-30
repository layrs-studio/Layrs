//! Shared immutable preparation and exact durable receipt completion.
use super::*;
use crate::native_scm::{references::holds_step, worktree_operations::own_worktree};
impl NativeRemote {
    /// Publishes the captured state, moving references by `mode`, or the pending
    /// request of an earlier attempt.
    pub(super) fn publish_state(
        &self,
        workspace: &NativeWorkspace,
        mode: Option<LayerMutationMode>,
    ) -> RemoteResult<SyncTransactionReceipt> {
        let mut lock = remote_lock(workspace)?;
        let state = workspace.state()?;
        let mut binding = self.binding_of(workspace, state.space.id())?;
        binding.require_cloned()?;
        if binding.pending.is_some() {
            if mode.is_none() {
                binding.require_no_pending_reference()?;
            }
            // The commit point of that attempt is already durable: its unknown
            // outcome is never reported as Cancelled.
            self.transfer_begin_commit().map_err(|error| match error {
                NativeRemoteError::Cancelled => NativeRemoteError::PublicationPending,
                other => other,
            })?;
            return self.finish_publication(workspace, &mut binding);
        }
        self.transfer_check()?;
        let (remote, request) = if self.transfer.is_none() {
            let state = captured(workspace, state)?;
            self.prepare_publication(workspace, &state, &binding, mode)?
        } else {
            require_unedited(workspace, &state)?;
            let source = Source::read(workspace, state)?;
            // Neither the lock nor a Store writer is held during the uploads.
            // The request freezes immutable history, never mutable files.
            drop(lock);
            let prepared = self.prepare_publication(workspace, &source.state, &binding, mode)?;
            self.transfer_check()?;
            lock = remote_lock(workspace)?;
            source.require_unchanged(workspace)?;
            self.transfer_begin_commit()?;
            prepared
        };
        // Candidates leave this folder at the View it received.
        if mode.is_some() {
            binding.observed = Some(remote);
        }
        binding.pending = Some(request);
        save_binding(workspace, &binding)?;
        // The lock is held until the matching receipt is recorded.
        let receipt = self.finish_publication(workspace, &mut binding);
        drop(lock);
        receipt
    }

    pub(super) fn prepare_publication(
        &self,
        workspace: &NativeWorkspace,
        state: &WorkspaceState,
        binding: &Binding,
        mode: Option<LayerMutationMode>,
    ) -> RemoteResult<(SpaceBootstrap, SyncTransactionRequest)> {
        let remote = match &binding.observed {
            _ if mode.is_none() => self.bootstrap(state.space.id())?,
            Some(observed) => {
                // The observed cursor is sealed to the account that received
                // it. Another account must receive before a request is kept.
                if self.current_principal()? != observed.principal_id {
                    return Err(NativeRemoteError::Invalid(
                        "account changed since the last receive; receive before publication",
                    ));
                }
                observed.clone()
            }
            None => self.bootstrap(state.space.id())?,
        };
        let products = super::remote_products::prepare(workspace, state, &remote)?;
        let (mut steps, mut graph) =
            GraphObjects::unpublished(workspace, state, &products, &remote)?;
        if steps.len() > MAX_TRANSACTION_STEPS {
            return Err(NativeRemoteError::Invalid(
                "this project has more than 10000 unpublished Steps, the most a publication \
                 carries: `layrs squash` makes one Step of a linear range",
            ));
        }
        let view_mutation = {
            let store = workspace.open_store()?;
            let reader = NativeScmReader::new(&store)?;
            let mutation = match mode {
                Some(mode) => moved_references(&reader, state, &steps, &remote, mode)?,
                None => None,
            };
            // The protocol has no empty transaction: with nothing new, the
            // server confirms a head that it has.
            if steps.is_empty() && products.is_empty() && mutation.is_none() {
                let mut heads = state.view.layer_heads().iter().flat_map(|h| h.step_ids());
                if let Some(head) = heads.next() {
                    steps.push(super::graph::read_step(&reader, head)?);
                }
            }
            mutation
        };
        let mut request = SyncTransactionRequest {
            protocol: SyncV3Protocol::V3,
            message_type: TransactionRequestType::Request,
            space_id: binding.space_id.clone(),
            client_id: binding.client_id.clone(),
            idempotency_key: IdempotencyKey::parse(uuid::Uuid::new_v4().to_string()).expect("UUID"),
            request_digest: ObjectId::parse(format!("blake3:{}", "0".repeat(64)))?,
            known_event_cursor: Some(remote.watermark_cursor.clone()),
            steps,
            observations: vec![],
            products,
            view_mutation,
            policy_root_mutation: None,
        };
        request.request_digest = request
            .computed_request_digest()
            .map_err(|_| NativeRemoteError::Invalid("invalid transaction"))?;
        request
            .validate_v3()
            .map_err(|_| NativeRemoteError::Invalid("invalid transaction"))?;
        // A request is kept until the server answers it with a receipt, which
        // it does not for a body it does not read.
        if serde_json::to_vec(&request)?.len() > MAX_TRANSACTION_BYTES {
            return Err(NativeRemoteError::Invalid(
                "the unpublished Steps take more than 16 MiB, the most a server reads at once: \
                 `layrs squash` makes one Step of a linear range",
            ));
        }
        for objects in graph.uploads()? {
            self.upload_missing(binding, workspace, &mut graph, &objects)?;
        }
        Ok((remote, request))
    }
    pub(super) fn finish_publication(
        &self,
        workspace: &NativeWorkspace,
        binding: &mut Binding,
    ) -> RemoteResult<SyncTransactionReceipt> {
        let request = binding.pending.as_ref().expect("pending persisted");
        if request.policy_root_mutation.is_some() {
            return Err(NativeRemoteError::Invalid(
                "retry the exact policy preview before ordinary publication",
            ));
        }
        if !request.observations.is_empty()
            && request.steps.is_empty()
            && request.products.is_empty()
            && request.view_mutation.is_none()
        {
            return Err(NativeRemoteError::Invalid(
                "retry the exact observation request before ordinary publication",
            ));
        }
        let receipt = self.transact(request)?;
        let applied = receipt.view_result.as_ref();
        let applied = applied.filter(|_| receipt.status == ReceiptStatus::Applied);
        if let (Some(result), Some(observed)) = (applied, &binding.observed) {
            let view = self.applied_view(binding, observed, request, result)?;
            let mut observed = observed.clone();
            super::remote_products::apply_projections(&mut observed, &request.products);
            observe_applied(&mut observed, view, &receipt, result.new_generation);
            binding.observed = Some(observed);
        }
        binding.pending = None;
        binding.last_receipt = Some(receipt.clone());
        save_binding(workspace, binding)?;
        Ok(receipt)
    }
    /// The View that `result` names: the observed one with the references of
    /// `request`. An Integrate may apply on a View this client never observed;
    /// its result cannot be rebuilt here, so that exact View is fetched.
    fn applied_view(
        &self,
        binding: &Binding,
        observed: &SpaceBootstrap,
        request: &SyncTransactionRequest,
        result: &RepositoryViewResult,
    ) -> RemoteResult<RepositoryView> {
        let proposed = match request.view_mutation.as_ref().map(|m| &m.proposed_view) {
            Some(ProposedRepositoryView::Inline { view }) => view,
            _ => {
                return Err(NativeRemoteError::Invalid(
                    "publication journal requires inline View",
                ));
            }
        };
        let changed = result
            .layer_results
            .iter()
            .map(|layer| LayerHeadSet::new(layer.layer_id.clone(), layer.resulting_heads.clone()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let before = &observed.current_repository_view;
        let view = if result.old_repository_view_id == before.repository_view_id
            && result.old_generation == observed.current_repository_view_generation
        {
            let mut heads = before.record.layer_heads().to_vec();
            heads.retain(|old| changed.iter().all(|new| new.layer_id() != old.layer_id()));
            heads.extend(changed);
            RepositoryView::new(
                observed.space_id.clone(),
                heads,
                union(before.record.marker_ids(), proposed.marker_ids()),
                union(before.record.release_ids(), proposed.release_ids()),
                vec![],
            )?
        } else {
            let view = self.receipt_view(binding, &result.new_repository_view_id)?;
            // The server keeps every current reference and adds the proposed
            // ones; mutated Layers hold the receipt's heads.
            if view.space_id() != &observed.space_id
                || !contains_all(view.layer_heads(), &changed)
                || !contains_all(view.marker_ids(), proposed.marker_ids())
                || !contains_all(view.release_ids(), proposed.release_ids())
            {
                return Err(NativeRemoteError::Invalid(
                    "receipt resulting View contradicts the request",
                ));
            }
            view
        };
        if view.id() != &result.new_repository_view_id {
            return Err(NativeRemoteError::Invalid(
                "receipt resulting View identity mismatch",
            ));
        }
        Ok(view)
    }
    /// Fetches the View a receipt names under that View's own authorization
    /// root. The download verifies its content identity before it is returned.
    fn receipt_view(
        &self,
        binding: &Binding,
        id: &RepositoryViewId,
    ) -> RemoteResult<RepositoryView> {
        let mut view = None;
        self.fetch_visit(
            binding,
            FetchClaim::Object {
                object: ObjectReference {
                    kind: ObjectKind::RepositoryView,
                    object_id: ObjectId::parse(id.as_str())?,
                },
                root: AuthorizationRoot::RepositoryView {
                    repository_view_id: id.clone(),
                },
                repo_path: Nullable::null(),
            },
            |object| match object {
                CanonicalObject::RepositoryView(record) if view.is_none() => {
                    view = Some(record);
                    Ok(())
                }
                _ => Err(NativeRemoteError::Invalid(
                    "receipt View fetch returned another object",
                )),
            },
        )?;
        view.ok_or(NativeRemoteError::Invalid(
            "receipt View fetch returned no object",
        ))
    }
}

/// The references of `state`, unless they are those of the server already.
/// Those that another folder of this Store published since are kept: none is
/// removed, and no Layer is moved back to where this folder last saw it. The
/// server has none of the Steps `unpublished`: a Layer that ends at one is not
/// behind.
fn moved_references(
    reader: &NativeScmReader<'_>,
    state: &WorkspaceState,
    unpublished: &[Step],
    remote: &SpaceBootstrap,
    mode: LayerMutationMode,
) -> RemoteResult<Option<RepositoryViewMutation>> {
    let active = own_worktree(state)?.active_layer_id();
    let current = &remote.current_repository_view;
    let mut layer_heads = state.view.layer_heads().to_vec();
    for served in current.record.layer_heads() {
        let mut ours = layer_heads.iter_mut();
        match ours.find(|ours| ours.layer_id() == served.layer_id()) {
            None => layer_heads.push(served.clone()),
            Some(ours) => {
                let new = |step: &Step| ours.step_ids().contains(step.id());
                if Some(ours.layer_id()) != active
                    && !unpublished.iter().any(new)
                    && includes(reader, served, ours)?
                {
                    *ours = served.clone();
                }
            }
        }
    }
    let view = RepositoryView::new(
        state.space.id().clone(),
        layer_heads,
        union(state.view.marker_ids(), current.record.marker_ids()),
        union(state.view.release_ids(), current.record.release_ids()),
        vec![],
    )?;
    if view.id() == current.record.id() {
        return Ok(None);
    }
    let moved = view
        .layer_heads()
        .iter()
        .filter(|heads| !current.record.layer_heads().contains(heads));
    let layer_mutations = moved
        .map(|heads| LayerMutationIntent {
            layer_id: heads.layer_id().clone(),
            mode,
            decision_product_object_id: None,
        })
        .collect();
    Ok(Some(RepositoryViewMutation {
        mutation_id: MutationId::parse(format!("mutation:{}", uuid::Uuid::new_v4())).expect("UUID"),
        expected_current_view_id: current.repository_view_id.clone(),
        expected_generation: remote.current_repository_view_generation,
        proposed_view: ProposedRepositoryView::Inline { view },
        layer_mutations,
        expected_policy_version_object_ids: captured_policy_version_object_ids(
            &remote.current_policy_set.record,
        )
        .map_err(|_| NativeRemoteError::Invalid("invalid policies"))?,
    }))
}

/// Whether every head of `earlier` is one of `later`, or an ancestor of one.
fn includes(
    reader: &NativeScmReader<'_>,
    later: &LayerHeadSet,
    earlier: &LayerHeadSet,
) -> RemoteResult<bool> {
    for head in earlier.step_ids() {
        if !holds_step(reader, later.step_ids(), head)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Moves `observed` to the state that `receipt` left on the server.
fn observe_applied(
    observed: &mut SpaceBootstrap,
    view: RepositoryView,
    receipt: &SyncTransactionReceipt,
    generation: u64,
) {
    let roots = &mut observed.product_roots;
    roots.extend(receipt.accepted_products.iter().cloned());
    roots.sort();
    roots.dedup();
    for heads in view.layer_heads() {
        let mut layers = observed.layers.iter_mut();
        if let Some(layer) = layers.find(|layer| layer.record.id() == heads.layer_id()) {
            layer.head_step_ids = heads.step_ids().to_vec();
        }
    }
    observed.current_repository_view = RepositoryViewProjection {
        repository_view_id: view.id().clone(),
        record: view,
    };
    observed.current_repository_view_generation = generation;
    if let Some(cursor) = receipt.event_cursor.as_ref() {
        observed.watermark_cursor = cursor.clone();
    }
    if let Some(sequence) = receipt.last_event_sequence.as_ref() {
        observed.watermark_sequence = *sequence;
    }
}

fn contains_all<T: PartialEq>(all: &[T], some: &[T]) -> bool {
    some.iter().all(|item| all.contains(item))
}

/// Reqwest reads on its own body worker. Bound each read and observe the same
/// atomic token; cancellation of a blocked response is reported on return too.
pub(super) struct UploadReader {
    bytes: std::io::Cursor<Vec<u8>>,
    control: NativeTransferControl,
}
impl UploadReader {
    pub(super) fn new(bytes: Vec<u8>, control: NativeTransferControl) -> Self {
        Self {
            bytes: std::io::Cursor::new(bytes),
            control,
        }
    }
}
impl Read for UploadReader {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        self.control
            .check()
            .map_err(|_| std::io::Error::other("native upload cancelled"))?;
        let count = output.len().min(64 * 1024);
        self.bytes.read(&mut output[..count])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upload_reads_are_bounded_and_stop_without_consuming_more_bytes() {
        let control = NativeTransferControl::new();
        let mut reader = UploadReader::new(vec![42; 128 * 1024], control.clone());
        let mut output = vec![0; 256 * 1024];
        assert_eq!(reader.read(&mut output).unwrap(), 64 * 1024);
        assert_eq!(&output[..64 * 1024], vec![42; 64 * 1024]);
        control.request_cancel();
        assert!(reader.read(&mut output).is_err());
        assert_eq!(reader.bytes.position(), 64 * 1024);
    }
    #[test]
    fn an_unknown_durable_publication_has_a_distinct_error_code() {
        assert_eq!(
            NativeRemoteError::PublicationPending.code(),
            "publication_pending"
        );
        assert_ne!(
            NativeRemoteError::PublicationPending.code(),
            NativeRemoteError::Cancelled.code()
        );
    }
}
