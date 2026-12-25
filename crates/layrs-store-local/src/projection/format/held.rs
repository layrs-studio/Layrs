//! A partial checkout while an operation works on it.
use super::*;
use rusqlite::Connection;

/// A partial checkout under its owner lock: its files and its family, the very
/// ones its marker was made for. No database is open.
pub(in crate::projection) struct Held {
    pub(in crate::projection) store: ProjectionStore,
    checkout: PinnedDirectory,
    control: PinnedDirectory,
    format: DatabasePin,
    metadata: PinnedDirectory,
    pub(in crate::projection) database: DatabasePin,
    _owner: StoreLock,
    // Fields drop in order: the owner lock is released before an exclusive
    // family reconciler can acquire the lifecycle.
    pub(in crate::projection) family: Option<shared::Lease>,
}
impl Held {
    pub(in crate::projection) fn open(store: &ProjectionStore, mode: SessionMode) -> Result<Self> {
        let (root, marker) = (&store.root, &store.marker);
        if root.to_str() != Some(marker.checkout_root.as_str()) {
            return Err(invalid("projection checkout root moved"));
        }
        let family = shared::for_store_discovery(store)?;
        let path = marker.metadata_path(root);
        let owner = StoreLock::acquire_existing(&path.join("layrs.lock"), mode).map_err(invalid)?;
        let held = Self {
            store: store.clone(),
            checkout: PinnedDirectory::open(root)?,
            control: PinnedDirectory::open(&root.join(".layrs"))?,
            format: DatabasePin::open(&root.join(".layrs/FORMAT"))?,
            metadata: PinnedDirectory::open(&path)?,
            database: DatabasePin::open(&path.join(DATABASE))?,
            _owner: owner,
            family,
        };
        if held.checkout.identity_token() != marker.checkout_identity
            || held.control.identity_token() != marker.store_identity
            || !marker.binds(&held.metadata, &held.database)
        {
            return Err(invalid("projection directory or database replaced"));
        }
        held.verify()?;
        Ok(held)
    }

    /// Nothing was replaced since it was opened. No SQL.
    pub(in crate::projection) fn verify(&self) -> Result<()> {
        self.checkout.verify_path_identity()?;
        self.control.verify_path_identity()?;
        self.format.verify(&self.store.root.join(".layrs/FORMAT"))?;
        if read_marker(&self.store.root)? != self.store.marker {
            return Err(invalid("projection FORMAT changed"));
        }
        self.metadata.verify_path_identity()?;
        self.database.verify(&self.database_path())?;
        self.family.as_ref().map_or(Ok(()), shared::Lease::verify)
    }

    pub(super) fn database_path(&self) -> PathBuf {
        let marker = &self.store.marker;
        marker.metadata_path(&self.store.root).join(DATABASE)
    }

    pub(in crate::projection) fn connect(&self, write: bool) -> Result<Connection> {
        database::connect(&self.database_path(), write)
    }

    /// The lease of a member's family.
    pub(in crate::projection) fn lease(&self) -> Result<&shared::Lease> {
        self.family
            .as_ref()
            .ok_or_else(|| invalid("this partial checkout has no family"))
    }

    /// Whether its family counts it as ready; a checkout alone always is.
    pub(super) fn is_ready(&self) -> Result<bool> {
        let Some(lease) = &self.family else {
            return Ok(true);
        };
        Ok(lease.registered_state(&self.store.marker)? == "ready")
    }

    /// `store` is the checkout held, and `connection` its database.
    pub(in crate::projection) fn validate(
        &self,
        connection: &Connection,
        store: &ProjectionStore,
    ) -> Result<()> {
        if self.store != *store {
            return Err(invalid("operation on another partial checkout"));
        }
        self.verify()?;
        database::require_known_schema(connection)
    }

    fn require_accepted(&self, connection: &Connection) -> Result<()> {
        database::validate(connection, &self.store.marker)?;
        conversion::require_accepted(connection, &self.store)
    }

    /// Opens its database. A writer may recover a journal: a read-only look
    /// comes first, and refuses one.
    pub(super) fn access(self, mode: SessionMode) -> Result<Access> {
        let write = mode == SessionMode::Exclusive;
        if write {
            self.require_accepted(&self.connect(false)?)?;
            self.verify()?;
        }
        let connection = self.connect(write)?;
        self.require_accepted(&connection)?;
        let access = Access {
            connection,
            held: self,
        };
        access.verify()?;
        Ok(access)
    }
}

pub(in crate::projection) struct Access {
    // Closed before the locks are released.
    pub connection: Connection,
    pub held: Held,
}
impl Access {
    /// Borrow the already-held owner and family together with the connection.
    /// No authority is inferred from an arbitrary caller transaction.
    pub(in crate::projection) fn with_content<T>(
        &mut self,
        operation: impl FnOnce(&mut Connection, &Held) -> Result<T>,
    ) -> Result<T> {
        self.verify()?;
        operation(&mut self.connection, &self.held)
    }

    /// All operation paths, including early errors after COMMIT, end here.
    /// The connection is positively closed before the owner/family scopes drop.
    pub fn run<T>(mut self, operation: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = operation(&mut self);
        let result = result.and_then(|value| self.verify().map(|_| value));
        connection::finish(self.connection, result)
    }

    pub fn verify(&self) -> Result<()> {
        self.held.verify()?;
        database::require_known_schema(&self.connection)
    }
}

/// The family of the content an operation reads: the one it holds already, or
/// one leased for this read.
#[allow(clippy::large_enum_variant)] // One short-lived value per operation.
pub(in crate::projection) enum ContentFamily<'a> {
    Borrowed(Option<&'a shared::Lease>),
    Owned(Option<shared::Lease>),
}
impl ContentFamily<'_> {
    pub(in crate::projection) fn as_ref(&self) -> Option<&shared::Lease> {
        match self {
            Self::Borrowed(lease) => *lease,
            Self::Owned(lease) => lease.as_ref(),
        }
    }
}

pub(in crate::projection) fn content_family<'a>(
    c: &Connection,
    store: &ProjectionStore,
    held: Option<&'a Held>,
) -> Result<ContentFamily<'a>> {
    if let Some(held) = held {
        held.validate(c, store)?;
        Ok(ContentFamily::Borrowed(held.family.as_ref()))
    } else {
        database::require_known_schema(c)?;
        Ok(ContentFamily::Owned(shared::for_store(store)?))
    }
}
