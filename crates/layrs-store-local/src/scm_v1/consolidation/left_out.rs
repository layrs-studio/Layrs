//! The packs consolidation leaves out: those it could not copy (damaged
//! records, malformed bitmaps).
use super::super::cas::{RegisteredCatalog, check_bitmap};
use super::super::{NativeStoreExclusive, durable_file, sqlite};
use super::notes;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Their names, one per line, under `metadata/`: left out by every later
/// session until they are no longer registered, so damaged packs never starve
/// the sound ones. Only ever excludes candidates.
const NOTE: &str = "consolidation-skipped";

/// The positions in `catalog` of the packs left out before.
pub(super) fn positions(metadata: &Path, catalog: &RegisteredCatalog) -> Vec<usize> {
    let names = names(metadata);
    let packs = catalog.packs().iter().enumerate();
    packs
        .filter(|(_, pack)| {
            pack.name()
                .to_str()
                .is_some_and(|name| names.contains(name))
        })
        .map(|(position, _)| position)
        .collect()
}

fn names(metadata: &Path) -> BTreeSet<String> {
    notes::read(metadata, NOTE)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Leaves out the packs at `damaged` (positions in `catalog`) from now on,
/// and forgets those no longer registered. Best effort: a lost list only costs
/// one failed attempt again.
pub(super) fn remember(
    store: &NativeStoreExclusive,
    catalog: &RegisteredCatalog,
    damaged: &[usize],
) {
    if damaged.is_empty() {
        return;
    }
    let metadata = store.layout().metadata_dir();
    let before = names(metadata);
    let packs = catalog.packs().iter().enumerate();
    let text: BTreeSet<String> = packs
        .filter_map(|(position, pack)| Some((position, pack.name().to_str()?)))
        .filter(|(position, name)| damaged.contains(position) || before.contains(*name))
        .map(|(_, name)| format!("{name}\n"))
        .collect();
    let _ = durable_file::replace(metadata, NOTE, String::from_iter(text).as_bytes());
}

/// The `candidates` (positions in `catalog`) one of whose admission bitmaps
/// does not fit their pack, in one scan of the admissions: registration would
/// refuse them every time.
pub(super) fn malformed(
    sqlite_path: &Path,
    catalog: &RegisteredCatalog,
    candidates: &[usize],
) -> Result<Vec<usize>, String> {
    let entries: BTreeMap<i64, (usize, u64)> = candidates
        .iter()
        .filter_map(|&position| {
            let pack = catalog.packs().get(position)?;
            Some((pack.seq, (position, pack.entries())))
        })
        .collect();
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    // Only the candidates' rows: no bitmap of another pack is read.
    let in_seqs = super::register::listed(entries.keys());
    let connection = sqlite::open_read_only(sqlite_path, std::time::Duration::from_secs(5))
        .map_err(|error| error.to_string())?;
    let sql = |error: rusqlite::Error| error.to_string();
    let mut statement = connection
        .prepare(&format!(
            "SELECT pack_seq, bitmap FROM space_pack_admissions WHERE pack_seq IN ({in_seqs})"
        ))
        .map_err(sql)?;
    let mut rows = statement.query([]).map_err(sql)?;
    let mut malformed = BTreeSet::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let (position, count) = entries[&row.get::<_, i64>(0).map_err(sql)?];
        if check_bitmap(&row.get::<_, Vec<u8>>(1).map_err(sql)?, count).is_err() {
            malformed.insert(position);
        }
    }
    Ok(malformed.into_iter().collect())
}
