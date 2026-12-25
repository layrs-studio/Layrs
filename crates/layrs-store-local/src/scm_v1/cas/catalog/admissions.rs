//! Which objects a Space admits: one bitmap per pack, and its loose objects.
use super::super::pack;
use super::*;
use layrs_core::scm::FileId;
use rusqlite::Connection;
use std::collections::{HashMap, HashSet};

/// Content admissions of one Space in one SQLite snapshot.
#[derive(Debug, Default)]
pub(crate) struct SpaceAdmissions {
    bitmaps: HashMap<i64, Vec<u8>>,
    loose: HashSet<[u8; 32]>,
}

impl RegisteredCatalog {
    /// Logical admission ordinals of `id`'s pack copies: (pack_seq, ordinal).
    /// `loose` tells whether a registered loose copy exists.
    pub(crate) fn logical_ordinals(
        &self,
        id: &StoreObjectId,
    ) -> CasResult<(Vec<(i64, u64)>, bool)> {
        let mut ordinals = Vec::new();
        let mut loose = false;
        for placement in self.placements(id)? {
            match self.logical(placement) {
                Some(ordinal) => ordinals.push(ordinal),
                None => loose = true,
            }
        }
        Ok((ordinals, loose))
    }

    fn logical(&self, placement: Placement) -> Option<(i64, u64)> {
        let (pack, ordinal) = match placement {
            Placement::Record { pack, ordinal } => (pack, ordinal as u64),
            Placement::Chunk { pack, file } => {
                (pack, self.packs[pack].pack.index.chunk_alias_ordinal(file))
            }
            Placement::Manifest { pack, file } => (
                pack,
                self.packs[pack].pack.index.manifest_alias_ordinal(file),
            ),
            Placement::Loose => return None,
        };
        Some((self.packs[pack].seq, ordinal))
    }

