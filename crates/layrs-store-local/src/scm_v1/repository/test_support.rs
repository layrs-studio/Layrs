//! Test support: writes that fail where a test says, and records no accepted
//! batch writes.
use super::*;

impl NativeScmRepository {
    pub fn with_fault_injector(
        root: impl AsRef<Path>,
        faults: Arc<dyn RepositoryFaultInjector>,
    ) -> Self {
        Self {
            faults,
            ..Self::new(root)
        }
    }

    pub fn with_cas_fault_injector(
        root: impl AsRef<Path>,
        cas_faults: Arc<dyn CasFaultInjector>,
    ) -> Self {
        Self {
            cas_faults,
            ..Self::new(root)
        }
    }

    pub fn with_fault_injectors(
        root: impl AsRef<Path>,
        faults: Arc<dyn RepositoryFaultInjector>,
        cas_faults: Arc<dyn CasFaultInjector>,
    ) -> Self {
        Self {
            cas_faults,
            ..Self::with_fault_injector(root, faults)
        }
    }
}

/// Stores and registers the objects, entities and admissions of `batch`
/// without validating what they reference, for tests of what a reader or an
/// audit answers about them. Moves no head and adds no GC root.
pub fn plant_records(root: impl AsRef<Path>, batch: &WriteBatch) -> Result<Vec<InstallOutcome>> {
    let store = crate::scm_v1::open_exclusive(root).map_err(native_backend)?;
    let held = store.begin_session_writer().map_err(corruption)?;
    let cas = NativeCasWriter::with_session_writer(&store, Arc::new(NoFaults), &held)
        .map_err(cas_backend)?;
    let catalog = Arc::clone(cas.catalog().map_err(cas_backend)?);
    publication::plan_file_records(&cas, &catalog, batch, &[], &Default::default())?;
    let (records, clock) = history::plan_history(&held, &cas, &catalog, batch)?;
    cas.plan_history(records, clock).map_err(cas_backend)?;
    let mut objects = batch.canonical_objects().iter();
    let outcomes = cas
        .put_ordered::<StoreError>(|| objects.next().map(|object| Ok(PutItem::Borrowed(object))))?
        .map_err(cas_backend)?;
    let publication = cas.take_publication().map_err(cas_backend)?;
    held.execute_batch("PRAGMA foreign_keys=OFF; BEGIN IMMEDIATE")
        .map_err(sql_backend)?;
    publication::register(&held, &publication)?;
    entities::insert_products(&held, batch)?;
    entities::insert_entities(&held, batch)?;
    let catalog = RegisteredCatalog::load(&held, cas.reader()).map_err(cas_backend)?;
    publication::admit(&held, batch, &catalog)?;
    held.execute_batch("COMMIT").map_err(sql_backend)?;
    crate::scm_v1::sqlite::finish_writer(held, store.layout().sqlite_path()).map_err(corruption)?;
    Ok(outcomes)
}
