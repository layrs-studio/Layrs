//! Pack consolidation: once a Store holds enough registered packs, the smallest
//! are written into one new pack, published durably, then one transaction
//! registers it, remaps every admission bitmap exactly from the old ordinals to
//! the new ones (the identities each Space admits are checked unchanged in the
//! same transaction, the old ones read from the old indexes and the new ones
//! from the new index) and unregisters the old packs. Their files, no longer
//! registered, are removed when the CAS is opened exclusively again, in the
//! same session. A reader holding an older catalog (the VFS between lock holds)
//! reloads it when a pack it names is gone, as git does.
use super::NativeStoreExclusive;
use super::cas::{
    AddedPack, Candidates, CasFaultInjector, Consolidation, NativeCas, NativeCasWriter,
    RegisteredCatalog,
};
use notes::Failures;
use register::register;
use std::sync::Arc;

mod left_out;
mod maintenance;
mod metadata_rewrite;
mod notes;
mod projection_trim;
mod register;

#[cfg(any(test, feature = "test-support"))]
pub use maintenance::maintain_with_pause;
pub use maintenance::{
    MaintenanceOutcome, maintain, maintain_explicit, maintenance_paused, maintenance_running,
    take_maintenance_due,
};
pub(crate) use maintenance::{idle_maintenance_lock, note_maintenance_due};
pub use metadata_rewrite::{MetadataRewrite, rewrite_metadata};
pub use projection_trim::{ProjectionTrim, trim_projections};

/// Candidates left out after a failure before giving up for this session.
const MAX_ATTEMPTS: usize = 3;

/// The packs left to consolidate once a batch that `added` one has committed,
/// decided from the batch's own catalog; `None` when there are too few. The
/// list of the packs left out is read only once there are enough.
pub(crate) fn left_to_consolidate(
    store: &NativeStoreExclusive,
    catalog: &RegisteredCatalog,
    added: Option<AddedPack>,
) -> Option<Candidates> {
    catalog.many_packs(added).then(|| {
        let excluded = left_out::positions(store.layout().metadata_dir(), catalog);
        catalog.candidates(&excluded, added)
    })
}

/// Consolidates the Store's packs if due. Returns the number of packs
/// consolidated (0 when none was due). `after_commit` runs right after the
/// registration commit (fault injection).
pub(crate) fn consolidate_if_due(
    store: &NativeStoreExclusive,
    faults: Arc<dyn CasFaultInjector>,
    after_commit: &dyn Fn() -> Result<(), String>,
) -> Result<usize, String> {
    let failures = Failures {
        metadata: store.layout().metadata_dir(),
        name: "consolidation-failed",
    };
    if failures.paused() {
        crate::perf::count("store.consolidation_paused", 1);
        return Ok(0);
    }
    let result = consolidate(store, faults, after_commit);
    failures.record(&result, |packs| *packs > 0);
    result
}

fn consolidate(
    store: &NativeStoreExclusive,
    faults: Arc<dyn CasFaultInjector>,
    after_commit: &dyn Fn() -> Result<(), String>,
) -> Result<usize, String> {
    let layout = store.layout();
    let cas =
        NativeCasWriter::with_fault_injector(store, faults).map_err(|error| error.to_string())?;
    let catalog = Arc::clone(cas.catalog().map_err(|error| error.to_string())?);
    let mut excluded = left_out::positions(layout.metadata_dir(), &catalog);
    for _ in 0..MAX_ATTEMPTS {
        let candidates = catalog
            .candidates(&excluded, None)
            .batch_group(cas.consolidation_budget());
        if candidates.is_empty() {
            return Ok(0);
        }
        // Told before any copy.
        let mut damaged = left_out::malformed(layout.sqlite_path(), &catalog, &candidates)?;
        if damaged.is_empty() {
            let _span = crate::perf::span("store.consolidate");
            match cas.consolidate_packs(&catalog, &candidates) {
                Ok(consolidation) => {
                    replace_packs(store, cas, &consolidation, after_commit)?;
                    // Removes the retired files.
                    drop(NativeCas::open_exclusive(store).map_err(|error| error.to_string())?);
                    crate::perf::count("store.consolidated_packs", candidates.len() as u64);
                    return Ok(candidates.len());
                }
                // A pack whose records cannot all be copied is damaged (fsck
                // reports it); the others still consolidate.
                Err(failure) => damaged.push(failure.pack.ok_or(failure.error.to_string())?),
            }
        }
        crate::perf::count("store.consolidation_skipped_pack", damaged.len() as u64);
        left_out::remember(store, &catalog, &damaged);
        excluded.extend(damaged);
    }
    Ok(0)
}

/// Registers the published pack in the place of those it was written from,
/// whose files `cas` lets go of: opening the CAS exclusively again removes
/// them.
fn replace_packs(
    store: &NativeStoreExclusive,
    cas: NativeCasWriter<'_>,
    consolidation: &Consolidation,
    after_commit: &dyn Fn() -> Result<(), String>,
) -> Result<(), String> {
    register(store, consolidation)?;
    after_commit()?;
    let packs = consolidation.packs.iter();
    let retired: Vec<_> = packs.map(|pack| pack.name.clone()).collect();
    cas.forget_packs(&retired);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use layrs_core::scm::{Chunk, StoreId};
    use layrs_store::scm::{CanonicalObject, TransactionId, WriteBatch};

    /// Pack files a consolidation left out before make no later batch open the
    /// CAS again to find nothing, nor start a maintenance pass.
    #[test]
    fn skipped_packs_are_not_left_to_consolidate() {
        let root = std::env::temp_dir().join(format!("layrs-skipped-packs-{}", std::process::id()));
        drop(super::super::init(&root, StoreId::parse("store:skipped").unwrap()).unwrap());
        super::super::set_inline_pack_limit(&root, Some(0));
        for number in 0..6_u8 {
            let chunk = CanonicalObject::ChunkRaw(Chunk::new(vec![number; 64]).unwrap());
            let transaction = TransactionId::new(format!("transaction:{number}")).unwrap();
            let batch = WriteBatch::new(transaction, vec![chunk], vec![], vec![], vec![]);
            super::super::plant_records(&root, &batch.unwrap()).unwrap();
        }
        let store = super::super::open_exclusive(&root).unwrap();
        let cas = NativeCas::open_exclusive(&store).unwrap();
        let catalog = cas.catalog().unwrap();
        let groups = || {
            let left = left_to_consolidate(&store, catalog, None).unwrap();
            let group = left.batch_group(cas.consolidation_budget());
            (group.len(), left.maintenance_due())
        };
        assert_eq!(groups(), (6, true));
        left_out::remember(&store, catalog, &[0, 1, 2, 3, 4]);
        assert_eq!(groups(), (0, false));
        drop(store);
        let _ = std::fs::remove_dir_all(&root);
    }
}
