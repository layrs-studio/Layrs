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
    /// A shared Store session held across one phase of reads (council s4,
    /// Q2); see `hold_session`.
    pub(super) held: HeldSession,
}

/// The shared Store session a workspace holds across one phase of reads.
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

/// What a capture reads before it scans the folder (`read_for_scan`).
pub(super) struct BeforeScan {
    pub(super) projection: Vec<scm_v1::checkout::CheckoutProjectionEntry>,
    pub(super) refs: Option<scm_v1::FileRecordRefs>,
    pub(super) damaged: bool,
    index: Option<scm_v1::change_index::ChangeIndex>,
    pub(super) listings: Option<scm_v1::checkout::Listings>,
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
        // The format is read once: the first capture runs before the Store
        // exists, and must match it.
        let format = scm_v1::creation_format_version();
        let (identity, snapshot, proven, entries) =
            super::filesystem::capture_checkout_streaming_indexed(
                &root,
                SnapshotLimits::streaming().with_whole_files(scm_v1::keeps_whole_files(format)),
            )?;
        let root_tree = snapshot.root_tree_id().clone();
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
        let change = prepare_initialize(space, layer, worktree.clone(), snapshot, stamp)?;
        // Refused before any Store is created (a too large first capture).
        scm_v1::preflight_batch_budgets(change.batch())?;
        let store_path = root.join(".layrs");
        let absent = matches!(
            std::fs::symlink_metadata(&store_path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        // The Store this call creates holds no Step until the first capture
        // is accepted: on any failure it is removed, so the folder is as it
        // was. An existing `.layrs` is never touched, nor one that replaced
        // this call's own meanwhile (council s21 r1).
        let identity = match scm_v1::init_with_format(&store_path, store_id.clone(), format) {
            Ok(store) => {
                drop(store);
                layrs_store_local::scm_v1::checkout::CheckoutReader::open(&store_path, None)
                    .map(|store| store.identity())
                    .ok()
            }
            Err(error) => {
                if absent {
                    remove_created_store(&store_path, &store_id, None);
                }
                return Err(error.into());
            }
        };
        let accepted = NativeClient::open(&store_path).and_then(|client| {
            client.accept(&change)?;
            Ok(client)
        });
        let client = match accepted {
            Ok(client) => client,
            Err(error) => {
                if absent {
                    remove_created_store(&store_path, &store_id, identity.as_deref());
                }
                return Err(error);
            }
        };
        // The folder's change index (ADR 0025) starts with what this first
        // capture proved. A cache: on failure the next capture reads all.
        let store_root = root.join(".layrs");
        if scm_v1::change_index::ChangeIndex::enable(&store_root, worktree.id(), &root).is_ok() {
            if let Some(mut index) =
                scm_v1::change_index::ChangeIndex::load(&store_root, worktree.id())
            {
                for (path, entry) in proven {
                    index.insert(path, entry);
                }
                index.bind(&root_tree, &entries);
                index.set_base_step(change.step_id());
                let _ = index.save(&store_root);
            }
        }
        // The first Step's projection, so the first `status` reads no Tree;
        // its files are named by their records in the pack just written.
        let refs = client.open_store().ok().and_then(|store| {
            scm_v1::NativeScmReader::new(&store)
                .ok()?
                .file_record_refs()
                .ok()
                .flatten()
        });
        scm_v1::projection_cache::save(
            &store_root,
            &root_tree,
            &root_tree,
            &entries,
            refs.as_ref()
                .map(|refs| refs as &dyn scm_v1::projection_cache::FileRefs),
        );
        Ok(Self {
            client,
            worktree_id: worktree.id().clone(),
            held: HeldSession::default(),
        })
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
        let candidates = scm_v1::worktrees::registered_worktrees(&store)?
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
            if root.join(".layrs").try_exists()? {
                return Self::open_session_pinned(root, Some(pinned));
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

    /// Holds one shared Store session for the reads of a phase (council s4,
    /// Q2): `session_store` returns it until `release_session`. The shared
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

    /// Ends a session held by `adopt_session` (or `hold_session`).
    pub fn release_held_session(&self) {
        self.release_session();
    }

    /// `NativeClient::worktree_base_step_with`, in the held session if one is.
    pub fn worktree_base_step(&self, worktree_id: &WorktreeId) -> Result<StepId> {
        self.client
            .worktree_base_step_with(&*self.session_store()?, worktree_id)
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
    pub(super) fn release_session(&self) {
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

    pub fn capture(&self) -> Result<CapturePlan> {
        self.capture_with_reason(CaptureReason::ManualSnapshot)
    }

    pub fn capture_with_reason(&self, reason: CaptureReason) -> Result<CapturePlan> {
        self.capture_opened(reason, None)
    }

    /// `capture` continuing the shared session in which discovery read
    /// `state` (`discover_session`): its reads before the scan come from that
    /// session instead of a new one, which is released before the folder is
    /// read, as the capture's own would be.
    pub fn capture_in(
        &self,
        store: scm_v1::NativeStoreOpen,
        state: WorkspaceState,
    ) -> Result<CapturePlan> {
        self.capture_opened(CaptureReason::ManualSnapshot, Some((store, state)))
    }

    fn capture_opened(
        &self,
        reason: CaptureReason,
        opened: Option<(scm_v1::NativeStoreOpen, WorkspaceState)>,
    ) -> Result<CapturePlan> {
        if !self.change_index_enabled() {
            drop(opened);
            return self.capture_using(reason, None);
        }
        self.capture_using_passes_opened(reason, None, true, true, opened)
    }

    /// Every physical folder, the project's own included, keeps a change
    /// index (ADR 0025, decision of 4 November 2026); one without yet gets an
    /// empty one, which its next capture fills. A cache: if it cannot be
    /// created, captures read every file as before.
    fn change_index_enabled(&self) -> bool {
        use scm_v1::change_index::ChangeIndex;
        ChangeIndex::is_enabled(self.store_root(), &self.worktree_id)
            || self.checkout_root().is_ok_and(|root| {
                ChangeIndex::enable(self.store_root(), &self.worktree_id, &root).is_ok()
            })
    }

    /// Whether a registered pack of this Workspace's Store cannot be read
    /// (format 6 and 7; council s17, s18).
    pub fn store_has_unreadable_pack(&self) -> Result<bool> {
        let store = self.open_store()?;
        Ok(NativeScmReader::new(&store)?.catalog_damaged()?)
    }

    /// Reads every file even when this Worktree has a change index (ADR 0025):
    /// the full content verification required before deleting a Room. The
    /// index is rebuilt from what this capture proves.
    pub fn capture_verifying_all(&self, reason: CaptureReason) -> Result<CapturePlan> {
        let index = scm_v1::change_index::ChangeIndex::load(self.store_root(), &self.worktree_id)
            .map(|mut index| {
                index.clear();
                index
            });
        self.capture_using_passes(reason, index, false, false)
    }

    /// Before a physical Room's folder is deleted (council s10, Q4): the
    /// passes of `capture_verifying_all` (a first pass that finds exactly the
    /// base is accepted, else two equal passes), but trusting the change
    /// index's proven entries as git trusts its index (exact stat match;
    /// racy and unproven entries are read). Without an index, every file is
    /// read.
    pub fn capture_before_deletion(&self, reason: CaptureReason) -> Result<CapturePlan> {
        // Beside an unreadable pack its index is cleared (every file read)
        // and its recovery required, as for every verifying capture
        // (`capture_using_passes_opened`, council s18 r2, r3).
        self.capture_using_passes(reason, None, true, false)
    }

    /// `capture_before_deletion` continuing the session that opened this
    /// Workspace, as `capture_in` does.
    pub fn capture_before_deletion_in(
        &self,
        reason: CaptureReason,
        store: scm_v1::NativeStoreOpen,
        state: WorkspaceState,
    ) -> Result<CapturePlan> {
        self.capture_using_passes_opened(reason, None, true, false, Some((store, state)))
    }

    fn capture_using(
        &self,
        reason: CaptureReason,
        index: Option<scm_v1::change_index::ChangeIndex>,
    ) -> Result<CapturePlan> {
        self.capture_using_passes(reason, index, false, true)
    }

    /// single_pass for a capture that only records content (council r5,
    /// D4); the verification before a deletion keeps two equal passes.
    /// `indexed`: this folder's change index is loaded (`index` is then
    /// `None`) if the capture needs it; without one, every file is read.
    fn capture_using_passes(
        &self,
        reason: CaptureReason,
        index: Option<scm_v1::change_index::ChangeIndex>,
        indexed: bool,
        single_pass: bool,
    ) -> Result<CapturePlan> {
        self.capture_using_passes_opened(reason, index, indexed, single_pass, None)
    }

    /// `opened`, a shared session and the state read in it, serves the
    /// first attempt's reads before the scan; a retry opens its own.
    fn capture_using_passes_opened(
        &self,
        reason: CaptureReason,
        index: Option<scm_v1::change_index::ChangeIndex>,
        indexed: bool,
        single_pass: bool,
        opened: Option<(scm_v1::NativeStoreOpen, WorkspaceState)>,
    ) -> Result<CapturePlan> {
        let _total = layrs_store_local::perf::span("capture.total");
        // Captures before the folder is rewritten, and those that read every
        // file, must store again what a Store with an unreadable pack cannot
        // prove; only a plain step's recovery is best effort (council s18 r2).
        // A verifying capture (before a deletion, or `step --full`) is one
        // too: it reads every file beside an unreadable pack.
        let before_rewrite = !single_pass
            || matches!(
                reason,
                CaptureReason::BeforeOperation
                    | CaptureReason::BeforeLayerSwitch
                    | CaptureReason::BeforeWorktreeSwitch
            );
        let recovery_required = !single_pass || before_rewrite;
        let result = self.capture_attempts(
            reason,
            index,
            indexed,
            single_pass,
            opened,
            before_rewrite,
            recovery_required,
        );
        self.explain_damage(result)
    }

    /// `error`, unless the Store has an unreadable pack: then it says the
    /// object may be there, unreadable, and what can bring it back.
    pub(super) fn explain_unreadable(&self, error: NativeClientError) -> NativeClientError {
        match self.explain_damage::<()>(Err(error)) {
            Err(error) => error,
            Ok(()) => unreachable!("an error stays an error"),
        }
    }

    /// A capture's error beside an unreadable pack names the remedy
    /// (council s18 r2): a writer's refusal there means "not provable".
    fn explain_damage<T>(&self, result: Result<T>) -> Result<T> {
        let error = match result {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // Content the folder may still hold (a closure, a missing object)
        // can be stored again by a full capture; a Step of the history
        // cannot: only repair (or a server) brings it back (council s18 r3).
        let remedy = match &error {
            NativeClientError::Store(layrs_store::scm::StoreError::NotFound { kind, .. })
                if kind.starts_with("Step") =>
            {
                "it held part of this history: the Store needs repair"
            }
            NativeClientError::Store(
                layrs_store::scm::StoreError::AdmissionRejected { .. }
                | layrs_store::scm::StoreError::NotFound { .. },
            )
            | NativeClientError::Missing(_) => {
                "`layrs step --full` stores again what this folder still holds"
            }
            _ => return Err(error),
        };
        if !self.store_has_unreadable_pack().unwrap_or(false) {
            return Err(error);
        }
        Err(NativeClientError::InvalidSnapshot(format!(
            "{error}. A registered pack of this Store cannot be read: {remedy}"
        )))
    }

    /// Sends whether the status view proves the folder still equal to `step`,
    /// the base just read, as soon as it knows. Returns what it listed to
    /// tell. No view, one bound to another Step, or any error proves nothing:
    /// the scan decides.
    fn view_proves_clean(
        &self,
        worktree: &Worktree,
        step: &StepId,
        proven: std::sync::mpsc::Sender<bool>,
    ) -> Option<scm_v1::checkout::Listings> {
        use scm_v1::{checkout, status_view::StatusView};
        let answer = |clean| {
            // Only the first answer counts: the capture has gone on.
            let _ = proven.send(clean);
        };
        let view = StatusView::load(self.store_root(), self.worktree_id.as_str())
            .filter(|view| view.step() == Some(step.as_str()));
        let Some(view) = view else {
            answer(false);
            return None;
        };
        let listings = checkout::Listings::default();
        let clean = checkout::CheckoutReader::open(
            worktree.checkout_root(),
            Some(worktree.filesystem_identity()),
        )
        .and_then(|checkout| view.proves_clean(&checkout, &listings, &|| answer(false)));
        answer(clean.unwrap_or(false));
        Some(listings)
    }

    /// What a capture reads before its scan, or `None` if there is nothing to
    /// scan: without `store`, the status view is asked first, and it proved
    /// the folder unchanged. The rest is read only once it did not, while its
    /// walk goes on listing for the scan. `load_index`: read it too.
    fn read_for_scan(
        &self,
        store: Option<scm_v1::NativeStoreOpen>,
        state: &WorkspaceState,
        step: &StepId,
        base_root: &TreeId,
        load_index: bool,
    ) -> Result<Option<BeforeScan>> {
        std::thread::scope(|scope| {
            let viewing = store.is_none().then(|| {
                let (proven, clean) = std::sync::mpsc::channel();
                let viewing =
                    scope.spawn(move || self.view_proves_clean(&state.worktree, step, proven));
                (viewing, clean)
            });
            if let Some((_, clean)) = &viewing {
                // The scan would then find the projection's Tree: nothing
                // changed if that is the base's.
                let tree = scm_v1::projection_cache::projection_tree(self.store_root(), base_root);
                if tree.as_ref() == Some(base_root) && clean.recv() == Ok(true) {
                    return Ok(None);
                }
            }
            let loading = load_index.then(|| {
                scope.spawn(|| {
                    scm_v1::change_index::ChangeIndex::load(self.store_root(), &self.worktree_id)
                })
            });
            let store = match store {
                Some(store) => store,
                None => self.open_store()?,
            };
            let projection = self.read_step_projection_once_with(&store, state.space.id(), step)?;
            let reader = NativeScmReader::new(&store)?;
            // Derived data only: without them, the new projection names its
            // files by id.
            let refs = reader.file_record_refs().ok().flatten();
            // An unreadable registered pack: an unchanged capture still
            // builds what it read, for the recovery batch (council s17, B1a).
            let damaged = reader.catalog_damaged()?;
            drop(reader);
            // No Store lock is held while the folder is read.
            drop(store);
            Ok(Some(BeforeScan {
                projection,
                refs,
                damaged,
                index: loading.and_then(|loading| loading.join().ok().flatten()),
                listings: viewing.and_then(|(viewing, _)| viewing.join().ok().flatten()),
            }))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn capture_attempts(
        &self,
        reason: CaptureReason,
        mut index: Option<scm_v1::change_index::ChangeIndex>,
        indexed: bool,
        single_pass: bool,
        mut opened: Option<(scm_v1::NativeStoreOpen, WorkspaceState)>,
        before_rewrite: bool,
        recovery_required: bool,
    ) -> Result<CapturePlan> {
        for _ in 0..8 {
            let attempt = (|| {
                let plan = {
                    let _span = layrs_store_local::perf::span("capture.prepare");
                    let disk = || -> Result<_> {
                        Ok((
                            self.client.prepare_disk_capture_recovering(
                                &self.worktree_id,
                                SnapshotLimits::streaming(),
                                MutationStamp::fresh()?,
                                reason,
                                recovery_required,
                            )?,
                            None,
                            None,
                        ))
                    };
                    if index.is_none() && !indexed {
                        drop(opened.take());
                        disk()?
                    } else {
                        // Everything read before the scan comes from shared
                        // sessions, released before the folder is read (no
                        // Store lock is held while hashing).
                        let (store, read) = match opened.take() {
                            Some((store, state)) => (store, Some(state)),
                            None => (self.open_store()?, None),
                        };
                        let base = self.client.capture_base_with(&store, &self.worktree_id)?;
                        let state = match read {
                            Some(state) => state,
                            None => self.state_with(&store)?,
                        };
                        let step = super::references::base_step(&state)?;
                        let reader = NativeScmReader::new(&store)?;
                        let base_root = reader
                            .get_step(&step)?
                            .ok_or(NativeClientError::Missing("base Step"))?
                            .root_tree_id()
                            .clone();
                        // A capture that only records content first asks the
                        // status view, beside a sound catalog and with no
                        // repair pending (`capture_base_with`).
                        let viewed = single_pass && !before_rewrite && !reader.catalog_damaged()?;
                        drop(reader);
                        let store = (!viewed).then_some(store);
                        let read =
                            self.read_for_scan(store, &state, &step, &base_root, index.is_none())?;
                        let captured = match read {
                            None => {
                                layrs_store_local::perf::count("status_view.decided", 1);
                                Some((PreparedSnapshot::unchanged(base_root), None, None, None))
                            }
                            Some(mut read) => {
                                index = index.take().or(read.index.take());
                                match index.as_mut() {
                                    Some(index) => {
                                        // Before an operation rewrites the
                                        // folder, beside an unreadable pack,
                                        // the index does not prove that the
                                        // Store holds what it vouches for:
                                        // every file is read, and what the
                                        // Store cannot prove must be stored
                                        // again first (council s18 r2).
                                        if read.damaged && before_rewrite {
                                            index.clear();
                                        }
                                        if index.is_empty() {
                                            index.restore_margin(&self.checkout_root()?);
                                        }
                                        Some(self.capture_projection_indexed_from(
                                            &state,
                                            &base_root,
                                            read,
                                            SnapshotLimits::streaming(),
                                            index,
                                            single_pass,
                                        )?)
                                    }
                                    None => None,
                                }
                            }
                        };
                        match captured {
                            Some((snapshot, next, pending, session)) => {
                                let plan = self.client.prepare_capture_recovering(
                                    session,
                                    &base,
                                    snapshot,
                                    MutationStamp::fresh()?,
                                    reason,
                                    recovery_required,
                                )?;
                                (plan, next, pending)
                            }
                            None => disk()?,
                        }
                    }
                };
                let (plan, mut next, pending) = plan;
                let store_root = self.store_root();
                if let CapturePlan::Change(change) = &plan {
                    let _span = layrs_store_local::perf::span("capture.accept");
                    // The new Tree's projection and the next change index
                    // (both caches) are recorded while the capture is
                    // accepted: their work, proportional to the checkout,
                    // overlaps the acceptance (council s22). Recorded before
                    // the acceptance ends, a cache bound to a capture that
                    // then fails is only a miss for the next command.
                    let previous = index.as_ref();
                    let recorded = std::thread::scope(|scope| {
                        if let Some(pending) = &pending {
                            scope.spawn(move || pending.save(store_root));
                        }
                        let recording = next.take().zip(previous).map(|(next, previous)| {
                            let pending = pending.as_ref();
                            scope.spawn(move || {
                                let _span = layrs_store_local::perf::span("capture.index_record");
                                let mut next = next.build(previous, pending);
                                debug_assert!(
                                    next.every_entry_bound(),
                                    "a capture's index recorded before its acceptance ends is bound"
                                );
                                next.set_base_step(change.step_id());
                                // An idle capture that proved nothing new
                                // writes nothing.
                                let unchanged = next.same_entries(previous);
                                if !unchanged && next.save(store_root).is_err() {
                                    layrs_store_local::perf::count("capture.index_unsaved", 1);
                                }
                            })
                        });
                        let accepted = self.client.accept(change);
                        if let Some(recording) = recording {
                            let _ = recording.join();
                        }
                        accepted
                    });
                    recorded?;
                } else if let Some(pending) = &pending {
                    pending.save(store_root);
                }
                let next = next
                    .zip(index.as_ref())
                    .map(|(next, index)| next.build(index, pending.as_ref()));
                Ok((plan, next))
            })();
            match attempt {
                Err(
                    NativeClientError::StaleCapture
                    | NativeClientError::Store(layrs_store::scm::StoreError::CasMismatch { .. }),
                ) => continue,
                Ok((plan, next)) => {
                    // A change recorded its index while it was accepted
                    // (`next` was taken). Otherwise recorded now; a cache,
                    // so a failed write only makes the next capture read
                    // more. An idle capture that proved nothing new writes
                    // nothing.
                    let unchanged = match (&next, &index) {
                        (Some(next), Some(index)) => next.same_entries(index),
                        _ => false,
                    };
                    if let Some(mut next) = next.filter(|_| !unchanged) {
                        // The Step the index is now bound to the root of.
                        match &plan {
                            CapturePlan::Change(change) => next.set_base_step(change.step_id()),
                            CapturePlan::Unchanged { step_id } => next.set_base_step(step_id),
                        }
                        if next.save(self.store_root()).is_err() {
                            layrs_store_local::perf::count("capture.index_unsaved", 1);
                        }
                    }
                    return Ok(plan);
                }
                Err(error) => return Err(error),
            }
        }
        Err(NativeClientError::StaleCapture)
    }

    pub fn is_dirty(&self) -> Result<bool> {
        self.working_tree_changed()
    }

    pub fn needs_repair(&self) -> Result<bool> {
        let store = self.open_store()?;
        Ok(scm_v1::materialize::recovery_pending(
            &store,
            self.worktree_id(),
        )?)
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

/// Removes the Store a refused `initialize` created, only while it is that
/// Store (council s21 r1 to r3), through pinned handles only
/// (`remove_owned_folder`): the same folder, when its identity was read,
/// whose marker names this call's StoreId; when creation stopped before the
/// marker, only an empty folder. Its contents go through the pinned handle
/// and the `.layrs` name only once empty: a replacement is never removed,
/// and nothing is left under another name for a later capture to take.
fn remove_created_store(store_path: &Path, store_id: &StoreId, identity: Option<&str>) {
    let (Some(parent), Some(name)) = (store_path.parent(), store_path.file_name()) else {
        return;
    };
    let _ = scm_v1::remove_owned_folder(parent, name, identity, |folder| {
        match scm_v1::inspect(folder) {
            Ok(scm_v1::NativeStoreInspection::AbsentOrEmpty { .. }) => Some(false),
            Ok(
                scm_v1::NativeStoreInspection::NativeReady { marker, .. }
                | scm_v1::NativeStoreInspection::NativeInitializing { marker, .. },
            ) if marker.store_id() == store_id => Some(true),
            _ => None,
        }
    });
}
