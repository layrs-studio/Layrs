use super::*;
use layrs_core::scm::{SpaceId, StepId, TreeId};
impl PgPathPatchService {
    /// The transaction that `patch` asks for, recorded under `identity`. A
    /// candidate leaves the View where it is, `intent` says so.
    pub(super) async fn prepare_request(
        &self,
        patch: &ScopedPathPatchRequest,
        identity: PatchIdentity,
        intent: ScopedPathPatchIntent,
    ) -> V3StoreResult<(SyncTransactionRequest, ScopedPatch, Vec<Tree>)> {
        let step: Step = self.canonical_record("SELECT s.canonical_record_jcs FROM steps s JOIN space_steps ss ON ss.step_id=s.step_id WHERE ss.space_id=$1 AND s.step_id=$2", patch, patch.base_step_id.as_str()).await?;
        if step.id() != &patch.base_step_id || step.root_tree_id() != &patch.base_root_tree_id {
            return Err(V3StoreError::IdentityMismatch);
        }
        let before = self.base_view(patch).await?;
        let policy: PolicySet = self.canonical_record("SELECT canonical_record_jcs FROM policy_sets WHERE space_id=$1 AND policy_set_id=$2", patch, patch.expected_policy_set_id.as_str()).await?;
        policy.validate_v3().map_err(invalid)?;
        if policy.policy_set_id != patch.expected_policy_set_id || policy.space_id != patch.space_id
        {
            return Err(V3StoreError::IdentityMismatch);
        }
        let trees = self.trees_above(patch).await?;
        let patched = rebuild_path_patch(step.root_tree_id(), &patch.changes, &mut |id| {
            trees.get(id).cloned().ok_or(V3StoreError::NotFound)
        })?;
        let next =
            Step::new(vec![patch.base_step_id.clone()], patched.root_tree_id).map_err(invalid)?;
        let view_mutation = match intent {
            ScopedPathPatchIntent::Candidate => None,
            ScopedPathPatchIntent::Advance => Some(advance(patch, &before, &policy, next.id())?),
        };
        let mut request = SyncTransactionRequest {
            protocol: SyncV3Protocol::V3,
            message_type: TransactionRequestType::Request,
            space_id: patch.space_id.clone(),
            client_id: identity.client_id.clone(),
            idempotency_key: identity.idempotency_key.clone(),
            request_digest: patch.request_digest.clone(),
            known_event_cursor: None,
            steps: vec![next],
            observations: vec![],
            products: vec![],
            policy_root_mutation: None,
            view_mutation,
        };
        request.request_digest = request.computed_request_digest().map_err(invalid)?;
        let scope = ScopedPatch {
            source: patch.clone(),
            identity,
            root: step.root_tree_id().clone(),
            transaction_digest: request.request_digest.clone(),
            candidate_id: (intent == ScopedPathPatchIntent::Candidate)
                .then(|| format!("candidate:{}", &patch.request_digest.as_str()[7..])),
            integration: None,
        };
        Ok((request, scope, patched.regenerated_trees))
    }

    /// The record `id` that `query` finds in the Space of `patch`.
    async fn canonical_record<T: serde::de::DeserializeOwned>(
        &self,
        query: &'static str,
        patch: &ScopedPathPatchRequest,
        id: &str,
    ) -> V3StoreResult<T> {
        let record: Option<String> = sqlx::query_scalar(query)
            .bind(patch.space_id.as_str())
            .bind(id)
            .fetch_optional(self.repository.pool())
            .await?;
        serde_json::from_str(&record.ok_or(V3StoreError::NotFound)?).map_err(invalid)
    }

