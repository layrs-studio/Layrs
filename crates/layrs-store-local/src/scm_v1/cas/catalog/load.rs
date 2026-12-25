//! Loads the registered catalog from one SQLite snapshot.
use super::super::keys::{KeyFilter, PackKeys};
use super::super::pack;
use super::*;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::sync::Mutex;

/// One `cas_packs` row, as registered (sound or not).
#[derive(Debug)]
pub(crate) struct RegisteredRow {
    pub(crate) seq: i64,
    pub(crate) name: OsString,
    pub(crate) digest: Vec<u8>,
    /// The image of an inline pack, or why it cannot be read; none for a pack
    /// file.
    image: Option<Result<Arc<[u8]>, String>>,
}

/// A row's sequence number, name and metadata digest.
type Registration = (i64, String, Vec<u8>);

pub(super) fn registration(row: &rusqlite::Row<'_>) -> rusqlite::Result<Registration> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

/// Whether reading an inline image failed on what its stored bytes prove.
fn image_damage(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _) => matches!(
            failure.code,
            rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
        ),
        rusqlite::Error::InvalidColumnType(..) | rusqlite::Error::FromSqlConversionFailure(..) => {
            true
        }
        _ => false,
    }
}

/// The image of pack `seq` when it is inline. Each is read alone: an unreadable
/// one, or one past the limit (found from its length), damages its pack only.
/// Any other error (I/O, busy, memory) fails the catalog, to be retried.
fn read_image(
    connection: &Connection,
    seq: i64,
) -> rusqlite::Result<Option<Result<Arc<[u8]>, String>>> {
    let image = connection
        .prepare_cached(
            "SELECT CASE WHEN length(image) BETWEEN 1 AND ?2 THEN image END \
             FROM cas_pack_inline WHERE pack_seq=?1",
        )?
        .query_row([seq, MAX_INLINE_IMAGE_BYTES as i64], |row| {
            row.get::<_, Option<Vec<u8>>>(0)
        })
        .optional();
    match image {
        Ok(None) => Ok(None),
        Ok(Some(Some(image))) => Ok(Some(Ok(Arc::from(image)))),
        Ok(Some(None)) => Ok(Some(Err("its length is out of bounds".to_owned()))),
        Err(error) if image_damage(&error) => Ok(Some(Err(error.to_string()))),
        Err(error) => Err(error),
    }
}

impl RegisteredRow {
    pub(super) fn read(
        connection: &Connection,
        (seq, name, digest): Registration,
    ) -> rusqlite::Result<Self> {
        Ok(Self {
            seq,
            name: OsString::from(name),
            digest,
            image: read_image(connection, seq)?,
        })
    }

    /// Where the pack's bytes are, for findings: its database row or its file.
    pub(crate) fn location(&self, cas: &NativeCas) -> PathBuf {
        if self.image.is_some() {
            cas.inline_label(&self.name)
        } else {
            cas.objects_dir.join(PACKS_DIR).join(&self.name)
        }
    }

    /// The pack, from its image or its file, whose metadata digest must be the
    /// registered one; an invalid row is never loaded.
    pub(crate) fn load(
        &self,
        cas: &NativeCas,
        packs: &PacksDirectory,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let corrupt = |reason: &str| pack::pack_corruption(&self.location(cas), reason);
        if !pack::valid_pack_name(&self.name) || self.digest.len() != 32 {
            return Err(corrupt("invalid cas_packs row"));
        }
        let pack = match &self.image {
            Some(Ok(image)) => cas.inline_pack(&self.name, Arc::clone(image), fresh)?,
            Some(Err(reason)) => {
                return Err(corrupt(&format!(
                    "inline pack image is unreadable: {reason}"
                )));
            }
            None => cas.loaded_pack_in(packs, &self.name, fresh)?,
        };
        if pack.index.digest[..] != self.digest[..] {
            return Err(corrupt(
                "pack metadata digest differs from the registered one",
            ));
        }
        Ok(pack)
    }
}

impl RegisteredCatalog {
    /// Reads `cas_packs` and `loose_objects` from `connection` (one SQLite
    /// snapshot) and binds every registered pack to its validated index.
    pub(crate) fn load(connection: &Connection, cas: &NativeCas) -> CasResult<Self> {
        Self::load_with(connection, cas, false)
    }

