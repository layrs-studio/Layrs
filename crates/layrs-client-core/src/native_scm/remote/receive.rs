//! Download, validate and accept native remote state.
use super::accept::Reception;
use super::*;

pub(super) fn require_complete_access(bootstrap: &SpaceBootstrap) -> RemoteResult<()> {
    if bootstrap.content_access.is_some() {
        return Err(NativeRemoteError::ContentRestricted);
    }
    Ok(())
}

/// What the server has over the local state: no graph when it is unchanged
/// since the last receive.
struct Changes {
    remote: SpaceBootstrap,
    graph: Option<GraphObjects>,
}

// Web creation provisions a base Layer before the first capture. Recognize only
// that empty shape; a missing base head in an established graph is not an empty
// project and must not silently discard remote history.
pub(super) fn is_empty_project(bootstrap: &SpaceBootstrap) -> bool {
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

impl NativeRemote {
    /// Download rooted history, preserve concurrent heads, and record a local
    /// ReceiveRemoteState Operation. Only an unambiguous head is materialized.
    pub fn receive(&self, workspace: &NativeWorkspace) -> RemoteResult<ReceiveReport> {
        self.receive_captured(workspace, &scm_v1::materialize::NoMaterializationFaults)
    }

    #[cfg(feature = "test-support")]
    pub fn receive_with_faults(
        &self,
        workspace: &NativeWorkspace,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        self.receive_captured(workspace, faults)
    }

    fn receive_captured(
        &self,
        workspace: &NativeWorkspace,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        if self.transfer.is_some() {
            return self.receive_unlocked(workspace, faults);
        }
        let _lock = remote_lock(workspace)?;
        let mut binding = self.binding(workspace)?;
        binding.require_nothing_pending()?;
        // Authorization precedes even an implicit local Capture or a cache shortcut.
        let bootstrap = self.complete_bootstrap(&binding.space_id)?;
        let state = captured(workspace, workspace.state()?)?;
        self.finish_admitted_clone(workspace, &state, &mut binding)?;
        let source = Source::read(workspace, state)?;
        let changes = self.download_changes(workspace, &source.state, &binding, bootstrap)?;
        if changes.graph.is_none() {
            source.require_unchanged(workspace)?;
        }
        let report = self.record_receive(workspace, &source.state, binding, changes, faults)?;
        self.sync_project_lenses(workspace)?;
        Ok(report)
    }

    /// Holds neither the lock nor a Store during the network work, so it takes
    /// only a captured checkout, and refuses one that has moved meanwhile.
    fn receive_unlocked(
        &self,
        workspace: &NativeWorkspace,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        self.transfer_check()?;
        let lock = remote_lock(workspace)?;
        let mut binding = self.binding(workspace)?;
        binding.require_nothing_pending()?;
        let state = workspace.state()?;
        require_unedited(workspace, &state)?;
        self.finish_admitted_clone(workspace, &state, &mut binding)?;
        let source = Source::read(workspace, state)?;
        drop(lock);
        let bootstrap = self.complete_bootstrap(&binding.space_id)?;
        let changes = self.download_changes(workspace, &source.state, &binding, bootstrap)?;
        self.transfer_check()?;
        let lock = remote_lock(workspace)?;
        source.require_unchanged(workspace)?;
        self.transfer_begin_commit()?;
        let report = self.record_receive(workspace, &source.state, binding, changes, faults)?;
        drop(lock);
        self.sync_project_lenses(workspace)?;
        Ok(report)
    }

    pub(super) fn complete_bootstrap(&self, space: &SpaceId) -> RemoteResult<SpaceBootstrap> {
        let bootstrap = self.bootstrap(space)?;
        require_complete_access(&bootstrap)?;
        Ok(bootstrap)
    }

    fn download_changes(
        &self,
        workspace: &NativeWorkspace,
        source: &WorkspaceState,
        binding: &Binding,
        mut remote: SpaceBootstrap,
    ) -> RemoteResult<Changes> {
        if self.unchanged_candidate(workspace, source, binding, &remote)? {
            let confirmed = self.complete_bootstrap(&binding.space_id)?;
            if confirmed == remote {
                return Ok(Changes {
                    remote,
                    graph: None,
                });
            }
            remote = confirmed;
        }
        let graph = Some(self.download_graph(binding, &remote, Some(workspace))?);
        Ok(Changes { remote, graph })
    }

    fn record_receive(
        &self,
        workspace: &NativeWorkspace,
        source: &WorkspaceState,
        mut binding: Binding,
        changes: Changes,
        faults: &dyn scm_v1::materialize::MaterializationFaults,
    ) -> RemoteResult<ReceiveReport> {
        let Some(graph) = &changes.graph else {
            return Ok(unchanged::report(source));
        };
        let reception = Reception {
            workspace,
            source,
            remote: &changes.remote,
            graph,
            clone_pending: binding.clone_pending,
        };
        let report = self.accept_remote(&reception, faults)?;
        binding.clone_pending = false;
        binding.observed = Some(changes.remote);
        save_binding(workspace, &binding)?;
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
        let bootstrap = self.complete_bootstrap(space)?;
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
        let mut binding = Binding::new(self, space, Some(bootstrap.clone()));
        binding.clone_pending = true;
        let graph = self.download_graph(&binding, &bootstrap, None)?;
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
        self.record_receive(
            &workspace,
            &source,
            binding,
            Changes {
                remote: bootstrap,
                graph: Some(graph),
            },
            &scm_v1::materialize::NoMaterializationFaults,
        )?;
        self.sync_project_lenses(&workspace)?;
        Ok(workspace)
    }
}
