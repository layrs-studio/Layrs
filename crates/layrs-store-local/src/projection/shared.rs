//! Format-4 content family. This catalog never admits native SCM graph objects.
mod content;
mod maintenance;
mod staging;
use super::*;
use crate::{lock::StoreLock, secure_fs::PinnedDirectory};
#[cfg(test)]
pub(in crate::projection) use content::InstallationPoint;
use layrs_core::scm::{FileManifest, canonical_json};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    fs,
    io::{Read, Write},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

const SQL: &str = r#"
PRAGMA user_version=1;
CREATE TABLE family(singleton INTEGER PRIMARY KEY CHECK(singleton=1),marker BLOB NOT NULL) STRICT;
CREATE TABLE quota(singleton INTEGER PRIMARY KEY CHECK(singleton=1),bytes INTEGER NOT NULL CHECK(bytes>=0)) STRICT;
CREATE TABLE worktrees(id TEXT PRIMARY KEY,metadata_path TEXT NOT NULL UNIQUE,database_identity TEXT NOT NULL,marker BLOB NOT NULL,state TEXT NOT NULL CHECK(state IN ('initializing','ready'))) STRICT;
CREATE TABLE chunks(id TEXT PRIMARY KEY,bytes INTEGER NOT NULL CHECK(bytes>0 AND bytes<=1048576)) STRICT;
CREATE TABLE manifests(id TEXT PRIMARY KEY,file_id TEXT NOT NULL UNIQUE,bytes INTEGER NOT NULL,payload BLOB NOT NULL CHECK(length(payload)<=262144)) STRICT;
CREATE TABLE manifest_chunks(manifest_id TEXT NOT NULL REFERENCES manifests(id),ordinal INTEGER NOT NULL,chunk_id TEXT NOT NULL REFERENCES chunks(id),PRIMARY KEY(manifest_id,ordinal)) STRICT;
CREATE TABLE roots(id TEXT PRIMARY KEY,owner TEXT NOT NULL REFERENCES worktrees(id),database_identity TEXT NOT NULL,operation TEXT NOT NULL,digest TEXT NOT NULL,payload BLOB NOT NULL CHECK(length(payload)<=16777216)) STRICT;
CREATE TABLE root_manifests(root_id TEXT NOT NULL REFERENCES roots(id) ON DELETE CASCADE,manifest_id TEXT NOT NULL REFERENCES manifests(id),PRIMARY KEY(root_id,manifest_id)) STRICT;
CREATE TABLE reservations(id TEXT PRIMARY KEY,owner TEXT NOT NULL REFERENCES worktrees(id),operation TEXT NOT NULL,remaining INTEGER NOT NULL CHECK(remaining>=0)) STRICT;
CREATE TABLE installations(reservation TEXT NOT NULL REFERENCES reservations(id),file_id TEXT NOT NULL,payload BLOB NOT NULL CHECK(length(payload)<=8192),manifest BLOB CHECK(length(manifest)<=262144),published INTEGER NOT NULL CHECK(published IN (0,1)),PRIMARY KEY(reservation,file_id)) STRICT;
CREATE TABLE sweep(kind TEXT NOT NULL CHECK(kind IN ('chunks','manifests')),id TEXT NOT NULL,bytes INTEGER NOT NULL CHECK(bytes>=0),PRIMARY KEY(kind,id)) STRICT;
"#;

