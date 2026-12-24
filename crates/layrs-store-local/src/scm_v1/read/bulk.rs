//! Many objects read together (a checkout's files): the checks of the
//! one-object reads, with one statement per table for a whole batch and
//! neighbouring pack records in one read.
use super::*;
use std::collections::HashMap;

/// Ids per statement. A shorter tail repeats its last id, so one prepared
/// statement serves every batch (and another one every single object).
const BATCH: usize = 64;

/// The verified row of `objects` a stored object must match.
struct ObjectRow {
    kind: String,
    storage_path: String,
    byte_length: i64,
    verified: i64,
}

impl NativeScmReader<'_> {
    /// Rows of `sql`, whose `{ids}` stands for the ids asked, grouped by
    /// their first column. An id with more than `most` rows ends the reading
    /// at the first one past them, kept for the caller to refuse.
    pub(super) fn rows_by_id<T>(
        &self,
        sql: &str,
        ids: &[&str],
        most: usize,
        read: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<HashMap<String, Vec<T>>> {
        // Once each: an id asked twice must not double its rows.
        let mut ids = ids.to_vec();
        ids.sort_unstable();
        ids.dedup();
        let mut found: HashMap<String, Vec<T>> = HashMap::with_capacity(ids.len());
        let connection = self.connection()?;
        for batch in ids.chunks(BATCH) {
            let slots = if ids.len() == 1 { 1 } else { BATCH };
            let marks = vec!["?"; slots].join(",");
            let mut statement = connection
                .prepare_cached(&sql.replace("{ids}", &marks))
                .map_err(sqlite_backend)?;
            let last = batch.last().into_iter().cycle();
            let mut rows = statement
                .query(rusqlite::params_from_iter(
                    batch.iter().chain(last).take(slots),
                ))
                .map_err(sqlite_backend)?;
            while let Some(row) = rows.next().map_err(sqlite_backend)? {
                let value = read(row).map_err(sqlite_backend)?;
                let id: String = row.get(0).map_err(sqlite_backend)?;
                let rows = found.entry(id).or_default();
                rows.push(value);
                if rows.len() > most {
                    return Ok(found);
                }
            }
        }
        Ok(found)
    }

    /// Objects of format 5, each `None` without its `objects` row.
    pub(super) fn read_objects(
        &self,
        ids: &[StoreObjectId],
    ) -> Result<Vec<Option<CanonicalObject>>> {
        let names: Vec<&str> = ids.iter().map(StoreObjectId::as_str).collect();
        let rows = self.rows_by_id(
            "SELECT object_id, object_kind, storage_path, byte_length, verified \
             FROM objects WHERE object_id IN ({ids})",
            &names,
            usize::MAX,
            |row| {
                Ok(ObjectRow {
                    kind: row.get(1)?,
                    storage_path: row.get(2)?,
                    byte_length: row.get(3)?,
                    verified: row.get(4)?,
                })
            },
        )?;
        let mut wanted = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(row) = rows.get(id.as_str()).and_then(|rows| rows.first()) else {
                continue;
            };
            if row.kind != kind_name(id.kind()) || row.verified != 1 || row.byte_length <= 0 {
                return Err(corruption(format!(
                    "objects row for {id} disagrees with requested kind or verification state"
                )));
            }
            let expected_path = self.cas.object_path(id).map_err(cas_read_error)?;
            let expected_relative = expected_path
                .strip_prefix(self.root())
                .map_err(|_| corruption(format!("CAS path for {id} escapes Store root")))?;
            if normalize_storage_path(expected_relative) != row.storage_path.replace('\\', "/") {
                return Err(corruption(format!(
                    "objects.storage_path for {id} does not match its canonical CAS path"
                )));
            }
            wanted.push((id, u64::try_from(row.byte_length).unwrap_or_default()));
        }
        let mut packed = self
            .cas
            .read_packed(&wanted)
            .map_err(cas_read_error)?
            .into_iter();
        let mut wanted = wanted.into_iter().peekable();
        ids.iter()
            .map(|id| {
                let Some((_, length)) = wanted.next_if(|(next, _)| std::ptr::eq(*next, id)) else {
                    return Ok(None);
                };
                if let Some(object) = packed.next().flatten() {
                    return Ok(Some(object));
                }
                // A separate file or a pack member (ADR 0026), verified against
                // its content address. Anything else is told apart below.
                if let Ok((object, read)) = self.cas.read_sized(id) {
                    if read == length {
                        return Ok(Some(object));
                    }
                }
                let location = self
                    .cas
                    .locate(id)
                    .map_err(cas_read_error)?
                    .ok_or_else(|| corruption(format!("verified CAS object {id} is missing")))?;
                if location.length() != length {
                    return Err(corruption(format!(
                        "objects.byte_length for {id} does not match stored bytes"
                    )));
                }
                self.cas.read(id).map(Some).map_err(cas_read_error)
            })
            .collect()
    }

    /// The manifest each File is read through (its first, by id), checked as
    /// `file_manifest_ids_metadata` and `get_file_manifest` do.
    pub fn first_file_manifests(&self, files: &[&FileId]) -> Result<Vec<FileManifest>> {
        let missing = |file: &FileId| corruption(format!("missing admitted file {file}"));
        let listed = if self.compact() {
            files
                .iter()
                .map(|file| self.file_manifest_ids_metadata(file))
                .collect::<Result<Vec<_>>>()?
        } else {
            self.manifest_ids_of(files)?
        };
        let ids = listed
            .into_iter()
            .zip(files)
            .map(|(ids, file)| ids.into_iter().next().ok_or_else(|| missing(file)))
            .collect::<Result<Vec<_>>>()?;
        if self.compact() {
            return ids
                .iter()
                .zip(files)
                .map(|(id, file)| self.get_file_manifest(id)?.ok_or_else(|| missing(file)))
                .collect();
        }
        let ids: Vec<_> = ids.into_iter().map(StoreObjectId::FileManifest).collect();
        let manifests = self
            .read_objects(&ids)?
            .into_iter()
            .zip(files)
            .map(|(object, file)| match object {
                Some(CanonicalObject::FileManifest(manifest)) => Ok(manifest),
                Some(_) => Err(corruption(format!(
                    "CAS kind mismatch for a manifest of {file}"
                ))),
                None => Err(missing(file)),
            })
            .collect::<Result<Vec<_>>>()?;
        self.validate_manifest_projections(&manifests)?;
        Ok(manifests)
    }

    /// `get_chunk` of each id; an absent one is an error.
    pub fn stored_chunks(&self, ids: &[&ChunkId]) -> Result<Vec<Chunk>> {
        let missing = |id: &ChunkId| corruption(format!("missing file chunk {id}"));
        if self.compact() {
            return ids
                .iter()
                .map(|id| self.get_chunk(id)?.ok_or_else(|| missing(id)))
                .collect();
        }
        let objects: Vec<_> = ids
            .iter()
            .map(|id| StoreObjectId::ChunkRaw((*id).clone()))
            .collect();
        let chunks = self
            .read_objects(&objects)?
            .into_iter()
            .zip(ids)
            .map(|(object, id)| match object {
                Some(CanonicalObject::ChunkRaw(chunk)) => Ok(chunk),
                Some(_) => Err(corruption(format!("CAS kind mismatch for Chunk {id}"))),
                None => Err(missing(id)),
            })
            .collect::<Result<Vec<_>>>()?;
        self.validate_edges(objects.iter().map(|id| (id.as_str(), Vec::new())).collect())?;
        Ok(chunks)
    }

    /// Format 5: the manifest ids of each File, sorted; none when the File
    /// is not present.
    pub(super) fn manifest_ids_of(&self, files: &[&FileId]) -> Result<Vec<Vec<FileManifestId>>> {
        let names: Vec<&str> = files.iter().map(|file| file.as_str()).collect();
        // LEFT JOINs: a present File without a manifest, or a manifest
        // without its objects row, is corruption, not silently skipped.
        let rows = self.rows_by_id(
            "SELECT fa.file_id, fa.availability, fm.manifest_id, o.object_id IS NOT NULL \
             FROM file_availability AS fa \
             LEFT JOIN file_manifests AS fm ON fm.file_id = fa.file_id \
             LEFT JOIN objects AS o ON o.object_id = fm.manifest_id \
             WHERE fa.file_id IN ({ids})",
            &names,
            DEFAULT_FILE_AVAILABILITY_MANIFESTS,
            |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )?;
        if let Some((id, _)) = rows
            .iter()
            .find(|(_, rows)| rows.len() > DEFAULT_FILE_AVAILABILITY_MANIFESTS)
        {
            return Err(corruption(format!(
                "present file {id} exceeds the 1024 verified manifest bound"
            )));
        }
        files
            .iter()
            .map(|id| {
                let Some(rows) = rows.get(id.as_str()) else {
                    return Ok(Vec::new());
                };
                let mut ids = Vec::with_capacity(rows.len());
                for (state, manifest, stored) in rows {
                    if state != "present" {
                        return Err(corruption(format!(
                            "file_availability for {id} has invalid state {state}"
                        )));
                    }
                    let manifest = manifest.as_ref().ok_or_else(|| {
                        corruption(format!("present file {id} has no verified manifest"))
                    })?;
                    let manifest =
                        FileManifestId::parse(manifest.clone()).map_err(core_corruption)?;
                    if !stored {
                        return Err(corruption(format!(
                            "file {id} references manifest {manifest} without an objects row"
                        )));
                    }
                    ids.push(manifest);
                }
                ids.sort();
                Ok(ids)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// A File listed under more manifests than the bound is refused at the
    /// first one past it, alone or among others, whatever its rows number.
    #[test]
    fn a_file_with_too_many_manifests_is_refused_without_reading_them_all() {
        let root = std::env::temp_dir().join(format!(
            "layrs-manifest-bound-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        // The bound is on SQL rows: format 5, whatever the default one.
        let id = layrs_core::scm::StoreId::parse("store:manifest-bound").unwrap();
        drop(crate::scm_v1::init_with_format(&root, id, 5).unwrap());
        let files: Vec<FileId> = (0..3_u8).map(|n| FileId::from_bytes(&[n])).collect();
        {
            let connection =
                rusqlite::Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
            connection.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
            for (file, manifests) in files.iter().zip([1, 5_000, 1_024]) {
                connection
                    .execute(
                        "INSERT INTO file_availability VALUES (?1, 'present', 0)",
                        [file.as_str()],
                    )
                    .unwrap();
                connection
                    .execute(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?2) \
                         INSERT INTO file_manifests SELECT 'manifest:blake3:'||printf('%064x', \
                         ?3*10000+i), ?1, 1, '{}' FROM n",
                        params![file.as_str(), manifests, manifests],
                    )
                    .unwrap();
            }
        }
        let store = crate::scm_v1::open(&root).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let refused = |result: Result<()>| {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("exceeds the 1024 verified manifest bound"),
                "{error}"
            );
            assert!(error.contains(files[1].as_str()), "{error}");
        };
        refused(reader.file_manifest_ids_metadata(&files[1]).map(drop));
        refused(
            reader
                .first_file_manifests(&files.iter().collect::<Vec<_>>())
                .map(drop),
        );
        for asked in [
            vec![files[1].as_str()],
            files.iter().map(|f| f.as_str()).collect(),
        ] {
            let read = Cell::new(0);
            reader
                .rows_by_id(
                    "SELECT file_id FROM file_manifests WHERE file_id IN ({ids})",
                    &asked,
                    1_024,
                    |_| {
                        read.set(read.get() + 1);
                        Ok(())
                    },
                )
                .unwrap();
            assert!(read.get() <= 1_024 * asked.len() + 1, "{} rows", read.get());
        }
        drop(reader);
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
