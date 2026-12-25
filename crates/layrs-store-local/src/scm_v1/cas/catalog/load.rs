//! Loads the registered catalog from one SQLite snapshot.
use super::super::pack;
use super::*;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::sync::Mutex;

/// One `cas_packs` row, as registered (sound or not).
#[derive(Debug)]
pub(crate) struct RegisteredRow {
    pub(crate) seq: i64,
    pub(crate) name: OsString,
    pub(crate) digest: Vec<u8>,
    pub(crate) entries: i64,
    /// Its declared form (`stored_inline`: 1 inline, 0 file; anything else
    /// is an invalid row).
    pub(super) form: i64,
    pub(super) image: ImageRow,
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

/// What `cas_pack_inline` holds for a registered pack.
#[derive(Debug)]
pub(super) enum ImageRow {
    Absent,
    /// The image of a pack declared inline.
    Present(Arc<[u8]>),
    /// An image row that could not be read: damage to that pack only.
    Unreadable(String),
    /// An image row beside a pack not declared inline (not read).
    Stray,
}

impl RegisteredRow {
    fn inline(&self) -> bool {
        self.form == 1
    }

    /// Where the pack's bytes are, for findings: its database row or its
    /// file, as its registration declares.
    pub(crate) fn location(&self, cas: &NativeCas) -> PathBuf {
        if self.inline() {
            cas.inline_label(&self.name)
        } else {
            cas.objects_dir.join(PACKS_DIR).join(&self.name)
        }
    }

    /// The pack in its declared form: an inline pack is read from its
    /// image (missing is corruption, never a file), a file pack from disk
    /// (an image beside it is corruption); an invalid row is never loaded.
    pub(crate) fn load(
        &self,
        cas: &NativeCas,
        packs: &PacksDirectory,
        fresh: bool,
    ) -> CasResult<Arc<LoadedPack>> {
        let corrupt = |reason: &str| pack::pack_corruption(&self.location(cas), reason);
        if !pack::valid_pack_name(&self.name)
            || self.digest.len() != 32
            || self.entries < 0
            || !(0..=1).contains(&self.form)
        {
            return Err(corrupt("invalid cas_packs row"));
        }
        match (self.inline(), &self.image) {
            (true, ImageRow::Present(image)) => {
                cas.inline_pack(&self.name, Arc::clone(image), fresh)
            }
            (true, ImageRow::Unreadable(error)) => Err(corrupt(&format!(
                "inline pack image is unreadable: {error}"
            ))),
            (true, _) => Err(corrupt("inline pack image is missing")),
            (false, ImageRow::Absent) => cas.loaded_pack_in(packs, &self.name, fresh),
            (false, _) => Err(corrupt("pack file has an inline image")),
        }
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
        let mut statement = connection
            .prepare(
                "SELECT pack_seq, name, index_digest, entries, stored_inline \
                 FROM cas_packs ORDER BY pack_seq",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })
            .map_err(sql_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sql_error)?;
        // Which packs have an image row (their sequence numbers only); each
        // image is then read alone, in this same snapshot, so one unreadable
        // image damages its pack only. With their lengths, so an image past the
        // limit is damage to its pack without being read.
        let with_image: HashMap<i64, i64> = connection
            .prepare("SELECT pack_seq, length(image) FROM cas_pack_inline")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?
                    .collect::<rusqlite::Result<HashMap<_, _>>>()
            })
            .map_err(sql_error)?;
        let mut read_image = connection
            .prepare("SELECT image FROM cas_pack_inline WHERE pack_seq=?1")
            .map_err(sql_error)?;
        let mut packs = Vec::with_capacity(rows.len());
        let mut damaged = Vec::new();
        let mut registered_rows = Vec::with_capacity(rows.len());
        let packs_directory = PacksDirectory::default();
        // The process cache keeps only this Store's registered packs: one a
        // consolidation retired (here or in another process) is forgotten.
        if let Ok(mut cache) = pack_cache().lock() {
            let key = cas.cache_key();
            let registered: HashSet<&str> = rows.iter().map(|row| row.1.as_str()).collect();
            cache.retain(|(store, name), _| {
                store != &key || name.to_str().is_some_and(|name| registered.contains(name))
            });
        }
        for (seq, name, digest, entries, form) in rows {
            let image = match (with_image.get(&seq), form == 1) {
                (None, _) => ImageRow::Absent,
                (Some(_), false) => ImageRow::Stray,
                (Some(&length), true)
                    if usize::try_from(length)
                        .is_ok_and(|length| (1..=MAX_INLINE_IMAGE_BYTES).contains(&length)) =>
                {
                    match read_image.query_row([seq], |row| row.get::<_, Vec<u8>>(0)) {
                        Ok(image) => ImageRow::Present(Arc::from(image)),
                        // What the stored bytes prove (a damaged page, a value
                        // of another type) damages this pack only; any other
                        // error (I/O, busy, memory) fails the catalog, to be
                        // retried.
                        Err(error) if image_damage(&error) => {
                            ImageRow::Unreadable(error.to_string())
                        }
                        Err(error) => return Err(sql_error(error)),
                    }
                }
                (Some(length), true) => {
                    ImageRow::Unreadable(format!("image of {length} bytes is out of bounds"))
                }
            };
            let row = RegisteredRow {
                seq,
                name: OsString::from(name),
                digest,
                entries,
                form,
                image,
            };
            let checked = row.load(cas, &packs_directory, fresh).and_then(|pack| {
                check_registration(&pack, &row.name, &row.digest, row.entries).map(|()| pack)
            });
            let entries = row.entries;
            registered_rows.push(row);
            match checked {
                Ok(pack) => packs.push(RegisteredPack {
                    seq,
                    entries: entries as u64,
                    pack,
                }),
                Err(error) => damaged.push((seq, error)),
            }
        }
        drop(read_image);
        drop(statement);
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
        let damaged_filters = damaged_filters(connection, &damaged, &registered_rows);
        Ok(Self {
            packs,
            damaged,
            damaged_filters,
            fresh,
            rows: registered_rows,
            loose,
            loose_by_file,
            admissions: Mutex::new(HashMap::new()),
            recent: Mutex::new(RecentBlocks::default()),
            open_packs: Mutex::new(HashMap::new()),
            holds: std::sync::atomic::AtomicUsize::new(0),
        })
    }
}

