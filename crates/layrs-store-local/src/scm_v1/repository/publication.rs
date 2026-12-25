//! The packs and loose objects of a batch: what they will hold, their
//! registration, and which Spaces may read them.
use super::*;
use crate::scm_v1::cas::{
    FileRecordPlan, LooseInstall, check_bitmap, kind_code, raw_digest, set_bit,
};
use std::collections::{BTreeMap, btree_map::Entry};

/// The external `chunks` of `batch` in the file domain: those its whole
/// manifests name, and those no manifest of the batch names whose registered
/// record is whole (the domain that record declares).
pub(crate) fn whole_external_chunks(
    batch: &WriteBatch,
    chunks: &[(ChunkId, u64)],
    catalog: &RegisteredCatalog,
) -> HashSet<ChunkId> {
    let mut whole = HashSet::new();
    let mut named = HashSet::new();
    for object in batch.canonical_objects() {
        if let CanonicalObject::FileManifest(manifest) = object {
            for chunk in manifest.chunks() {
                named.insert(chunk.chunk_id());
                if manifest.chunks_are_whole() {
                    whole.insert(chunk.chunk_id().clone());
                }
            }
        }
    }
    for (id, _) in chunks {
        if !named.contains(id) && catalog.whole_record(id) {
            whole.insert(id.clone());
        }
    }
    whole
}

/// Plans which objects of the batch become file records, from the writer's
/// registered snapshot.
pub(super) fn plan_file_records(
    cas: &NativeCasWriter<'_>,
    catalog: &RegisteredCatalog,
    batch: &WriteBatch,
    chunks: &[(ChunkId, u64)],
    whole_external: &HashSet<ChunkId>,
) -> Result<()> {
    let mut supplied: HashSet<ChunkId> = chunks.iter().map(|(id, _)| id.clone()).collect();
    let mut manifests = Vec::new();
    // Files whose whole chunk the batch supplies: their file record is the
    // whole one, even without its manifest, and also when the chunk is
    // external and takes its domain from its registered record.
    let mut whole_files: HashSet<[u8; 32]> =
        whole_external.iter().map(ChunkId::digest_bytes).collect();
    for object in batch.canonical_objects() {
        match object {
            CanonicalObject::ChunkRaw(chunk) => {
                supplied.insert(chunk.id().clone());
                if chunk.is_whole() {
                    whole_files.insert(chunk.id().digest_bytes());
                }
            }
            CanonicalObject::FileManifest(manifest) => manifests.push(manifest),
            _ => {}
        }
    }
    let plan =
        FileRecordPlan::new(catalog, manifests, &supplied, &whole_files).map_err(cas_backend)?;
    cas.plan_file_records(plan).map_err(cas_backend)
}

/// Registers the batch's pack and loose objects. Their bytes were published and
/// made durable by `put_ordered` before this transaction began.
///
/// Safety rule of orphan collection (`NativeCas::collect_orphan_packs`):
/// a pack is registered only here, by the exclusive session that published
/// it, so a pack unregistered when an exclusive session starts never will
/// be and is removed. Anything that would register a pack another session
/// published (consolidation, receiving packs) must keep that rule, or give
/// orphan collection a grace period first.
pub(super) fn register(
    connection: &Connection,
    publication: &PackPublication,
) -> Result<DurableHorizon> {
    let mut horizon = DurableHorizon::default();
    if let Some(pack) = &publication.pack {
        horizon.pack_seq = Some(pack.register(connection).map_err(sql_backend)?);
        // The clock moves with the pack holding the sequences it gave, by
        // compare-and-set.
        if let Some((from, to)) = publication.history_clock {
            let moved = run(
                connection,
                "UPDATE history_clock SET next_sequence=?2 WHERE singleton=1 AND next_sequence=?1",
                params![from, to],
            )?;
            if moved != 1 {
                return Err(corruption("the history clock moved under the batch"));
            }
        }
    }
    for loose in &publication.loose {
        if register_loose(connection, loose)? {
            horizon.loose.insert(loose.object_id.clone());
        }
    }
    Ok(horizon)
}

