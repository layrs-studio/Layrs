use super::*;
mod connection;
mod family;
mod held;
mod recovery;
use crate::{
    layout::{open_read_no_follow, sync_directory},
    lock::StoreLock,
    secure_fs::PinnedDirectory,
};
pub(super) use family::create as create_shared;
use file::DatabasePin;
pub(in crate::projection) use held::{Access, Held, content_family};
pub use recovery::{
    ProjectionInspection, ProjectionRecovery, ProjectionRecoveryReason, RecoveryBinding,
};
use std::{
    fs,
    io::{Read, Write},
};
const DATABASE: &str = "projection.sqlite3";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Marker {
    schema_version: String,
    magic: String,
    format_version: u32,
    min_reader_version: u32,
    pub identity: ProjectionIdentity,
    pub(super) checkout_root: String,
    checkout_identity: String,
    store_identity: String,
    pub(super) metadata_identity: String,
    pub initial_snapshot_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    initial_selection_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) shared: Option<shared::Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) import_digest: Option<String>,
}
impl Marker {
    pub(super) fn checkout_identity(&self) -> &str {
        &self.checkout_identity
    }
    pub(super) fn metadata_path(&self, root: &Path) -> PathBuf {
        self.shared
            .as_ref()
            .map(|b| b.metadata_path.clone())
            .unwrap_or_else(|| root.join(".layrs/metadata"))
    }
    /// Whether these are the private metadata and database the marker was made for.
    pub(super) fn binds(&self, metadata: &PinnedDirectory, database: &DatabasePin) -> bool {
        metadata.identity_token() == self.metadata_identity
            && self
                .shared
                .as_ref()
                .is_none_or(|binding| binding.database_identity == database.identity())
    }
    pub(super) fn validate_initial_selection(
        &self,
        selection: &layrs_core::projection::ProjectionSelection,
    ) -> Result<()> {
        let digest = if matches!(selection, layrs_core::projection::ProjectionSelection::All) {
            None
        } else {
            Some(selection::initial_digest(selection)?)
        };
        if self.initial_selection_digest != digest {
            return Err(invalid("initial selection differs from FORMAT"));
        }
        Ok(())
    }
    pub fn bytes(&self) -> Result<Vec<u8>> {
        layrs_core::scm::canonical_json(self).map_err(invalid)
    }
    pub(super) fn validate(&self) -> Result<()> {
        if self.schema_version != "layrs.projection-store-format.v1"
            || self.magic != "LAYRS_NATIVE_STORE"
            || !matches!(
                (
                    self.format_version,
                    self.min_reader_version,
                    self.shared.is_some()
                ),
                (3, 3, false) | (4, 4, true)
            )
            || (self.import_digest.is_some() && self.shared.is_none())
        {
            return Err(invalid("unsupported projection FORMAT"));
        }
        validate_identity(&self.identity)
    }
}
pub(super) fn validate_identity(i: &ProjectionIdentity) -> Result<()> {
    let authority = i
        .origin
        .strip_prefix("https://")
        .or_else(|| i.origin.strip_prefix("http://127.0.0.1:"))
        .ok_or_else(|| invalid("projection origin must be HTTPS or explicit loopback HTTP"))?;
    if authority.is_empty()
        || authority.contains(['@', '/', '?', '#'])
        || i.origin.len() > 4096
        || i.origin
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid(
            "projection origin must be an exact origin without credentials/path",
        ));
    }
    if i.principal_id.is_empty()
        || i.principal_id.len() > 256
        || i.principal_id
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid("invalid projection Principal identity"));
    }
    Ok(())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreationPoint {
    MarkerDurable,
    DatabaseDurable,
}
pub trait CreationFaults {
    fn check(&self, point: CreationPoint) -> io::Result<()>;
}
pub struct NoCreationFaults;
impl CreationFaults for NoCreationFaults {
    fn check(&self, _: CreationPoint) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn create_selected(
    root: &Path,
    identity: ProjectionIdentity,
    initial: ProjectionSnapshot,
    selection: &layrs_core::projection::ProjectionSelection,
    faults: &dyn CreationFaults,
) -> Result<ProjectionStore> {
    validate_identity(&identity)?;
    initial.canonical_bytes()?;
    selection.validate_snapshot(&initial)?;
    if initial
        .entries
        .iter()
        .any(|e| e.state == layrs_core::projection::EntryState::Materialized)
    {
        return Err(invalid(
            "initial projection cannot claim materialized files before physical installation",
        ));
    }
    validate_platform(&initial)?;
    require_fresh_control(root)?;
    let checkout = crate::scm_v1::checkout::CheckoutReader::open(root, None)?;
    let root = checkout.root().to_owned();
    let store_path = root.join(".layrs");
    // create_dir is exclusive: no existing metadata, including an empty directory
    // or what an interrupted creation left, is adopted.
    fs::create_dir(&store_path)?;
    sync_directory(&root)?;
    let store = PinnedDirectory::open(&store_path)?;
    let metadata = store.ensure_child("metadata".as_ref())?;
    let lock = metadata.create_file("layrs.lock".as_ref())?;
    lock.file().sync_all()?;
    metadata.sync()?;
    let _lock = StoreLock::acquire_existing(
        &store_path.join("metadata/layrs.lock"),
        SessionMode::Exclusive,
    )
    .map_err(invalid)?;
    let marker = Marker {
        schema_version: "layrs.projection-store-format.v1".into(),
        magic: "LAYRS_NATIVE_STORE".into(),
        format_version: 3,
        min_reader_version: 3,
        shared: None,
        import_digest: None,
        identity,
        checkout_root: root
            .to_str()
            .ok_or_else(|| invalid("non-UTF8 checkout root"))?
            .into(),
        checkout_identity: checkout.identity(),
        store_identity: store.identity_token(),
        metadata_identity: metadata.identity_token(),
        initial_snapshot_digest: database::digest(0, None, &initial.canonical_bytes()?),
        initial_selection_digest: if matches!(
            selection,
            layrs_core::projection::ProjectionSelection::All
        ) {
            None
        } else {
            Some(selection::initial_digest(selection)?)
        },
    };
    let mut file = store.create_file("FORMAT".as_ref())?;
    file.file_mut().write_all(&marker.bytes()?)?;
    file.file().sync_all()?;
    store.sync()?;
    faults.check(CreationPoint::MarkerDurable)?;
    let db = metadata.create_file(DATABASE.as_ref())?;
    db.file().sync_all()?;
    drop(db);
    metadata.sync()?;
    let mut connection = database::connect(&store_path.join("metadata").join(DATABASE), true)?;
    database::initialize(&mut connection, &marker, &initial, selection)?;
    drop(connection);
    crate::layout::open_read_write_no_follow(&store_path.join("metadata").join(DATABASE))?
        .sync_all()?;
    metadata.sync()?;
    faults.check(CreationPoint::DatabaseDurable)?;
    store.verify_path_identity()?;
    metadata.verify_path_identity()?;
    drop(_lock);
    open(&root)
}
fn validate_platform(snapshot: &ProjectionSnapshot) -> Result<()> {
    if cfg!(windows)
        && snapshot.path_semantics != layrs_core::projection::PathSemantics::PortableWindows
    {
        return Err(invalid(
            "Windows projection requires portable Windows path semantics",
        ));
    }
    Ok(())
}
const COMPLETE_CHECKOUT: &str = "this project has its whole history, and this command is for a \
     partial checkout (`layrs remote clone-partial` makes one). Use `layrs status` here";

pub(super) fn read_marker(root: &Path) -> Result<Marker> {
    let control = root.join(".layrs");
    // Rooms and Worktrees of a complete Store have a file there.
    if fs::symlink_metadata(&control)?.is_file() {
        return Err(invalid(COMPLETE_CHECKOUT));
    }
    let file = open_read_no_follow(&control.join("FORMAT"))?;
    if file.metadata()?.len() > 64 * 1024 {
        return Err(invalid("projection FORMAT too large"));
    }
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 64 * 1024 {
        return Err(invalid("projection FORMAT grew beyond limit"));
    }
    parse_marker_bytes(&bytes)
}

/// Parse bounded canonical FORMAT data only. This neither observes nor binds a
/// filesystem object and grants no database, backend, or readiness authority.
pub(super) fn parse_marker_bytes(bytes: &[u8]) -> Result<Marker> {
    if bytes.len() > 64 * 1024 {
        return Err(invalid("projection FORMAT too large"));
    }
    let marker: Marker =
        serde_json::from_slice(bytes).map_err(|error| {
            match serde_json::from_slice::<crate::scm_v1::FormatMarker>(bytes) {
                Ok(_) => invalid(COMPLETE_CHECKOUT),
                Err(_) => invalid(error),
            }
        })?;
    marker.validate()?;
    if marker.bytes()? != bytes {
        return Err(invalid("projection FORMAT is not canonical"));
    }
    Ok(marker)
}
pub(super) fn open(root: &Path) -> Result<ProjectionStore> {
    let root = std::path::absolute(root)?;
    let marker = read_marker(&root)?;
    let result = ProjectionStore { root, marker };
    if result.marker.shared.is_some() {
        // Exclusive access settles what an interrupted operation left reserved.
        access(&result, SessionMode::Exclusive)?.run(|_| Ok(()))?;
    }
    let current = result.state()?;
    validate_platform(&current.snapshot)?;
    Ok(result)
}
/// Opens a checkout whatever it has pending, and settles nothing.
pub(super) fn open_for_recovery(root: &Path) -> Result<ProjectionStore> {
    let root = std::path::absolute(root)?;
    let marker = read_marker(&root)?;
    let result = ProjectionStore { root, marker };
    access(&result, SessionMode::Shared)?.run(|access| {
        let current = database::current(&access.connection)?;
        validate_platform(&current.snapshot)
    })?;
    Ok(result)
}
pub(super) fn access(store: &ProjectionStore, mode: SessionMode) -> Result<Access> {
    let held = Held::open(store, mode)?;
    if !held.is_ready()? {
        return Err(invalid("Worktree registration is not ready"));
    }
    let access = held.access(mode)?;
    if mode == SessionMode::Exclusive {
        let family = access.held.family.as_ref();
        retention::settle_with_lease(&access.connection, store, family)?;
    }
    Ok(access)
}
fn require_fresh_control(root: &Path) -> Result<()> {
    match fs::symlink_metadata(root.join(".layrs")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(invalid("creation requires a fresh control directory")),
    }
}
