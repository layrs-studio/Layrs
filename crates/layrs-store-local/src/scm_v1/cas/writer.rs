//! The CAS under the exclusive Store lock.
use super::*;

/// Mutating CAS view whose lifetime is fenced by an exclusive Store
/// capability. It cannot survive the lock that authorizes publication or
/// staging maintenance.
pub struct NativeCasWriter<'store> {
    cas: NativeCas,
    exclusive: &'store NativeStoreExclusive,
}

impl fmt::Debug for NativeCasWriter<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NativeCasWriter")
            .field("cas", &self.cas)
            .finish_non_exhaustive()
    }
}

impl Deref for NativeCasWriter<'_> {
    type Target = NativeCas;

    fn deref(&self) -> &Self::Target {
        &self.cas
    }
}

impl NativeCasWriter<'_> {
    pub(crate) fn store_id(&self) -> &layrs_core::scm::StoreId {
        self.exclusive.store_id()
    }

    /// Borrows the verified CAS read surface while retaining the writer's
    /// exclusive Store capability as the lifetime fence.
    pub(crate) fn reader(&self) -> &NativeCas {
        &self.cas
    }
}

impl<'store> NativeCasWriter<'store> {
    pub(crate) fn open(store: &'store NativeStoreExclusive) -> CasResult<Self> {
        Self::with_fault_injector(store, Arc::new(NoFaults))
    }

    pub fn with_fault_injector(
        store: &'store NativeStoreExclusive,
        faults: Arc<dyn CasFaultInjector>,
    ) -> CasResult<Self> {
        Self::open_with(store, faults, None)
    }

    /// `with_fault_injector` reading the registered catalog through
    /// `writer`, the session's own writer: a held materialization session
    /// has committed its journal there, and a read-only open refuses a WAL
    /// not yet checkpointed.
    pub(crate) fn with_session_writer(
        store: &'store NativeStoreExclusive,
        faults: Arc<dyn CasFaultInjector>,
        writer: &rusqlite::Connection,
    ) -> CasResult<Self> {
        Self::open_with(store, faults, Some(writer))
    }

    fn open_with(
        store: &'store NativeStoreExclusive,
        faults: Arc<dyn CasFaultInjector>,
        writer: Option<&rusqlite::Connection>,
    ) -> CasResult<Self> {
        store
            .verify_filesystem_identity()
            .map_err(|error| io_error("verify Store binding", store.layout().root(), error))?;
        let mut cas = NativeCas::open_layout(store.layout(), store.store_id(), faults, None)?;
        // The writer's snapshot of what is registered, taken under the
        // exclusive lock: no other writer can register anything until this
        // capability ends.
        let catalog = Arc::new(match writer {
            Some(writer) => RegisteredCatalog::load(writer, &cas)?,
            None => {
                let connection = super::super::sqlite::open_read_only(
                    store.layout().sqlite_path(),
                    std::time::Duration::from_secs(5),
                )
                .map_err(|error| catalog_connection_error(store.layout(), error))?;
                RegisteredCatalog::load(&connection, &cas)?
            }
        });
        cas.remove_staging_leftovers();
        cas.collect_orphan_packs(&catalog);
        cas.catalog = Some(catalog);
        store
            .verify_filesystem_identity()
            .map_err(|error| io_error("verify Store binding", store.layout().root(), error))?;
        Ok(Self {
            cas,
            exclusive: store,
        })
    }
}
