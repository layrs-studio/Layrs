//! User-facing native local workflow shared by CLI and Desktop.
use super::Result;
use super::*;
use layrs_core::scm::*;
use layrs_store::scm::{ScmReader, TransactionId};
use layrs_store_local::scm_v1::{self, NativeScmReader};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

pub struct NativeWorkspace {
    pub(super) client: NativeClient,
    pub(super) worktree_id: WorktreeId,
    /// See `hold_session`.
    pub(super) held: HeldSession,
}

/// The shared Store session a workspace holds across successive reads: each
/// open checks the Store again.
#[derive(Default)]
pub(super) struct HeldSession(std::sync::Mutex<Option<std::sync::Arc<scm_v1::NativeStoreOpen>>>);

/// A Store session for a read: the held one, or one of its own.
pub(super) enum SessionStore {
    Held(std::sync::Arc<scm_v1::NativeStoreOpen>),
    Own(scm_v1::NativeStoreOpen),
}

impl std::ops::Deref for SessionStore {
    type Target = scm_v1::NativeStoreOpen;
    fn deref(&self) -> &Self::Target {
        match self {
            Self::Held(store) => store,
            Self::Own(store) => store,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceState {
    pub worktree: Worktree,
    pub space: Space,
    pub operation: Operation,
    pub view: RepositoryView,
    pub layers: Vec<Layer>,
}

/// A Layer as `layer_name` and `layer_label` name it.
#[derive(Debug, PartialEq, serde::Serialize)]
pub struct NamedLayer<'s> {
    pub name: &'s str,
    pub label: &'s str,
}

impl WorkspaceState {
    /// What the folder stands on.
    pub fn own_worktree(&self) -> Option<&WorktreeViewState> {
        self.view.worktree(self.worktree.id())
    }

    /// Whether the folder waits for conflicts to be resolved.
    pub fn conflicted(&self) -> bool {
        self.own_worktree()
            .is_some_and(|own| own.status() == WorktreeStatus::Conflicted)
    }

    /// What names `layer` in a sentence.
    pub fn layer_name<'s>(&'s self, layer: &'s LayerId) -> &'s str {
        let mut layers = self.layers.iter();
        let found = layers.find(|other| other.id() == layer);
        found.map_or(layer.as_str(), Layer::name)
    }

    /// What names `layer` in a command to copy: its name, or its ID when
    /// another Layer has the same name or a shell may read it otherwise.
    pub fn layer_label<'s>(&'s self, layer: &'s LayerId) -> &'s str {
        let name = self.layer_name(layer);
        let plain = |c: char| c.is_alphanumeric() || " /_.-".contains(c);
        let same = self.layers.iter().filter(|other| other.name() == name);
        if name.starts_with(char::is_alphanumeric) && name.chars().all(plain) && same.count() == 1 {
            name
        } else {
            layer.as_str()
        }
    }

    /// The Layers with several heads, which a Weave joins.
    pub fn divergent_layers(&self) -> Vec<NamedLayer<'_>> {
        let heads = self.view.layer_heads().iter();
        let divergent = heads.filter(|heads| heads.step_ids().len() > 1);
        divergent
            .map(|heads| NamedLayer {
                name: self.layer_name(heads.layer_id()),
                label: self.layer_label(heads.layer_id()),
            })
            .collect()
    }
}

impl MutationStamp {
    pub fn fresh() -> Result<Self> {
        let id = uuid::Uuid::new_v4();
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .map_err(|_| NativeClientError::InvalidState("could not format current time"))?;
        Ok(Self {
            transaction_id: TransactionId::new(format!("transaction:{id}"))?,
            operation_id: OperationId::parse(format!("operation:{id}"))?,
            observation_id: ObservationId::parse(format!("observation:{id}"))?,
            timestamp: Timestamp::parse(now)?,
        })
    }
}

impl NativeWorkspace {
    /// Resolves registered checkout identity without loading Operation/View CAS,
    /// including while a metadata-compaction journal fences normal opens.
    pub fn resolve_store_for_audit(root: impl AsRef<Path>) -> Result<PathBuf> {
        Ok(scm_v1::worktree_audit::resolve_store_for_audit(
            root.as_ref(),
        )?)
    }
    pub fn audit_worktree_store(
        root: impl AsRef<Path>,
    ) -> Result<scm_v1::worktree_audit::AuditedWorktreeStore> {
        Ok(scm_v1::worktree_audit::audit_worktree_store(root.as_ref())?)
    }