/// Whether the object was not registered yet; else its row says the same.
fn register_loose(connection: &Connection, loose: &LooseInstall) -> Result<bool> {
    let id = raw_digest(&loose.object_id).map_err(cas_backend)?;
    let kind = kind_code(loose.object_id.kind());
    let file = loose.file.as_ref();
    let file = file.map(|(file_id, length)| (file_id.digest_bytes(), length));
    let (file_id, file_length) = file.unzip();
    let row = params![
        &id[..],
        kind,
        loose.byte_length,
        file_id.as_ref().map(|id| &id[..]),
        file_length
    ];
    let inserted = run(
        connection,
        "INSERT OR IGNORE INTO loose_objects(object_id,object_kind,byte_length,file_id,file_byte_length) VALUES(?1,?2,?3,?4,?5)",
        row,
    )?;
    if inserted == 1 {
        return Ok(true);
    }
    let same: bool = connection
        .query_row(
            "SELECT object_kind=?2 AND byte_length=?3 AND file_id IS ?4 AND file_byte_length IS ?5 FROM loose_objects WHERE object_id=?1",
            row,
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    if same {
        Ok(false)
    } else {
        Err(corruption(format!(
            "loose_objects row for {} differs from the installed object",
            loose.object_id
        )))
    }
}

/// Admissions set the bit of each registered copy in its (Space, pack) bitmap,
/// or a loose admission row; bitmaps only grow.
pub(super) fn admit(
    connection: &Connection,
    batch: &WriteBatch,
    catalog: &RegisteredCatalog,
) -> Result<()> {
    let entries: HashMap<i64, u64> = catalog
        .packs()
        .iter()
        .map(|pack| (pack.seq, pack.entries()))
        .collect();
    let mut bitmaps: BTreeMap<(&str, i64), Vec<u8>> = BTreeMap::new();
    for admission in batch.admissions() {
        let (space, object) = (admission.space_id().as_str(), admission.object_id());
        let (ordinals, loose) = catalog.logical_ordinals(object).map_err(cas_backend)?;
        if ordinals.is_empty() && !loose {
            return Err(corruption(format!(
                "admitted object {object} has no registered copy"
            )));
        }
        for (seq, ordinal) in ordinals {
            let bitmap = match bitmaps.entry((space, seq)) {
                Entry::Occupied(bitmap) => bitmap.into_mut(),
                Entry::Vacant(missing) => {
                    let entries = entries.get(&seq);
                    let entries = entries
                        .ok_or_else(|| native_backend("admitted copy in an unknown pack"))?;
                    missing.insert(read_bitmap(connection, space, seq, *entries)?)
                }
            };
            set_bit(bitmap, ordinal);
        }
        if loose {
            let id = raw_digest(object).map_err(cas_backend)?;
            run(
                connection,
                "INSERT OR IGNORE INTO space_loose_admissions(space_id,object_id) VALUES(?1,?2)",
                params![space, &id[..]],
            )?;
        }
    }
    for ((space, seq), bitmap) in bitmaps {
        run(
            connection,
            "INSERT INTO space_pack_admissions(space_id,pack_seq,bitmap) VALUES(?1,?2,?3) ON CONFLICT(space_id,pack_seq) DO UPDATE SET bitmap=excluded.bitmap",
            params![space, seq, bitmap],
        )?;
    }
    Ok(())
}

/// The bitmap of a Space on a pack of `entries` records; empty when it has none.
fn read_bitmap(connection: &Connection, space: &str, seq: i64, entries: u64) -> Result<Vec<u8>> {
    let stored: Option<Vec<u8>> = connection
        .query_row(
            "SELECT bitmap FROM space_pack_admissions WHERE space_id=?1 AND pack_seq=?2",
            params![space, seq],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_backend)?;
    let Some(bitmap) = stored else {
        return Ok(vec![0; entries.div_ceil(8) as usize]);
    };
    check_bitmap(&bitmap, entries)
        .map_err(|reason| corruption(format!("space_pack_admissions: {reason}")))?;
    Ok(bitmap)
}