    /// The View the patch expects, whose Layer has the base as its only head.
    async fn base_view(&self, patch: &ScopedPathPatchRequest) -> V3StoreResult<RepositoryView> {
        let view: RepositoryView = self.canonical_record("SELECT canonical_record_jcs FROM repository_views WHERE space_id=$1 AND repository_view_id=$2", patch, patch.expected_repository_view_id.as_str()).await?;
        let mut heads = view.layer_heads().iter();
        let heads = heads.find(|heads| heads.layer_id() == &patch.layer_id);
        if view.id() != &patch.expected_repository_view_id
            || view.space_id() != &patch.space_id
            || !view.worktrees().is_empty()
            || heads.map(LayerHeadSet::step_ids) != Some(std::slice::from_ref(&patch.base_step_id))
        {
            return Err(invalid("patch requires the exact single base head"));
        }
        Ok(view)
    }

    /// The Trees from the base root down to each changed path, as far as the
    /// base has it.
    async fn trees_above(
        &self,
        patch: &ScopedPathPatchRequest,
    ) -> V3StoreResult<BTreeMap<TreeId, Tree>> {
        let mut trees = BTreeMap::new();
        let mut room = MAX_OBJECT_BYTES;
        for change in &patch.changes {
            let mut id = patch.base_root_tree_id.clone();
            for part in change.path.as_str().split('/') {
                if !trees.contains_key(&id) {
                    if trees.len() >= 16_384 {
                        return Err(invalid("patch metadata exceeds Tree limit"));
                    }
                    let tree = self.tree(&patch.space_id, &id, &mut room).await?;
                    trees.insert(id.clone(), tree);
                }
                let mut entries = trees[&id].entries().iter();
                match entries.find(|entry| entry.name().as_str() == part) {
                    Some(entry) => match entry.target() {
                        TreeEntryTarget::Tree { tree_id } => id = tree_id.clone(),
                        _ => break,
                    },
                    None => break,
                }
            }
        }
        Ok(trees)
    }

    /// Reads one Tree, no larger than `room`, and takes its bytes from it.
    async fn tree(&self, space: &SpaceId, id: &TreeId, room: &mut u64) -> V3StoreResult<Tree> {
        let object = ObjectId::parse(id.as_str()).map_err(invalid)?;
        let descriptor = load_space_descriptor(self.repository.pool(), space, &object).await?;
        let left = room.checked_sub(descriptor.canonical_byte_len);
        let (ObjectKind::Tree, Some(left)) = (descriptor.kind, left) else {
            return Err(invalid("invalid or oversized patch metadata"));
        };
        *room = left;
        let cas = self.repository.cas();
        let bytes = read_canonical_object(cas.as_ref(), &descriptor, MAX_OBJECT_BYTES).await?;
        let tree: Tree = serde_json::from_slice(&bytes).map_err(invalid)?;
        if tree.id() != id {
            return Err(V3StoreError::IdentityMismatch);
        }
        Ok(tree)
    }
}

/// Moves the Layer of the patch, and nothing else of `before`, to `next`.
fn advance(
    patch: &ScopedPathPatchRequest,
    before: &RepositoryView,
    policy: &PolicySet,
    next: &StepId,
) -> V3StoreResult<RepositoryViewMutation> {
    let mut heads = before.layer_heads().to_vec();
    for head in &mut heads {
        if head.layer_id() == &patch.layer_id {
            *head =
                LayerHeadSet::new(patch.layer_id.clone(), vec![next.clone()]).map_err(invalid)?;
        }
    }
    let view = RepositoryView::new(
        patch.space_id.clone(),
        heads,
        before.marker_ids().to_vec(),
        before.release_ids().to_vec(),
        vec![],
    )
    .map_err(invalid)?;
    let id = format!(
        "mutation:path-patch-{}",
        &patch.request_digest.as_str()[7..]
    );
    Ok(RepositoryViewMutation {
        mutation_id: MutationId::parse(id).map_err(invalid)?,
        expected_current_view_id: patch.expected_repository_view_id.clone(),
        expected_generation: patch.expected_generation,
        proposed_view: ProposedRepositoryView::Inline { view },
        layer_mutations: vec![LayerMutationIntent {
            layer_id: patch.layer_id.clone(),
            mode: LayerMutationMode::Advance,
            decision_product_object_id: None,
        }],
        expected_policy_version_object_ids: captured_policy_version_object_ids(policy)
            .map_err(invalid)?,
    })
}