fn require_catalog_schema(c: &Connection) -> Result<()> {
    if c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))? != 1 {
        return Err(invalid("unsupported shared catalog schema version"));
    }
    let reference = Connection::open_in_memory()?;
    reference.execute_batch(SQL)?;
    if database::schema(c)? != database::schema(&reference)? {
        return Err(invalid("shared content schema fingerprint differs"));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PartialStoreIdentity {
    pub store_id: StoreId,
    pub space_id: SpaceId,
    pub origin: String,
    pub principal_id: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedQuota {
    pub bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedUsage {
    pub content_bytes: u64,
    pub reserved_bytes: u64,
    pub limit_bytes: u64,
    pub protection_roots: u64,
    /// Process-interruption safety does not qualify Windows power-loss durability.
    pub windows_power_loss_qualified: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FamilyMarker {
    schema_version: String,
    magic: String,
    format_version: u32,
    min_reader_version: u32,
    incarnation: String,
    identity: PartialStoreIdentity,
    root_identity: String,
    metadata_identity: String,
    database_identity: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Binding {
    pub root: PathBuf,
    pub incarnation: String,
    pub root_identity: String,
    pub metadata_path: PathBuf,
    pub database_identity: String,
}
#[derive(Clone)]
pub struct PartialStoreFamily {
    root: PathBuf,
    marker: FamilyMarker,
}
pub(super) struct Lease {
    family: PartialStoreFamily,
    _lock: StoreLock,
}
pub(super) struct Catalog {
    pub connection: Connection,
    pin: super::file::DatabasePin,
    _lock: StoreLock,
}

impl ProjectionStore {
    /// Format capability only; cache membership never grants remote authority.
    pub fn is_shared(&self) -> bool {
        self.marker.shared.is_some()
    }

    /// Return the bound family after validating the checkout, registry, private
    /// database and family identities through the ordinary reader access path.
    pub fn shared_family(&self) -> Result<Option<PartialStoreFamily>> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|access| {
            let family = access
                .held
                .family
                .as_ref()
                .map(|lease| lease.family.clone());
            access.verify()?;
            Ok(family)
        })
    }
}

pub(super) fn unique_id() -> Result<String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    Ok(format!(
        "{}-{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(invalid)?
            .as_nanos(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
pub(super) fn digest<T: Serialize>(value: &T) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update(b"layrs-partial-retention-v1\0");
    h.update(&canonical_json(value).map_err(invalid)?);
    Ok(h.finalize().to_hex().to_string())
}
fn bounded_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = crate::layout::open_read_no_follow(path)?;
    if file.metadata()?.len() > limit {
        return Err(invalid("shared metadata exceeds bound"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid("shared metadata grew beyond bound"));
    }
    Ok(bytes)
}

impl PartialStoreFamily {
    pub fn create(
        root: impl AsRef<Path>,
        identity: PartialStoreIdentity,
        quota: SharedQuota,
    ) -> Result<Self> {
        if quota.bytes > i64::MAX as u64 {
            return Err(invalid("quota exceeds SQLite integer range"));
        }
        format::validate_identity(&ProjectionIdentity {
            store_id: identity.store_id.clone(),
            worktree_id: WorktreeId::parse("worktree:validation").map_err(invalid)?,
            space_id: identity.space_id.clone(),
            origin: identity.origin.clone(),
            principal_id: identity.principal_id.clone(),
        })?;
        let root = std::path::absolute(root)?;
        let directory = PinnedDirectory::open(&root)?;
        if fs::read_dir(&root)?.next().is_some() {
            return Err(invalid("shared Store requires an empty directory"));
        }
        let metadata = directory.ensure_private_child("metadata".as_ref())?;
        for name in ["lifecycle.lock", "catalog.lock", "catalog.sqlite3"] {
            metadata.create_file(name.as_ref())?.file().sync_all()?;
        }
        let objects = directory.ensure_private_child("objects".as_ref())?;
        objects.ensure_private_child("chunks".as_ref())?;
        objects.ensure_private_child("manifests".as_ref())?;
        directory.ensure_private_child("staging".as_ref())?;
        directory.ensure_private_child("worktrees".as_ref())?;
        let marker = FamilyMarker {
            schema_version: "layrs.partial-store-family.v1".into(),
            magic: "LAYRS_NATIVE_STORE".into(),
            format_version: 4,
            min_reader_version: 4,
            incarnation: unique_id()?,
            identity,
            root_identity: directory.identity_token(),
            metadata_identity: metadata.identity_token(),
            database_identity: super::file::DatabasePin::open(
                &root.join("metadata/catalog.sqlite3"),
            )?
            .identity()
            .to_owned(),
        };
        let bytes = canonical_json(&marker).map_err(invalid)?;
        let mut c = database::connect(&root.join("metadata/catalog.sqlite3"), true)?;
        c.execute_batch("PRAGMA journal_mode=DELETE;")?;
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(SQL)?;
        tx.execute("INSERT INTO family VALUES(1,?1)", [&bytes])?;
        tx.execute("INSERT INTO quota VALUES(1,?1)", [quota.bytes])?;
        tx.commit()?;
        drop(c);
        metadata.sync()?;
        let mut marker_file = directory.create_file("FORMAT".as_ref())?;
        marker_file.file_mut().write_all(&bytes)?;
        marker_file.file().sync_all()?;
        directory.sync()?;
        Self::open(root)
    }
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let family = Self::read_bound(root.as_ref())?;
        let lease = family.lease(SessionMode::Shared)?;
        drop(lease.catalog(false)?);
        Ok(family)
    }
    /// Filesystem identities only; does not touch SQLite, even for hot journals.
    fn read_bound(root: &Path) -> Result<Self> {
        let root = std::path::absolute(root)?;
        let bytes = bounded_file(&root.join("FORMAT"), 65536)?;
        let marker: FamilyMarker = serde_json::from_slice(&bytes).map_err(invalid)?;
        if marker.schema_version != "layrs.partial-store-family.v1"
            || marker.magic != "LAYRS_NATIVE_STORE"
            || marker.format_version != 4
            || marker.min_reader_version != 4
            || canonical_json(&marker).map_err(invalid)? != bytes
        {
            return Err(invalid("unsupported shared PARTIAL Store format"));
        }
        let family = Self { root, marker };
        family.verify()?;
        let pin = super::file::DatabasePin::open(&family.root.join("metadata/catalog.sqlite3"))?;
        if pin.identity() != family.marker.database_identity {
            return Err(invalid("shared catalog replaced"));
        }
        Ok(family)
    }
    pub fn identity(&self) -> &PartialStoreIdentity {
        &self.marker.identity
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn usage(&self) -> Result<SharedUsage> {
        let lease = self.lease(SessionMode::Shared)?;
        usage(&lease.catalog(false)?.connection)
    }
    /// A member with no conversion behind it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_worktree(
        &self,
        root: impl AsRef<Path>,
        worktree_id: WorktreeId,
        initial: ProjectionSnapshot,
        selection: layrs_core::projection::ProjectionSelection,
    ) -> Result<ProjectionStore> {
        self.create_worktree_with_faults(root, worktree_id, initial, selection, &NoCreationFaults)
    }
    /// Fault hooks bracket durable registry/bootstrap and checkout marker publication.
    #[cfg(any(test, feature = "test-support"))]
    pub fn create_worktree_with_faults(
        &self,
        root: impl AsRef<Path>,
        worktree_id: WorktreeId,
        initial: ProjectionSnapshot,
        selection: layrs_core::projection::ProjectionSelection,
        faults: &dyn CreationFaults,
    ) -> Result<ProjectionStore> {
        format::create_shared(
            root.as_ref(),
            self,
            worktree_id,
            initial,
            &selection,
            None,
            faults,
        )
    }
    pub fn set_quota(&self, quota: SharedQuota) -> Result<()> {
        if quota.bytes > i64::MAX as u64 {
            return Err(invalid("quota out of range"));
        }
        let lease = self.lease(SessionMode::Shared)?;
        lease
            .catalog(true)?
            .connection
            .execute("UPDATE quota SET bytes=?1 WHERE singleton=1", [quota.bytes])?;
        Ok(())
    }
    pub(super) fn lease(&self, mode: SessionMode) -> Result<Lease> {
        let lock = StoreLock::acquire_existing(&self.root.join("metadata/lifecycle.lock"), mode)
            .map_err(invalid)?;
        self.verify()?;
        Ok(Lease {
            family: self.clone(),
            _lock: lock,
        })
    }
    fn verify(&self) -> Result<()> {
        if PinnedDirectory::open(&self.root)?.identity_token() != self.marker.root_identity
            || PinnedDirectory::open(&self.root.join("metadata"))?.identity_token()
                != self.marker.metadata_identity
            || bounded_file(&self.root.join("FORMAT"), 65536)?
                != canonical_json(&self.marker).map_err(invalid)?
        {
            return Err(invalid("shared Store identity changed"));
        }
        Ok(())
    }
    pub(super) fn binding(&self, worktree: &WorktreeId, database_identity: String) -> Binding {
        Binding {
            root: self.root.clone(),
            incarnation: self.marker.incarnation.clone(),
            root_identity: self.marker.root_identity.clone(),
            metadata_path: self.member_metadata(worktree),
            database_identity,
        }
    }
    /// Whether `marker` was made for a member of this very family.
    pub(super) fn owns(&self, marker: &format::Marker) -> bool {
        let (family, member) = (&self.marker.identity, &marker.identity);
        marker.shared.as_ref().is_some_and(|binding| {
            *binding == self.binding(&member.worktree_id, binding.database_identity.clone())
        }) && member.store_id == family.store_id
            && member.space_id == family.space_id
            && member.origin == family.origin
            && member.principal_id == family.principal_id
    }
    pub(super) fn member_metadata(&self, id: &WorktreeId) -> PathBuf {
        // IDs are not filesystem components (':' is invalid on Windows).
        let key = blake3::hash(id.as_str().as_bytes()).to_hex().to_string();
        self.root.join("worktrees").join(key).join("metadata")
    }
}
pub(super) fn for_store(store: &ProjectionStore) -> Result<Option<Lease>> {
    let lease = for_store_discovery(store)?;
    if let Some(lease) = &lease {
        drop(lease.catalog(false)?);
    }
    Ok(lease)
}
pub(super) fn for_store_discovery(store: &ProjectionStore) -> Result<Option<Lease>> {
    let Some(binding) = &store.marker.shared else {
        return Ok(None);
    };
    let family = PartialStoreFamily::read_bound(&binding.root)?;
    if !family.owns(&store.marker) {
        return Err(invalid("shared Worktree binding mismatch"));
    }
    Ok(Some(family.lease(SessionMode::Shared)?))
}
impl Lease {
    /// One catalog operation, with the family and file identities rechecked after
    /// success.
    pub(in crate::projection) fn with_content_catalog<T>(
        &self,
        write: bool,
        operation: impl FnOnce(&mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut catalog = self.catalog(write)?;
        let value = operation(&mut catalog.connection)?;
        catalog
            .pin
            .verify(&self.family.root.join("metadata/catalog.sqlite3"))?;
        self.family.verify()?;
        Ok(value)
    }
    pub(super) fn recovery_marker_digest(&self) -> Result<String> {
        self.verify()?;
        let mut digest = blake3::Hasher::new();
        digest.update(b"layrs-projection-recovery-family-v1\0");
        digest.update(&canonical_json(&self.family.marker).map_err(invalid)?);
        Ok(format!("blake3:{}", digest.finalize()))
    }
    pub(in crate::projection) fn family_root(&self) -> &Path {
        &self.family.root
    }
    pub(super) fn usage(&self) -> Result<SharedUsage> {
        self.with_content_catalog(false, |c| usage(c))
    }
    /// A rollback error cannot identify the catalog version or its staged
    /// owners. Never infer permission for recovery from that error alone.
    pub(super) fn catalog(&self, write: bool) -> Result<Catalog> {
        let mode = if write {
            SessionMode::Exclusive
        } else {
            SessionMode::Shared
        };
        let lock =
            StoreLock::acquire_existing(&self.family.root.join("metadata/catalog.lock"), mode)
                .map_err(invalid)?;
        self.family.verify()?;
        let path = self.family.root.join("metadata/catalog.sqlite3");
        let pin = super::file::DatabasePin::open(&path)?;
        if pin.identity() != self.family.marker.database_identity {
            return Err(invalid("shared catalog replaced"));
        }
        // Keep the exclusive catalog gate across RO validation and RW opening:
        // no RW setup pragma may recover a hot catalog of an unknown version.
        if write {
            let read = database::connect(&path, false)?;
            self.validate_catalog(&read)?;
            read.close().map_err(|(_, error)| error)?;
            pin.verify(&path)?;
            self.family.verify()?;
        }
        let c = database::connect(&path, write)?;
        self.validate_catalog(&c)?;
        Ok(Catalog {
            connection: c,
            pin,
            _lock: lock,
        })
    }
    fn validate_catalog(&self, c: &Connection) -> Result<()> {
        require_catalog_schema(c)?;
        let bytes: Vec<u8> = c.query_row(
            "SELECT marker FROM family WHERE singleton=1 AND length(marker)<=65536",
            [],
            |r| r.get(0),
        )?;
        if bytes != canonical_json(&self.family.marker).map_err(invalid)? {
            return Err(invalid("shared catalog marker mismatch"));
        }
        Ok(())
    }
    pub(super) fn verify(&self) -> Result<()> {
        self.family.verify()
    }
    pub(super) fn register(&self, marker: &format::Marker, ready: bool) -> Result<()> {
        let binding = marker
            .shared
            .as_ref()
            .ok_or_else(|| invalid("missing family binding"))?;
        let catalog = self.catalog(true)?;
        let payload = marker.bytes()?;
        catalog.connection.execute("INSERT INTO worktrees(id,metadata_path,database_identity,marker,state) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO NOTHING", params![marker.identity.worktree_id.as_str(), binding.metadata_path.to_string_lossy(), binding.database_identity, payload, if ready { "ready" } else { "initializing" }])?;
        let (path, identity, old): (String, String, Vec<u8>) = catalog.connection.query_row(
            "SELECT metadata_path,database_identity,marker FROM worktrees WHERE id=?1",
            [marker.identity.worktree_id.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        if path != binding.metadata_path.to_string_lossy()
            || identity != binding.database_identity
            || old != payload
        {
            return Err(invalid("Worktree registration collision"));
        }
        if ready {
            catalog.connection.execute(
                "UPDATE worktrees SET state='ready' WHERE id=?1",
                [marker.identity.worktree_id.as_str()],
            )?;
        }
        Ok(())
    }
    /// `ready` or `initializing`, once the registration is proven to be the one
    /// of `marker`.
    pub(super) fn registered_state(&self, marker: &format::Marker) -> Result<String> {
        self.with_content_catalog(false, |c| {
            let (payload, path, identity, state): (Vec<u8>, String, String, String) = c.query_row(
                "SELECT marker,metadata_path,database_identity,state FROM worktrees WHERE id=?1 AND length(marker)<=65536",
                [marker.identity.worktree_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            let bound = marker.shared.as_ref().is_some_and(|binding| {
                Path::new(&path) == binding.metadata_path && identity == binding.database_identity
            });
            if !bound || payload != marker.bytes()? {
                return Err(invalid("Worktree registration differs from locator"));
            }
            Ok(state)
        })
    }
    /// The members whose creation in `root` was interrupted.
    pub(super) fn initializing_at(&self, root: &Path) -> Result<Vec<format::Marker>> {
        self.with_content_catalog(false, |c| {
            let mut q = c.prepare("SELECT marker FROM worktrees WHERE state='initializing' AND length(marker)<=65536 ORDER BY id")?;
            let mut found = Vec::new();
            for bytes in q.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
                let marker = format::parse_marker_bytes(&bytes?)?;
                if Path::new(&marker.checkout_root) == root {
                    found.push(marker);
                }
            }
            Ok(found)
        })
    }
    /// Drops what an interrupted member had in the catalog, and the member.
    pub(super) fn unregister(&self, owner: &WorktreeId) -> Result<()> {
        self.with_content_catalog(true, |c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            for owned in [
                "DELETE FROM roots WHERE owner=?1",
                "DELETE FROM reservations WHERE owner=?1",
                "DELETE FROM worktrees WHERE id=?1 AND state='initializing'",
            ] {
                tx.execute(owned, [owner.as_str()])?;
            }
            Ok(tx.commit()?)
        })
    }
    pub(super) fn reservations(&self, owner: &WorktreeId) -> Result<Vec<String>> {
        self.with_content_catalog(false, |c| {
            let mut q = c.prepare("SELECT id FROM reservations WHERE owner=?1 ORDER BY id")?;
            let ids = q.query_map([owner.as_str()], |r| r.get(0))?;
            Ok(ids.collect::<rusqlite::Result<_>>()?)
        })
    }
    pub(super) fn reserve(
        &self,
        owner: &WorktreeId,
        operation: &str,
        bytes: u64,
    ) -> Result<String> {
        let id = unique_id()?;
        self.with_content_catalog(true, |c| {
            let current = usage(c)?;
            if current
                .content_bytes
                .checked_add(current.reserved_bytes)
                .and_then(|n| n.checked_add(bytes))
                .is_none_or(|n| n > current.limit_bytes)
                || fs2::available_space(&self.family.root)?
                    < current.reserved_bytes.saturating_add(bytes)
            {
                return Err(invalid(
                    "partial_store_quota: insufficient unreserved capacity",
                ));
            }
            c.execute(
                "INSERT INTO reservations VALUES(?1,?2,?3,?4)",
                params![id, owner.as_str(), operation, bytes],
            )?;
            Ok(())
        })?;
        Ok(id)
    }
    pub(in crate::projection) fn ensure_reservation_capacity(
        &self,
        id: &str,
        owner: &WorktreeId,
        minimum: u64,
    ) -> Result<()> {
        self.with_content_catalog(true, |c| {
            let remaining: u64 = c.query_row(
                "SELECT remaining FROM reservations WHERE id=?1 AND owner=?2",
                params![id, owner.as_str()],
                |r| r.get(0),
            )?;
            self.grow_reservation(c, id, remaining, minimum)
        })
    }
    fn grow_reservation(
        &self,
        c: &Connection,
        id: &str,
        remaining: u64,
        minimum: u64,
    ) -> Result<()> {
        let delta = minimum.saturating_sub(remaining);
        if delta == 0 {
            return Ok(());
        }
        let used = usage(c)?;
        if used
            .content_bytes
            .checked_add(used.reserved_bytes)
            .and_then(|n| n.checked_add(delta))
            .is_none_or(|n| n > used.limit_bytes)
            || fs2::available_space(&self.family.root)? < used.reserved_bytes.saturating_add(delta)
        {
            return Err(invalid(
                "partial_store_quota: acquisition requires additional reserved capacity; resume after increasing capacity or release preparation",
            ));
        }
        c.execute(
            "UPDATE reservations SET remaining=remaining+?1 WHERE id=?2",
            params![delta, id],
        )?;
        Ok(())
    }
    pub(super) fn release_reservation(&self, id: &str, owner: &WorktreeId) -> Result<()> {
        self.with_content_catalog(true, |c| {
            if c.query_row(
                "SELECT EXISTS(SELECT 1 FROM installations WHERE reservation=?1)",
                [id],
                |r| r.get::<_, bool>(0),
            )? {
                return Err(invalid(
                    "shared installation remains pending; reservation retained",
                ));
            }
            c.execute(
                "DELETE FROM reservations WHERE id=?1 AND owner=?2",
                params![id, owner.as_str()],
            )?;
            Ok(())
        })
    }
}
fn usage(c: &Connection) -> Result<SharedUsage> {
    let content_bytes: u64 = c.query_row("SELECT COALESCE((SELECT SUM(bytes) FROM chunks),0)+COALESCE((SELECT SUM(length(payload)) FROM manifests),0)+COALESCE((SELECT SUM(bytes) FROM sweep),0)", [], |r| r.get(0))?;
    Ok(SharedUsage {
        content_bytes,
        reserved_bytes: c.query_row(
            "SELECT COALESCE(SUM(remaining),0) FROM reservations",
            [],
            |r| r.get(0),
        )?,
        limit_bytes: c.query_row("SELECT bytes FROM quota WHERE singleton=1", [], |r| {
            r.get(0)
        })?,
        protection_roots: c.query_row("SELECT COUNT(*) FROM roots", [], |r| r.get(0))?,
        windows_power_loss_qualified: false,
    })
}
