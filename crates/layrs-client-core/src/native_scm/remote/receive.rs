//! Download, validate and accept native remote state.
use super::download::local::Admitted;
use super::*;
pub(super) fn require_complete_access(bootstrap: &SpaceBootstrap) -> RemoteResult<()> {
    if bootstrap.content_access.is_some() {
        return Err(NativeRemoteError::ContentRestricted);
    }
    Ok(())
}

// Web creation provisions a base Layer before the first capture. Recognize only
// that empty shape; a missing base head in an established graph is not an empty
// project and must not silently discard remote history.
fn is_empty_project(bootstrap: &SpaceBootstrap) -> bool {
    let [layer] = bootstrap.layers.as_slice() else {
        return false;
    };
    let view = &bootstrap.current_repository_view.record;
    let [heads] = view.layer_heads() else {
        return false;
    };
    bootstrap.current_repository_view_generation == 0
        && layer.record.kind() == LayerKind::Base
        && layer.record.parent_layer_ids().is_empty()
        && layer.head_step_ids.is_empty()
        && heads.layer_id() == layer.record.id()
        && heads.step_ids().is_empty()
        && bootstrap.graph_root_step_ids.is_empty()
        && bootstrap.markers.is_empty()
        && bootstrap.releases.is_empty()
        && view.marker_ids().is_empty()
        && view.release_ids().is_empty()
        && view.worktrees().is_empty()
        && bootstrap
            .product_roots
            .iter()
            .all(|root| matches!(root, ProductRoot::Layer { .. } | ProductRoot::Policy { .. }))
}

/// What a Step places at a path, which is empty for its root Tree.
struct Placed {
    step: StepId,
    path: String,
    target: TreeEntryTarget,
    /// Trees above it.
    depth: usize,
}
impl Placed {
    fn child(&self, path: String, target: TreeEntryTarget) -> Self {
        Self {
            step: self.step.clone(),
            path,
            depth: self.depth + usize::from(target.tree_id().is_some()),
            target,
        }
    }
    fn claim(&self) -> RemoteResult<FetchClaim> {
        let root = AuthorizationRoot::Step {
            step_id: self.step.clone(),
        };
        let (kind, id) = match &self.target {
            TreeEntryTarget::File { file_id } => {
                return Ok(FetchClaim::File {
                    file_id: file_id.clone(),
                    preferred_manifest_ids: vec![],
                    root,
                    repo_path: RepoPath::parse(self.path.as_str())?,
                })
            }
            TreeEntryTarget::Tree { tree_id } => (ObjectKind::Tree, tree_id.as_str()),
            TreeEntryTarget::Conflict { conflict_id } => {
                (ObjectKind::Conflict, conflict_id.as_str())
            }
            TreeEntryTarget::Symlink { symlink_id } => (ObjectKind::Symlink, symlink_id.as_str()),
            TreeEntryTarget::Tombstone { tombstone_id } => {
                (ObjectKind::Tombstone, tombstone_id.as_str())
            }
        };
        object_claim(kind, id, root, &self.path)
    }
}
fn object_claim(
    kind: ObjectKind,
    id: &str,
    root: AuthorizationRoot,
    path: &str,
) -> RemoteResult<FetchClaim> {
    Ok(FetchClaim::Object {
        object: ObjectReference {
            kind,
            object_id: ObjectId::parse(id)?,
        },
        root,
        repo_path: match path {
            "" => Nullable::null(),
            path => Nullable::some(RepoPath::parse(path)?),
        },
    })
}

