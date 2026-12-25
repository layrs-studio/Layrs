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

    /// Every object each Space admits: the bits of its bitmaps, but those of
    /// a pack this catalog cannot read, and its loose admissions. A row that
    /// does not check is an error of its Space.
    pub(crate) fn visit_admissions(
        &self,
        connection: &Connection,
        mut visit: impl FnMut(&str, CasResult<Identity>),
    ) -> CasResult<()> {
        let mut statement = connection
            .prepare("SELECT space_id, pack_seq, bitmap FROM space_pack_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            let space: String = row.get(0).map_err(sql_error)?;
            let bitmap: Vec<u8> = row.get(2).map_err(sql_error)?;
            match self.admitting_pack(row.get(1).map_err(sql_error)?, &bitmap) {
                Ok(Some(registered)) => (0..registered.entries())
                    .filter(|ordinal| bit(&bitmap, *ordinal))
                    .for_each(|ordinal| visit(&space, registered.pack.identity(ordinal))),
                Ok(None) => {}
                Err(error) => visit(&space, Err(error)),
            }
        }
        drop(rows);
        let mut statement = connection
            .prepare("SELECT space_id, object_id FROM space_loose_admissions")
            .map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        while let Some(row) = rows.next().map_err(sql_error)? {
            let space: String = row.get(0).map_err(sql_error)?;
            let digest = loose_digest(row.get(1).map_err(sql_error)?);
            // A row that names no loose object breaks a foreign key.
            let identity = digest.map(|digest| {
                let entry = self.loose.get(&digest);
                entry.map(|entry| (entry.kind, digest))
            });
            if let Some(identity) = identity.transpose() {
                visit(&space, identity);
            }
        }
        Ok(())
    }

    /// The registered pack whose admission bitmap this is, or none for one that
    /// cannot be read.
    fn admitting_pack(&self, seq: i64, bitmap: &[u8]) -> CasResult<Option<&RegisteredPack>> {
        if let Some(registered) = self.packs.iter().find(|pack| pack.seq == seq) {
            check_bitmap(bitmap, registered.entries())
                .map_err(|reason| pack::pack_corruption(&registered.pack.path, reason))?;
            return Ok(Some(registered));
        }
        if self.damaged.iter().any(|(damaged, _)| *damaged == seq) {
            return Ok(None);
        }
        Err(pack::pack_corruption(
            &self_path(),
            "an admission bitmap names an unregistered pack",
        ))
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
            self.admitting_pack(seq, &bitmap)?;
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
            admissions
                .loose
                .insert(loose_digest(row.map_err(sql_error)?)?);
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
    /// admissions these are; `positive` as in `settle`: a bit of a readable
    /// pack.
    pub(crate) fn admitted(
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

fn loose_digest(id: Vec<u8>) -> CasResult<[u8; 32]> {
    id.try_into()
        .map_err(|_| pack::pack_corruption(&self_path(), "invalid loose admission"))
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