/// A loaded pack must be the one SQLite registered: its metadata digest
/// and logical entry count.
pub(crate) fn check_registration(
    pack: &LoadedPack,
    name: &OsStr,
    digest: &[u8],
    entries: i64,
) -> CasResult<()> {
    if !pack::valid_pack_name(name) || digest.len() != 32 || entries < 0 {
        return Err(pack::pack_corruption(&pack.path, "invalid cas_packs row"));
    }
    if pack.index.digest[..] != digest[..] {
        return Err(pack::pack_corruption(
            &pack.path,
            "pack metadata digest differs from the registered one",
        ));
    }
    if pack.index.logical_count() != entries as u64 {
        return Err(pack::pack_corruption(
            &pack.path,
            "pack entry count differs from the registered one",
        ));
    }
    Ok(())
}

/// The key filters of the `damaged` packs whose keys row is sound and bound
/// to their registration (`rows`); read only when a pack is unreadable.
pub(crate) fn damaged_filters(
    connection: &Connection,
    damaged: &[(i64, CasError)],
    rows: &[RegisteredRow],
) -> HashMap<i64, super::keys::KeyFilter> {
    let mut filters = HashMap::new();
    if damaged.is_empty() {
        return filters;
    }
    let Ok(mut statement) = connection.prepare(
        "SELECT layout_digest,keys_digest,key_count,rice_bits,group_digests,filter,checksum          FROM cas_pack_keys WHERE pack_seq=?1",
    ) else {
        return filters;
    };
    for (seq, _) in damaged {
        let Some(row) = rows.iter().find(|row| row.seq == *seq) else {
            continue;
        };
        let stored = statement.query_row([seq], |stored| {
            Ok((
                stored.get::<_, Vec<u8>>(0)?,
                stored.get::<_, Vec<u8>>(1)?,
                stored.get::<_, i64>(2)?,
                stored.get::<_, i64>(3)?,
                stored.get::<_, Vec<u8>>(4)?,
                stored.get::<_, Vec<u8>>(5)?,
                stored.get::<_, Vec<u8>>(6)?,
            ))
        });
        let Ok((layout, keys_digest, count, bits, groups, filter, checksum)) = stored else {
            continue;
        };
        if let Some(filter) = super::keys::PackKeys::filter_of_row(
            &row.digest,
            &layout,
            &keys_digest,
            count,
            bits,
            groups,
            filter,
            &checksum,
        ) {
            filters.insert(*seq, filter);
        }
    }
    filters
}

pub(crate) fn sql_error(error: rusqlite::Error) -> CasError {
    CasError::Io {
        operation: "read registered CAS catalog",
        path: PathBuf::from("metadata/layrs.sqlite3"),
        message: error.to_string(),
    }
}