impl NativeRemote {
    /// Download rooted history, preserve concurrent heads, and record a local
    /// ReceiveRemoteState Operation. Only an unambiguous head is materialized.
    pub fn receive(&self, workspace: &NativeWorkspace) -> RemoteResult<ReceiveReport> {
        self.receive_with_faults(workspace, &scm_v1::materialize::NoMaterializationFaults)
    }
    /// Recovery test seam; faults cannot bypass native journal or CAS checks.
    pub fn receive_with_faults(
        &self,
        workspace: &NativeWorkspace,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        if self.transfer.is_some() {
            return self.receive_controlled(workspace, faults);
        }
        let _lock = remote_lock(workspace)?;
        let mut binding = self.binding(workspace)?;
        if binding.pending.is_some() {
            return Err(NativeRemoteError::Invalid(
                "retry pending publication before receive",
            ));
        }
        // Authorization precedes even an implicit local Capture or a cache shortcut.
        let mut bootstrap = self.bootstrap(workspace.state()?.space.id())?;
        require_complete_access(&bootstrap)?;
        // A divergent checkout can still receive metadata, but dirty files must
        // not be claimed by an arbitrary head. Require explicit local resolution.
        let state = workspace.state()?;
        let divergent = state
            .view
            .layer_heads()
            .iter()
            .any(|h| h.step_ids().len() > 1)
            || state.view.worktrees().iter().any(|w| {
                w.worktree_id() == workspace.worktree_id()
                    && w.status() == WorktreeStatus::Conflicted
            });
        if divergent {
            if projection_dirty(workspace, &state)? {
                return Err(NativeRemoteError::Invalid(
                    "resolve or preserve dirty divergent checkout before receive",
                ));
            }
        } else {
            workspace.capture()?;
        }
        let source = workspace.state()?;
        self.finish_admitted_clone(workspace, &source, &mut binding)?;
        if self.unchanged_candidate(workspace, &source, &binding, &bootstrap)? {
            let refreshed = self.bootstrap(source.space.id())?;
            require_complete_access(&refreshed)?;
            if refreshed == bootstrap {
                self.verify_unchanged_checkout(workspace, &source)?;
                self.sync_project_lenses(workspace)?;
                return Ok(unchanged::report(&source));
            }
            bootstrap = refreshed;
        }
        let graph = self.download_graph_from_store(&binding, &bootstrap, Some(workspace))?;
        let report = self.accept_remote(
            workspace,
            &source,
            &bootstrap,
            graph,
            binding.clone_pending,
            faults,
        )?;
        binding.clone_pending = false;
        binding.observed = Some(bootstrap);
        save_binding(workspace, &binding)?;
        self.sync_project_lenses(workspace)?;
        Ok(report)
    }
    /// Creates a distinct local Store/Worktree; remote Space/Layer identities are
    /// retained. The target must be an existing, empty directory.
    pub fn clone_into(
        &self,
        root: impl AsRef<Path>,
        space: &SpaceId,
        name: &str,
    ) -> RemoteResult<NativeWorkspace> {
        self.transfer_check()?;
        let root = std::path::absolute(root)?;
        if std::fs::read_dir(&root)?.next().is_some() {
            return Err(NativeRemoteError::Invalid("clone target must be empty"));
        }
        let bootstrap = self.bootstrap(space)?;
        require_complete_access(&bootstrap)?;
        let bases: Vec<_> = bootstrap
            .layers
            .iter()
            .filter(|p| {
                p.record.kind() == LayerKind::Base && p.record.parent_layer_ids().is_empty()
            })
            .collect();
        if bases.len() != 1 || (bases[0].head_step_ids.len() != 1 && !is_empty_project(&bootstrap))
        {
            return Err(NativeRemoteError::Invalid(
                "clone requires a unique base Layer with one head or an empty project",
            ));
        }
        let mut binding = Binding {
            origin: self.origin.to_string(),
            space_id: space.clone(),
            client_id: ClientId::parse(format!("client:{}", uuid::Uuid::new_v4())).expect("UUID"),
            clone_pending: true,
            observed: Some(bootstrap.clone()),
            pending: None,
            last_receipt: None,
        };
        let graph = self.download_graph(&binding, &bootstrap)?;
        // All network/download verification precedes creation of local metadata.
        let (identity, snapshot) = capture_checkout(&root, None, SnapshotLimits::default())?;
        if snapshot.root_tree_id() != Tree::new(vec![])?.id() {
            return Err(NativeRemoteError::Invalid(
                "clone target changed during download",
            ));
        }
        let stamp = MutationStamp::fresh()?;
        let suffix = uuid::Uuid::new_v4();
        let store_id = StoreId::parse(format!("store:{suffix}"))?;
        let local_space = Space::new(
            space.clone(),
            name,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let worktree = Worktree::new(
            WorktreeId::parse(format!("worktree:{}", uuid::Uuid::new_v4()))?,
            store_id.clone(),
            space.clone(),
            stamp.operation_id.clone(),
            root.to_str()
                .ok_or(NativeRemoteError::Invalid("clone path must be UTF-8"))?,
            identity,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let initialize = prepare_initialize(
            local_space,
            bases[0].record.clone(),
            worktree.clone(),
            snapshot,
            stamp,
        )?;
        self.transfer_begin_commit()?;
        drop(scm_v1::init(root.join(".layrs"), store_id)?);
        let workspace = NativeWorkspace {
            client: NativeClient::open(root.join(".layrs"))?,
            worktree_id: worktree.id().clone(),
            held: Default::default(),
        };
        save_binding(&workspace, &binding)?;
        workspace.client.accept(&initialize)?;
        let _lock = remote_lock(&workspace)?;
        let source = workspace.state()?;
        self.accept_remote(
            &workspace,
            &source,
            &bootstrap,
            graph,
            true,
            &scm_v1::materialize::NoMaterializationFaults,
        )?;
        binding.clone_pending = false;
        save_binding(&workspace, &binding)?;
        self.sync_project_lenses(&workspace)?;
        Ok(workspace)
    }
    pub(super) fn download_graph(
        &self,
        binding: &Binding,
        bootstrap: &SpaceBootstrap,
    ) -> RemoteResult<GraphObjects> {
        self.download_graph_from_store(binding, bootstrap, None)
    }
    pub(super) fn download_graph_from_store(
        &self,
        binding: &Binding,
        bootstrap: &SpaceBootstrap,
        local_workspace: Option<&NativeWorkspace>,
    ) -> RemoteResult<GraphObjects> {
        require_complete_access(bootstrap)?;
        let admitted = local_workspace.map(|workspace| Admitted {
            workspace,
            bootstrap,
        });
        let mut graph = GraphObjects::default();
        let mut pending: Vec<_> = bootstrap
            .graph_root_step_ids
            .iter()
            .cloned()
            .map(|id| (id.clone(), id))
            .collect();
        for reference in bootstrap
            .markers
            .iter()
            .map(|p| p.record.target_step_id())
            .chain(bootstrap.releases.iter().map(|p| p.record.target_step_id()))
        {
            pending.push((reference.clone(), reference.clone()));
        }
        let weaves = bootstrap
            .product_roots
            .iter()
            .filter(|p| matches!(p, ProductRoot::Weave { .. }))
            .map(|product| {
                let root = AuthorizationRoot::Product {
                    product: product.clone(),
                };
                object_claim(ObjectKind::Product, product.object_id().as_str(), root, "")
            })
            .collect::<RemoteResult<Vec<_>>>()?;
        self.fetch_visit_from_store(binding, &weaves, admitted, |object| {
            if let CanonicalObject::Product(value) = &object {
                pending.extend(
                    value
                        .envelope()
                        .dependencies()
                        .0
                        .iter()
                        .cloned()
                        .map(|id| (id.clone(), id)),
                );
            }
            graph.insert(object)
        })?;
        while !pending.is_empty() {
            let mut named = BTreeSet::new();
            pending.retain(|(id, _)| !graph.steps.contains_key(id) && named.insert(id.clone()));
            let claims = pending
                .iter()
                .map(|(id, root)| {
                    let root = AuthorizationRoot::Step {
                        step_id: root.clone(),
                    };
                    object_claim(ObjectKind::Step, id.as_str(), root, "")
                })
                .collect::<RemoteResult<Vec<_>>>()?;
            self.fetch_visit_from_store(binding, &claims, admitted, |object| graph.insert(object))?;
            for (id, root) in std::mem::take(&mut pending) {
                let step = graph
                    .steps
                    .get(&id)
                    .ok_or(NativeRemoteError::Invalid("missing fetched Step"))?;
                let parents = step.parent_step_ids().iter().cloned();
                pending.extend(parents.map(|parent| (parent, root.clone())));
            }
        }
        self.download_trees(binding, &mut graph, admitted)?;
        graph.dag()?;
        // FileId is a reconstruction identity, not the manifest hash.
        graph.verify_all_files(|| self.transfer_check())?;
        rename_validation::validate(&graph)?;
        Ok(graph)
    }
    /// Downloads what the Steps of `graph` name, one level of all their Trees
    /// at a time. Steps share most of their content: an object fetched for a
    /// path under one Step is not requested again for that path under another.
    fn download_trees(
        &self,
        binding: &Binding,
        graph: &mut GraphObjects,
        admitted: Option<Admitted>,
    ) -> RemoteResult<()> {
        let mut pending: Vec<_> = graph
            .steps
            .values()
            .map(|step| Placed {
                step: step.id().clone(),
                path: String::new(),
                target: TreeEntryTarget::tree(step.root_tree_id().clone()),
                depth: 0,
            })
            .collect();
        let mut visited = BTreeSet::new();
        let mut trees = BTreeMap::new();
        let mut conflicts = BTreeSet::new();
        while !pending.is_empty() {
            let mut level = Vec::new();
            let mut claims = Vec::new();
            for placed in std::mem::take(&mut pending) {
                let claim = placed.claim()?;
                let id = match &claim {
                    FetchClaim::File { file_id, .. } => file_id.as_str(),
                    FetchClaim::Object { object, .. } => object.object_id.as_str(),
                    _ => unreachable!("placed objects claim files and objects"),
                };
                if visited.insert((placed.path.clone(), id.to_owned())) {
                    claims.push(claim);
                    level.push(placed);
                }
            }
            self.fetch_visit_from_store(binding, &claims, admitted, |object| graph.insert(object))?;
            for placed in level {
                match &placed.target {
                    TreeEntryTarget::Tree { tree_id } => {
                        let trees = trees.entry(placed.step.clone()).or_insert(0usize);
                        *trees += 1;
                        if placed.depth > 128 || *trees > MAX_OBJECTS {
                            return Err(NativeRemoteError::Invalid("Tree closure exceeds limits"));
                        }
                        let Some(CanonicalObject::Tree(tree)) =
                            graph.objects.get(&StoreObjectId::Tree(tree_id.clone()))
                        else {
                            return Err(NativeRemoteError::Invalid("missing fetched Tree"));
                        };
                        pending.extend(tree.entries().iter().map(|entry| {
                            let name = entry.name().as_str();
                            placed.child(
                                match placed.path.as_str() {
                                    "" => name.to_owned(),
                                    parent => format!("{parent}/{name}"),
                                },
                                entry.target().clone(),
                            )
                        }));
                    }
                    TreeEntryTarget::Conflict { conflict_id } => {
                        let Some(CanonicalObject::Conflict(conflict)) = graph
                            .objects
                            .get(&StoreObjectId::Conflict(conflict_id.clone()))
                        else {
                            return Err(NativeRemoteError::Invalid("missing fetched Conflict"));
                        };
                        let (_, terms) = conflict_references(conflict)?;
                        pending.extend(
                            terms
                                .into_iter()
                                .map(|term| placed.child(placed.path.clone(), term)),
                        );
                        conflicts.insert(conflict_id.clone());
                    }
                    _ => (),
                }
            }
        }
        conflicts
            .iter()
            .try_for_each(|id| graph.verify_conflict_payload(id))
    }
    pub(super) fn accept_remote(
        &self,
        workspace: &NativeWorkspace,
        source: &WorkspaceState,
        remote: &SpaceBootstrap,
        mut graph: GraphObjects,
        clone_pending: bool,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        graph.add_local(workspace, source)?;
        let chunks: Vec<_> = graph.chunk_descriptors();
        graph.hold(workspace, chunks.iter().map(|(id, _)| id))?;
        let dag = graph.dag()?;
        let mut heads: BTreeMap<LayerId, BTreeSet<StepId>> = BTreeMap::new();
        if !clone_pending {
            for h in source.view.layer_heads() {
                heads.insert(h.layer_id().clone(), h.step_ids().iter().cloned().collect());
            }
        } else if is_empty_project(remote) {
            // Retain the deterministic empty genesis created by prepare_initialize
            // as an unpublished local head. Without it, the checkout has a base
            // Step outside its Layer heads and the first Capture cannot proceed.
            // Reconstruct only that head, so interrupted clones still reject any
            // subsequently acquired local changes below. No remote mutation occurs.
            let genesis = Step::new(vec![], Tree::new(vec![])?.id().clone())?;
            heads.insert(
                remote.layers[0].record.id().clone(),
                BTreeSet::from([genesis.id().clone()]),
            );
        }
        for h in remote.current_repository_view.record.layer_heads() {
            heads
                .entry(h.layer_id().clone())
                .or_default()
                .extend(h.step_ids().iter().cloned());
        }
        let heads = heads
            .into_iter()
            .map(|(layer, steps)| {
                Ok(LayerHeadSet::new(
                    layer,
                    normalize_heads(&dag, &steps.into_iter().collect::<Vec<_>>())
                        .map_err(graph_error)?
                        .as_slice()
                        .to_vec(),
                )?)
            })
            .collect::<RemoteResult<Vec<_>>>()?;
        let divergent = heads.iter().any(|h| h.step_ids().len() > 1);
        let old_state = source
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == workspace.worktree_id())
            .ok_or(NativeRemoteError::Invalid("missing local Worktree state"))?;
        let active = old_state.active_layer_id().cloned();
        let target = active
            .as_ref()
            .and_then(|layer| heads.iter().find(|h| h.layer_id() == layer))
            .and_then(|h| {
                if h.step_ids().len() == 1 {
                    Some(h.step_ids()[0].clone())
                } else {
                    None
                }
            });
        let conflicted = target
            .as_ref()
            .map(|step| graph.has_conflicts(step))
            .transpose()?
            .unwrap_or(false);
        let materialize = !conflicted
            && target
                .as_ref()
                .is_some_and(|target| old_state.base_step_id() != Some(target));
        let mut states = source.view.worktrees().to_vec();
        let mut after = None;
        if conflicted {
            for state in &mut states {
                if state.worktree_id() == workspace.worktree_id() {
                    *state = WorktreeViewState::new(
                        state.worktree_id().clone(),
                        active.clone(),
                        state.base_step_id().cloned(),
                        state.materialized_tree_id().cloned(),
                        WorktreeStatus::Conflicted,
                    );
                }
            }
        }
        if materialize {
            let target = target.as_ref().expect("one head");
            let entries = graph.projection(target)?;
            let tree = scm_v1::checkout::projection_tree_id(&entries)?;
            for state in &mut states {
                if state.worktree_id() == workspace.worktree_id() {
                    *state = WorktreeViewState::new(
                        workspace.worktree_id().clone(),
                        active.clone(),
                        Some(target.clone()),
                        Some(tree.clone()),
                        WorktreeStatus::Ready,
                    );
                }
            }
            after = Some(entries);
        }
        let markers: BTreeSet<_> = source
            .view
            .marker_ids()
            .iter()
            .chain(remote.current_repository_view.record.marker_ids())
            .cloned()
            .collect();
        let releases: BTreeSet<_> = source
            .view
            .release_ids()
            .iter()
            .chain(remote.current_repository_view.record.release_ids())
            .cloned()
            .collect();
        let view = RepositoryView::new(
            source.space.id().clone(),
            heads,
            markers.into_iter().collect(),
            releases.into_iter().collect(),
            states,
        )?;
        let store = workspace.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let current = reader
            .current_repository_view(source.space.id())?
            .ok_or(NativeRemoteError::Invalid("missing current View"))?;
        let operations = reader.operation_heads(source.space.id())?;
        if reader
            .worktree_active_operation(workspace.worktree_id())?
            .as_ref()
            != Some(source.operation.id())
        {
            return Err(NativeRemoteError::Local(NativeClientError::StaleCapture));
        }
        if clone_pending
            && source.operation.kind() != OperationKind::Initialize
            && source.view.layer_heads() != view.layer_heads()
        {
            return Err(NativeRemoteError::Invalid(
                "interrupted clone has acquired local changes",
            ));
        }
        let mut new_product = false;
        for object in graph.objects.values() {
            if let CanonicalObject::Product(product) = object {
                if reader.get_product(product.id())?.is_none() {
                    new_product = true;
                }
            }
        }
        if view.id() == source.view.id() && !new_product {
            return Ok(ReceiveReport {
                operation_id: source.operation.id().clone(),
                divergent,
                materialized: false,
            });
        }
        let stamp = MutationStamp::fresh()?;
        let operation = Operation::new(
            stamp.operation_id.clone(),
            source.space.id().clone(),
            vec![source.operation.id().clone()],
            view.id().clone(),
            OperationKind::ReceiveRemoteState,
            "Receive native remote state",
            vec![],
            None,
            None,
            stamp.timestamp.clone(),
            self.receive_metadata(workspace, source, &stamp.operation_id, view.id(), remote)?,
        )?;
        let mut entities = vec![EntityRecord::Operation(operation.clone())];
        for layer in &remote.layers {
            match reader.get_layer(layer.record.id())? {
                Some(old) if old != layer.record => {
                    return Err(NativeRemoteError::Invalid(
                        "remote Layer definition conflicts with local immutable Layer",
                    ));
                }
                Some(_) => (),
                None => entities.push(EntityRecord::Layer(layer.record.clone())),
            }
        }
        for marker in &remote.markers {
            match reader.get_marker(marker.record.id())? {
                Some(old) if old != marker.record => {
                    return Err(NativeRemoteError::Invalid(
                        "remote Marker immutable record differs",
                    ));
                }
                Some(_) => (),
                None => entities.push(EntityRecord::Marker(marker.record.clone())),
            }
        }
        for release in &remote.releases {
            match reader.get_release(release.record.id())? {
                Some(old) if old != release.record => {
                    return Err(NativeRemoteError::Invalid(
                        "remote Release immutable record differs",
                    ));
                }
                Some(_) => (),
                None => entities.push(EntityRecord::Release(release.record.clone())),
            }
        }
        // As for a capture, what this Space already admits is not stored again,
        // nor are Files this Store already holds in another form (kept whole,
        // the v1 form received or rebuilt from them: council s16 r1).
        let held = |id: &StoreObjectId| reader.object_admitted_metadata(id, source.space.id());
        let mut received = Vec::new();
        for (id, object) in &graph.objects {
            if !matches!(object, CanonicalObject::Step(_)) || !held(id)? {
                received.push(object.clone());
            }
        }
        let received = prepare::new_objects(&reader, source.space.id(), received)?;
        let mut external_chunks = Vec::new();
        for (id, length) in chunks {
            if !received.redundant_chunks.contains(&id)
                && !held(&StoreObjectId::ChunkRaw(id.clone()))?
            {
                external_chunks.push((id, length));
            }
        }
        let next_operations =
            worktree_operations::advance_heads(&operations, source.operation.id(), operation.id());
        let mut objects = received.in_one_form();
        objects.push(CanonicalObject::RepositoryView(view.clone()));
        let mut admissions = prepare::admissions(source.space.id(), &objects);
        admissions.extend(external_chunks.iter().map(|(id, _)| {
            layrs_store::scm::SpaceObjectAdmission::new(
                source.space.id().clone(),
                StoreObjectId::ChunkRaw(id.clone()),
            )
        }));
        let batch = WriteBatch::new(
            stamp.transaction_id,
            objects,
            entities,
            admissions,
            vec![
                StoreMutation::RepositoryView(RepositoryViewCas::new(
                    source.space.id().clone(),
                    current.generation(),
                    current.view_id().cloned(),
                    view.id().clone(),
                )?),
                StoreMutation::OperationHeads(OperationHeadsCas::new(
                    source.space.id().clone(),
                    operations,
                    operation.id().clone(),
                    next_operations,
                )?),
                StoreMutation::WorktreeActiveOperation(WorktreeActiveOperationCas::new(
                    workspace.worktree_id().clone(),
                    source.operation.id().clone(),
                    operation.id().clone(),
                )?),
            ],
        )?;
        drop(reader);
        drop(store);
        if let Some(after) = after {
            let before = workspace.read_step_projection(
                old_state
                    .base_step_id()
                    .ok_or(NativeRemoteError::Invalid("missing Worktree base"))?,
            )?;
            let files: BTreeMap<_, _> = after
                .iter()
                .filter_map(|entry| match &entry.content {
                    scm_v1::checkout::CheckoutProjectionContent::File { file_id, .. } => {
                        Some((entry.path.as_str(), file_id))
                    }
                    scm_v1::checkout::CheckoutProjectionContent::Symlink { .. } => None,
                })
                .collect();
            // Target bytes come from the received graph and are proven while
            // staging; the Store copy of each displaced base file must be
            // intact before the journal, or its backup would be the only copy.
            workspace.verify_displaced_content(&before, &after)?;
            let mut read_chunk = |id: &ChunkId| graph.read_chunk(id);
            let mut write_file = |path: &str, output: &mut dyn std::io::Write| {
                let id = files
                    .get(path)
                    .ok_or_else(|| std::io::Error::other("missing prepared checkout file"))?;
                graph
                    .write_file(id, output)
                    .map(|_| ())
                    .map_err(std::io::Error::other)
            };
            let mut sources = scm_v1::materialize::CheckoutSources {
                chunks: &external_chunks,
                read_chunk: &mut read_chunk,
                write_file: &mut write_file,
                end_staging: None,
                write_file_shared: None,
                session: None,
            };
            scm_v1::materialize::apply_checkout_with_sources_bound_metadata(
                workspace.store_root(),
                workspace.store_identity(),
                workspace.metadata_identity(),
                workspace.worktree_id(),
                &before,
                &after,
                &batch,
                faults,
                &mut sources,
            )?;
        } else {
            scm_v1::NativeScmRepository::new(workspace.store_root())
                .with_store_identity(workspace.store_identity())
                .with_metadata_identity(workspace.metadata_identity())
                .apply_batch_with_chunks(&batch, &external_chunks, |id| graph.read_chunk(id))?;
        }
        Ok(ReceiveReport {
            operation_id: operation.id().clone(),
            divergent,
            materialized: materialize,
        })
    }
}