    /// Creates a native .layrs Store only in an existing checkout. Unsupported
    /// metadata is refused by init; it is never migrated or removed.
    pub fn initialize(root: impl AsRef<Path>, name: &str) -> Result<Self> {
        let root = std::path::absolute(root)?;
        let (identity, capture) = super::filesystem::capture_new_checkout(&root)?;
        let stamp = MutationStamp::fresh()?;
        let suffix = uuid::Uuid::new_v4().to_string();
        let store_id = StoreId::parse(format!("store:{suffix}"))?;
        let space = Space::new(
            SpaceId::parse(format!("space:{suffix}"))?,
            name,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let layer = Layer::new(
            LayerId::parse(format!("layer:{suffix}"))?,
            space.id().clone(),
            "main",
            LayerKind::Base,
            LayerStatus::Active,
            vec![],
            LayerSettings::new(true, 500)?,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let worktree = Worktree::new(
            WorktreeId::parse(format!("worktree:{}", uuid::Uuid::new_v4()))?,
            store_id.clone(),
            space.id().clone(),
            stamp.operation_id.clone(),
            root.to_str().ok_or(NativeClientError::InvalidState(
                "checkout root is not UTF-8",
            ))?,
            identity,
            stamp.timestamp.clone(),
            Metadata::empty(),
        )?;
        let change = prepare_initialize(space, layer, worktree.clone(), capture.snapshot, stamp)?;
        // Refused before any Store is created (a too large first capture).
        scm_v1::preflight_batch_budgets(change.batch())?;
        let client = create_store(&root.join(".layrs"), &store_id, &change)?;
        let workspace = Self {
            client,
            worktree_id: worktree.id().clone(),
            held: HeldSession::default(),
        };
        workspace.record_first_capture(&root, change.step_id(), capture.next, capture.pending);
        Ok(workspace)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::open_session(root)?.0)
    }

    /// `open`, keeping the shared Store session it validated the Workspace
    /// state in, with that state: a read-only command continues in it.
    /// Holding it excludes writers, this process's own included: never keep
    /// it across a write.
    pub fn open_session(
        root: impl AsRef<Path>,
    ) -> Result<(Self, scm_v1::NativeStoreOpen, WorkspaceState)> {
        Self::open_session_pinned(root, None)
    }

    /// `open_session`, reusing `pinned` when it is the checkout at `root`.
    fn open_session_pinned(
        root: impl AsRef<Path>,
        pinned: Option<scm_v1::checkout::CheckoutReader>,
    ) -> Result<(Self, scm_v1::NativeStoreOpen, WorkspaceState)> {
        let span = layrs_store_local::perf::span("discover.checkout");
        let absolute = std::path::absolute(root.as_ref())?;
        let checkout = match pinned {
            Some(pinned) if pinned.root() == absolute => pinned,
            _ => scm_v1::checkout::CheckoutReader::open(&absolute, None)?,
        };
        let root = checkout.root();
        let marker = std::fs::symlink_metadata(root.join(".layrs"))?;
        let locator = if marker.is_dir() && !marker.file_type().is_symlink() {
            None
        } else {
            Some(scm_v1::worktrees::read_locator(root)?)
        };
        let store_root = locator
            .as_ref()
            .map(|l| l.store_root.clone())
            .unwrap_or_else(|| root.join(".layrs"));
        drop(span);
        scm_v1::warm_catalog_if_requested(&store_root);
        let span = layrs_store_local::perf::span("discover.client");
        let (client, store) = NativeClient::open_with_store(&store_root)?;
        drop(span);
        let span = layrs_store_local::perf::span("discover.registered");
        if locator.as_ref().is_some_and(|locator| {
            locator.store_filesystem_identity != client.store_identity
                || locator.store_metadata_identity != client.metadata_identity
        }) {
            return Err(NativeClientError::InvalidState(
                "Worktree locator Store identity changed",
            ));
        }
        let registered = scm_v1::worktrees::registered_worktrees(&store)?;
        if locator.is_none() && registered.is_empty() {
            return Err(NativeClientError::InvalidState(
                scm_v1::INTERRUPTED_CREATION,
            ));
        }
        let candidates = registered
            .into_iter()
            .filter(|w| w.filesystem_identity() == checkout.identity())
            .collect::<Vec<_>>();
        let [worktree] = candidates.as_slice() else {
            return Err(NativeClientError::InvalidState(
                "checkout does not identify exactly one registered Worktree",
            ));
        };
        checkout.confirm(
            worktree.checkout_root(),
            Some(worktree.filesystem_identity()),
        )?;
        if worktree.store_id() != store.store_id()
            || locator.as_ref().is_some_and(|locator| {
                &locator.store_id != store.store_id()
                    || &locator.worktree_id != worktree.id()
                    || locator.filesystem_identity != worktree.filesystem_identity()
            })
        {
            return Err(NativeClientError::InvalidState(
                "Worktree locator binding mismatch",
            ));
        }
        let worktree_id = worktree.id().clone();
        let result = Self {
            client,
            worktree_id,
            held: HeldSession::default(),
        };
        drop(span);
        let span = layrs_store_local::perf::span("discover.state");
        // Opening validates the Workspace state (a corrupt selected View
        // refuses here), on the Store capability already held.
        let state = result.state_with(&store)?;
        drop(span);
        let _span = layrs_store_local::perf::span("discover.reopen");
        // Opening the workspace is read-only and checks persisted directory identity.
        checkout.confirm(root, Some(state.worktree.filesystem_identity()))?;
        Ok((result, store, state))
    }

    pub fn discover(start: impl AsRef<Path>) -> Result<Self> {
        Ok(Self::discover_session(start)?.0)
    }

    /// `discover`, keeping the opening session (see `open_session`).
    pub fn discover_session(
        start: impl AsRef<Path>,
    ) -> Result<(Self, scm_v1::NativeStoreOpen, WorkspaceState)> {
        let start = std::path::absolute(start)?;
        let directory = if std::fs::symlink_metadata(&start)?.is_file() {
            start
                .parent()
                .ok_or(NativeClientError::InvalidState("missing parent directory"))?
        } else {
            &start
        };
        let pinned = scm_v1::checkout::CheckoutReader::open(directory, None)?;
        for root in start.ancestors() {
            match std::fs::symlink_metadata(root.join(".layrs")) {
                Ok(found) if found.is_symlink() => {
                    return Err(NativeClientError::Refused(format!(
                        "the `.layrs` of {} is a link: put the folder that it leads to in its place",
                        root.display()
                    )));
                }
                Ok(_) => return Self::open_session_pinned(root, Some(pinned)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Err(NativeClientError::Missing("checkout .layrs directory"))
    }

    pub fn client(&self) -> &NativeClient {
        &self.client
    }
    pub fn worktree_id(&self) -> &WorktreeId {
        &self.worktree_id
    }
    pub fn store_root(&self) -> &Path {
        &self.client.root
    }
    pub fn store_identity(&self) -> &str {
        &self.client.store_identity
    }
    pub fn metadata_identity(&self) -> &str {
        &self.client.metadata_identity
    }
    pub fn open_store(&self) -> Result<scm_v1::NativeStoreOpen> {
        self.client.open_store()
    }

    /// Holds one shared Store session for the reads that follow:
    /// `session_store` returns it until `release_session`. The shared
    /// lock excludes every writer, this process's own included (an
    /// exclusive open then fails as reentrant): release it before a write,
    /// a request to a VFS host, or a scan of a folder.
    pub(super) fn hold_session(&self) -> Result<()> {
        let mut held = self
            .held
            .0
            .lock()
            .map_err(|_| NativeClientError::InvalidState("held Store session poisoned"))?;
        if held.is_none() {
            *held = Some(std::sync::Arc::new(self.open_store()?));
        }
        Ok(())
    }

    /// Holds `store`, a shared session this process opened on this
    /// Workspace's Store (its discovery's), for the reads that follow, as
    /// `hold_session` would (none is opened again). Kept until the next
    /// `release_session`, which every write path makes first.
    pub fn adopt_session(&self, store: scm_v1::NativeStoreOpen) {
        if let Ok(mut held) = self.held.0.lock() {
            if held.is_none() {
                *held = Some(std::sync::Arc::new(store));
            }
        }
    }

    /// The held session if any, else a session of its own.
    pub(super) fn session_store(&self) -> Result<SessionStore> {
        let held = self.held.0.lock().ok().and_then(|held| held.clone());
        Ok(match held {
            Some(store) => SessionStore::Held(store),
            None => SessionStore::Own(self.open_store()?),
        })
    }

    /// Ends the held session and hands it over (`None` when none is held,
    /// or when a read still uses it: then it ends with that read).
    pub(super) fn take_held_session(&self) -> Option<scm_v1::NativeStoreOpen> {
        let store = self.held.0.lock().ok()?.take()?;
        std::sync::Arc::try_unwrap(store).ok()
    }

    /// Ends the held session; every read using it must have ended.
    pub fn release_session(&self) {
        if let Ok(mut held) = self.held.0.lock() {
            let store = held.take();
            debug_assert!(
                store
                    .as_ref()
                    .is_none_or(|store| std::sync::Arc::strong_count(store) == 1),
                "a read still uses the held Store session"
            );
        }
    }
    pub fn checkout_root(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(self.state()?.worktree.checkout_root()))
    }

    /// In the held session if one is (`hold_session`).
    pub fn state(&self) -> Result<WorkspaceState> {
        self.state_with(&*self.session_store()?)
    }

    /// `state` on an already open Store (one session for several reads).
    pub fn state_with(&self, store: &scm_v1::NativeStoreOpen) -> Result<WorkspaceState> {
        let span = layrs_store_local::perf::span("state.reader");
        let reader = NativeScmReader::new(store)?;
        drop(span);
        let span = layrs_store_local::perf::span("state.worktree");
        let worktree = reader
            .get_worktree(&self.worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        drop(span);
        let span = layrs_store_local::perf::span("state.space");
        let space = reader
            .get_space(worktree.space_id())?
            .ok_or(NativeClientError::Missing("Space"))?;
        drop(span);
        let span = layrs_store_local::perf::span("state.operation");
        let operation = reader
            .get_operation(worktree.active_operation_id())?
            .ok_or(NativeClientError::Missing("Operation"))?;
        drop(span);
        let span = layrs_store_local::perf::span("state.view");
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("RepositoryView"))?;
        drop(span);
        let _span = layrs_store_local::perf::span("state.layers");
        let mut layers = Vec::new();
        for heads in view.layer_heads() {
            layers.push(
                reader
                    .get_layer(heads.layer_id())?
                    .ok_or(NativeClientError::Missing("Layer"))?,
            );
        }
        Ok(WorkspaceState {
            worktree,
            space,
            operation,
            view,
            layers,
        })
    }

    pub fn is_dirty(&self) -> Result<bool> {
        self.working_tree_changed()
    }

    /// Whether a write to this folder was interrupted. Waits for one that another
    /// command makes.
    pub fn needs_repair(&self) -> Result<bool> {
        loop {
            if !scm_v1::materialize::recovery_pending(&*self.session_store()?, self.worktree_id())?
            {
                return Ok(false);
            }
            if !self.await_writer_of(self.worktree_id())? {
                return Ok(true);
            }
        }
    }

    /// Walks Operation ancestry, preserving concurrent parents up to the requested
    /// display limit. Missing/cross-Space ancestors remain explicit errors.
    pub fn operations(&self, limit: usize) -> Result<Vec<Operation>> {
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?;
        let worktree = reader
            .get_worktree(&self.worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        let mut pending = vec![worktree.active_operation_id().clone()];
        let mut visited = BTreeSet::new();
        let mut result = Vec::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            if result.len() >= limit.min(100_000) {
                break;
            }
            let operation = reader
                .get_operation(&id)?
                .ok_or(NativeClientError::Missing("Operation ancestor"))?;
            if operation.space_id() != worktree.space_id() {
                return Err(NativeClientError::InvalidState(
                    "Operation belongs to another Space",
                ));
            }
            pending.extend(operation.parent_operation_ids().iter().rev().cloned());
            result.push(operation);
        }
        Ok(result)
    }
}

/// Creates the Store of a new project, which holds no Step until `first` is
/// accepted: one that could not be finished is left to the next `init`.
fn create_store(
    store_path: &Path,
    store_id: &StoreId,
    first: &PreparedMutation,
) -> Result<NativeClient> {
    let created = (|| {
        drop(scm_v1::init(store_path, store_id.clone())?);
        let client = NativeClient::open(store_path)?;
        client.accept(first)?;
        Ok(client)
    })();
    created.map_err(|cause| {
        if scm_v1::abandon_creation(store_path, store_id).unwrap_or(false) {
            NativeClientError::CreationStopped(Box::new(cause))
        } else {
            cause
        }
    })
}