    /// Every admission of an object that is not content (Trees, Steps, Views,
    /// ...), from the bitmaps and loose admissions. Bits of a pack this catalog
    /// cannot read are left out (the catalog reports the pack). Rows are
    /// streamed and charged to `work` as they are read (a bitmap row one unit
    /// and one per 8 of its bytes, a loose row one unit), and at most `limit` +
    /// 1 admissions are kept: `None` once `work` is spent.
    pub(crate) fn non_content_admissions(
        &self,
        connection: &Connection,
        limit: usize,
        work: &mut u64,
        history_bits: &mut Vec<(String, i64)>,
    ) -> CasResult<Option<Vec<(String, StoreObjectId)>>> {
        fn spend(work: &mut u64, units: u64) -> bool {
            match work.checked_sub(units) {
                Some(left) => {
                    *work = left;
                    true
                }
                None => {
                    *work = 0;
                    false
                }
            }
        }
        let mut admitted = Vec::new();
        let mut statement = connection
            .prepare("SELECT space_id, pack_seq, bitmap FROM space_pack_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            let bytes = row.get_ref(2).map_err(sql_error)?.as_bytes().map_err(|_| {
                pack::pack_corruption(&self_path(), "admission bitmap is not a blob")
            })?;
            if !spend(work, 1 + (bytes.len() as u64).div_ceil(8)) {
                return Ok(None);
            }
            let seq: i64 = row.get(1).map_err(sql_error)?;
            let Some(registered) = self.packs.iter().find(|pack| pack.seq == seq) else {
                continue;
            };
            let space: String = row.get(0).map_err(sql_error)?;
            let index = &registered.pack.index;
            for (position, byte) in bytes.iter().enumerate() {
                if *byte == 0 {
                    continue;
                }
                for shift in 0..8 {
                    if byte & (1 << shift) == 0 {
                        continue;
                    }
                    let ordinal = position * 8 + shift;
                    if ordinal >= index.explicit_count() {
                        break;
                    }
                    let Some((code, digest, _)) = index.explicit(ordinal) else {
                        continue;
                    };
                    // History records are never admitted.
                    if pack::is_history_code(code) {
                        history_bits.push((space.clone(), seq));
                        continue;
                    }
                    let Some(kind) = pack::kind_of_code(code) else {
                        continue;
                    };
                    if super::is_content(kind) {
                        continue;
                    }
                    admitted.push((space.clone(), pack::object_id_of(kind, digest)?));
                    if admitted.len() > limit {
                        return Ok(Some(admitted));
                    }
                }
            }
        }
        drop(rows);
        let mut statement = connection
            .prepare("SELECT space_id, object_id FROM space_loose_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            if !spend(work, 1) {
                return Ok(None);
            }
            let digest: Vec<u8> = row.get(1).map_err(sql_error)?;
            let Ok(digest) = <[u8; 32]>::try_from(digest) else {
                continue;
            };
            let Some(kind) = self
                .loose
                .get(&digest)
                .and_then(|entry| pack::kind_of_code(entry.kind))
            else {
                continue;
            };
            if super::is_content(kind) {
                continue;
            }
            let space: String = row.get(0).map_err(sql_error)?;
            admitted.push((space, pack::object_id_of(kind, &digest)?));
            if admitted.len() > limit {
                return Ok(Some(admitted));
            }
        }
        Ok(Some(admitted))
    }

    /// Content admissions of `space` in this snapshot, read once.
    pub(crate) fn space_admissions(
        &self,
        connection: &Connection,
        space: &str,
    ) -> CasResult<Arc<SpaceAdmissions>> {
        if let Some(found) = self
            .admissions
            .lock()
            .ok()
            .and_then(|cache| cache.get(space).cloned())
        {
            return Ok(found);
        }
        let mut admissions = SpaceAdmissions::default();
        let mut statement = connection
            .prepare_cached(
                "SELECT pack_seq, bitmap FROM space_pack_admissions WHERE space_id = ?1",
            )
            .map_err(sql_error)?;
        let rows = statement
            .query_map([space], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .map_err(sql_error)?;
        for row in rows {
            let (seq, bitmap) = row.map_err(sql_error)?;
            if let Some(registered) = self.packs.iter().find(|pack| pack.seq == seq) {
                check_bitmap(&bitmap, registered.entries)
                    .map_err(|reason| pack::pack_corruption(&registered.pack.path, reason))?;
            } else if !self.damaged.iter().any(|(damaged, _)| *damaged == seq) {
                return Err(pack::pack_corruption(
                    &self_path(),
                    "an admission bitmap names an unregistered pack",
                ));
            }
            admissions.bitmaps.insert(seq, bitmap);
        }
        drop(statement);
        let mut statement = connection
            .prepare_cached("SELECT object_id FROM space_loose_admissions WHERE space_id = ?1")
            .map_err(sql_error)?;
        let rows = statement
            .query_map([space], |row| row.get::<_, Vec<u8>>(0))
            .map_err(sql_error)?;
        for row in rows {
            let id: [u8; 32] = row
                .map_err(sql_error)?
                .try_into()
                .map_err(|_| pack::pack_corruption(&self_path(), "invalid loose admission"))?;
            admissions.loose.insert(id);
        }
        let admissions = Arc::new(admissions);
        if let Ok(mut cache) = self.admissions.lock() {
            cache.insert(space.to_owned(), Arc::clone(&admissions));
        }
        Ok(admissions)
    }

    pub(crate) fn placement_admitted(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
        placement: Placement,
    ) -> CasResult<bool> {
        Ok(match self.logical(placement) {
            Some((seq, ordinal)) => admissions
                .bitmaps
                .get(&seq)
                .is_some_and(|bitmap| bit(bitmap, ordinal)),
            None => admissions.loose.contains(&pack::raw_digest(id)?),
        })
    }

    /// Whether some registered manifest of `file_id` is admitted to the Space
    /// whose admissions these are, decided from its placements' bits alone: no
    /// manifest id is built. Every copy of a manifest is reachable from its
    /// FileId (FileId sections, file records, loose manifests). Positive
    /// answers only: `false` also when the File has more placements than
    /// `max_manifests` (the exact path then reports it); a damaged catalog
    /// answers false itself (the exact path then reports it).
    ///
    /// A file record's manifest bit is never set unless its alias rebuilt to
    /// that manifest's id: admission sets it only through `placements` (rebuilt
    /// digest compared), consolidation remaps it by identity and reads it back,
    /// and the pack is immutable under its registered digest. So the bit alone
    /// proves what the rebuilt alias would.
    pub(crate) fn file_manifest_admitted(
        &self,
        admissions: &SpaceAdmissions,
        file_id: &FileId,
        max_manifests: usize,
    ) -> CasResult<bool> {
        // An unreadable pack that may hold a manifest of the File leaves its
        // manifests unknown: the exact path reports it. One whose keys exclude
        // the File changes nothing.
        if self.unknown_to(|| Ok(file_keys(file_id)))?.is_some() {
            return Ok(false);
        }
        // With a pack unreadable, an explicit manifest's bit proves it was
        // admitted, not that its chunks are still readable (they may have been
        // in that pack): only a file record, whose chunk is in its own readable
        // pack, proves the File closed.
        let explicit_counts = self.damaged.is_empty();
        let raw = file_id.digest_bytes();
        let set = |placement: Placement| {
            self.logical(placement).is_some_and(|(seq, ordinal)| {
                admissions
                    .bitmaps
                    .get(&seq)
                    .is_some_and(|bitmap| bit(bitmap, ordinal))
            })
        };
        let mut placements = 0_usize;
        let mut admitted = false;
        for (pack, registered) in self.packs.iter().enumerate() {
            let loaded = &registered.pack;
            for entry in loaded.index.fileid_manifests(&raw) {
                let ordinal = loaded
                    .index
                    .manifest_ordinal(entry.manifest)
                    .ok_or_else(|| {
                        pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                    })?;
                loaded.index.explicit(ordinal).ok_or_else(|| {
                    pack::pack_corruption(&loaded.path, "FileId entry names no manifest")
                })?;
                placements += 1;
                admitted |= explicit_counts && set(Placement::Record { pack, ordinal });
            }
            if let Some(file) = loaded.index.find_file(&raw) {
                placements += 1;
                admitted |= set(Placement::Manifest { pack, file });
            }
        }
        for (digest, _) in self.loose_by_file.get(&raw).into_iter().flatten() {
            placements += 1;
            admitted |= explicit_counts && admissions.loose.contains(digest);
        }
        Ok(admitted && placements <= max_manifests)
    }

    /// Whether some registered copy of `id` is admitted to the Space whose
    /// admissions these are.
    pub(crate) fn admitted(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
    ) -> CasResult<bool> {
        self.admitted_with(admissions, id, false)
    }

    /// `admitted`, `positive` as in `settle`: a bit of a readable pack.
    pub(crate) fn admitted_with(
        &self,
        admissions: &SpaceAdmissions,
        id: &StoreObjectId,
        positive: bool,
    ) -> CasResult<bool> {
        for placement in self.placements(id)? {
            if self.placement_admitted(admissions, id, placement)? {
                return Ok(true);
            }
        }
        self.settle(positive, || object_keys(id), false)
    }
}

/// A bitmap of a pack with `entries` logical objects: exactly
/// `ceil(entries / 8)` bytes and no bit at or past `entries`.
pub(crate) fn check_bitmap(bitmap: &[u8], entries: u64) -> Result<(), &'static str> {
    if bitmap.len() as u64 != entries.div_ceil(8) {
        return Err("admission bitmap length differs from the pack's entries");
    }
    if entries % 8 != 0 {
        let last = bitmap[bitmap.len() - 1];
        if last >> (entries % 8) != 0 {
            return Err("admission bitmap sets a bit past the pack's entries");
        }
    }
    Ok(())
}

pub(crate) fn bit(bitmap: &[u8], ordinal: u64) -> bool {
    bitmap
        .get((ordinal / 8) as usize)
        .is_some_and(|byte| byte & (1 << (ordinal % 8)) != 0)
}

pub(crate) fn set_bit(bitmap: &mut [u8], ordinal: u64) {
    if let Some(byte) = bitmap.get_mut((ordinal / 8) as usize) {
        *byte |= 1 << (ordinal % 8);
    }
}

pub(crate) fn self_path() -> PathBuf {
    PathBuf::from("metadata/layrs.sqlite3")
}