    /// `load` from the metadata on disk now, never from the process cache:
    /// what audits (fsck) use.
    pub(crate) fn load_fresh(connection: &Connection, cas: &NativeCas) -> CasResult<Self> {
        Self::load_with(connection, cas, true)
    }

    fn load_with(connection: &Connection, cas: &NativeCas, fresh: bool) -> CasResult<Self> {
        let _span = crate::perf::span("cas.compact_catalog");
        let rows = connection
            .prepare("SELECT pack_seq, name, index_digest FROM cas_packs ORDER BY pack_seq")
            .and_then(|mut statement| {
                statement
                    .query_map([], registration)?
                    .map(|row| RegisteredRow::read(connection, row?))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .map_err(sql_error)?;
        cas.keep_cached_packs(&rows);
        let mut packs = Vec::with_capacity(rows.len());
        let mut damaged = Vec::new();
        let packs_directory = PacksDirectory::default();
        for row in &rows {
            let seq = row.seq;
            match row.load(cas, &packs_directory, fresh) {
                Ok(pack) => packs.push(RegisteredPack { seq, pack }),
                Err(error) => damaged.push((seq, error)),
            }
        }
        let (loose, loose_by_file) = loose_objects(connection, cas)?;
        let damaged_filters = damaged_filters(connection, &damaged, &rows);
        Ok(Self {
            packs,
            damaged,
            damaged_filters,
            fresh,
            rows,
            loose,
            loose_by_file,
            admissions: Mutex::new(HashMap::new()),
            recent: Mutex::new(RecentBlocks::default()),
            open_packs: Mutex::new(HashMap::new()),
            holds: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

/// The registered loose objects, and the manifests among them by their File:
/// raw manifest id and file length.
#[allow(clippy::type_complexity)]
fn loose_objects(
    connection: &Connection,
    cas: &NativeCas,
) -> CasResult<(
    BTreeMap<[u8; 32], LooseEntry>,
    BTreeMap<[u8; 32], Vec<([u8; 32], u64)>>,
)> {
    let mut statement = connection
        .prepare(
            "SELECT object_id, object_kind, byte_length, file_id, file_byte_length \
             FROM loose_objects",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<Vec<u8>>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ))
        })
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    let mut loose = BTreeMap::new();
    let mut loose_by_file: BTreeMap<[u8; 32], Vec<([u8; 32], u64)>> = BTreeMap::new();
    let invalid = || pack::pack_corruption(&cas.objects_dir, "invalid loose_objects row");
    for (id, kind, byte_length, file_id, file_length) in rows {
        let id: [u8; 32] = id.try_into().map_err(|_| invalid())?;
        let kind = u8::try_from(kind).map_err(|_| invalid())?;
        let byte_length = u64::try_from(byte_length).map_err(|_| invalid())?;
        match (kind, file_id, file_length) {
            (1 | 3..=9, None, None) => {}
            (2, Some(file_id), Some(file_length)) => {
                let file_id: [u8; 32] = file_id.try_into().map_err(|_| invalid())?;
                let file_length = u64::try_from(file_length).map_err(|_| invalid())?;
                loose_by_file
                    .entry(file_id)
                    .or_default()
                    .push((id, file_length));
            }
            _ => return Err(invalid()),
        }
        loose.insert(id, LooseEntry { kind, byte_length });
    }
    Ok((loose, loose_by_file))
}

/// The key filters of the `damaged` packs whose keys row is sound and bound
/// to their registration (`rows`); read only when a pack is unreadable.
pub(crate) fn damaged_filters(
    connection: &Connection,
    damaged: &[(i64, CasError)],
    rows: &[RegisteredRow],
) -> HashMap<i64, KeyFilter> {
    damaged
        .iter()
        .filter_map(|(seq, _)| {
            let row = rows.iter().find(|row| row.seq == *seq)?;
            let pack = <&[u8; 32]>::try_from(row.digest.as_slice()).ok()?;
            let keys = PackKeys::read(connection, *seq, pack).ok()??.ok()?;
            Some((*seq, keys.decode(pack).ok()?))
        })
        .collect()
}

pub(crate) fn sql_error(error: rusqlite::Error) -> CasError {
    CasError::Io {
        operation: "read registered CAS catalog",
        path: PathBuf::from("metadata/layrs.sqlite3"),
        message: error.to_string(),
    }
}
