//! What a Store keeps of its Space on a server: the last state it observed there
//! and the request whose outcome it does not know yet.
use super::*;

const FILE: &str = "native-remote.json";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Binding {
    pub(super) origin: String,
    pub(super) space_id: SpaceId,
    pub(super) client_id: ClientId,
    pub(super) clone_pending: bool,
    #[serde(default)]
    pub(super) observed: Option<SpaceBootstrap>,
    pub(super) pending: Option<SyncTransactionRequest>,
    pub(super) last_receipt: Option<SyncTransactionReceipt>,
}

impl Binding {
    pub(super) fn new(
        remote: &NativeRemote,
        space: &SpaceId,
        observed: Option<SpaceBootstrap>,
    ) -> Self {
        Self {
            origin: remote.origin.to_string(),
            space_id: space.clone(),
            client_id: ClientId::parse(format!("client:{}", uuid::Uuid::new_v4())).expect("UUID"),
            clone_pending: false,
            observed,
            pending: None,
            last_receipt: None,
        }
    }

    /// Refuses while the first receive of a clone has not finished.
    pub(super) fn require_cloned(&self) -> RemoteResult<()> {
        if self.clone_pending {
            return Err(NativeRemoteError::Invalid(
                "clone incomplete; receive to finish it first",
            ));
        }
        Ok(())
    }

    /// Refuses while a request waits whose exact retry moves references.
    pub(super) fn require_no_pending_reference(&self) -> RemoteResult<()> {
        let moves = |request: &SyncTransactionRequest| {
            request.view_mutation.is_some() || request.policy_root_mutation.is_some()
        };
        if self.pending.as_ref().is_some_and(moves) {
            return Err(NativeRemoteError::Invalid(
                "retry the pending reference publication before admitting candidates",
            ));
        }
        Ok(())
    }

    pub(super) fn require_nothing_pending(&self) -> RemoteResult<()> {
        if self.pending.is_some() {
            return Err(NativeRemoteError::Invalid(
                "retry pending publication before receive",
            ));
        }
        Ok(())
    }
}

impl NativeRemote {
    pub(super) fn binding(&self, workspace: &NativeWorkspace) -> RemoteResult<Binding> {
        self.binding_of(workspace, workspace.state()?.space.id())
    }

    /// The binding of `workspace`, which holds `space`; a new one when it has none.
    pub(super) fn binding_of(
        &self,
        workspace: &NativeWorkspace,
        space: &SpaceId,
    ) -> RemoteResult<Binding> {
        let Some(bytes) = binding_bytes(workspace)? else {
            return Ok(Binding::new(self, space, None));
        };
        let binding: Binding = serde_json::from_slice(&bytes)?;
        if binding.origin != self.origin.as_str() || &binding.space_id != space {
            return Err(NativeRemoteError::Invalid("remote binding mismatch"));
        }
        Ok(binding)
    }
}

pub(super) fn binding_path(workspace: &NativeWorkspace) -> PathBuf {
    workspace.store_root().join(FILE)
}

pub(super) fn binding_bytes(workspace: &NativeWorkspace) -> RemoteResult<Option<Vec<u8>>> {
    let path = binding_path(workspace);
    if path.try_exists()? {
        Ok(Some(bounded_file(&path, MAX_OBJECT)?))
    } else {
        Ok(None)
    }
}

/// Held by whoever reads the binding in order to replace it.
pub(super) fn remote_lock(workspace: &NativeWorkspace) -> RemoteResult<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(workspace.store_root().join("native-remote.lock"))?;
    fs2::FileExt::try_lock_exclusive(&file)?;
    Ok(file)
}

pub(super) fn save_binding(workspace: &NativeWorkspace, binding: &Binding) -> RemoteResult<()> {
    let written = write_beside(workspace, binding)?;
    layrs_store_local::rename(&written, &binding_path(workspace))?;
    #[cfg(unix)]
    File::open(workspace.store_root())?.sync_all()?;
    Ok(())
}

/// Saves the first binding of a Store, and refuses when it has one already.
pub(super) fn save_first_binding(
    workspace: &NativeWorkspace,
    binding: &Binding,
) -> RemoteResult<()> {
    let written = write_beside(workspace, binding)?;
    let linked = std::fs::hard_link(&written, binding_path(workspace));
    let _ = std::fs::remove_file(&written);
    Ok(linked?)
}

fn write_beside(workspace: &NativeWorkspace, binding: &Binding) -> RemoteResult<PathBuf> {
    let path = workspace
        .store_root()
        .join(format!("native-remote-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)?;
    file.write_all(&serde_json::to_vec(binding)?)?;
    file.sync_all()?;
    Ok(path)
}
