//! Test support: where a stored copy is, and damage done to it.
use super::*;

/// Where a copy of an object is. Presence is not content proof: every read
/// still verifies the bytes against the content address. In a pack, `offset`
/// is that of the stored bytes of the compressed block holding the record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasLocation {
    Loose {
        path: PathBuf,
        length: u64,
    },
    Packed {
        pack: PathBuf,
        offset: u64,
        length: u64,
    },
    /// In the image of a pack registered inline: `pack` names it
    /// (`metadata/layrs.sqlite3#pack-...`), `offset` is within the image of
    /// row `pack_seq` of `database`.
    Inline {
        pack: PathBuf,
        database: PathBuf,
        pack_seq: i64,
        offset: u64,
        length: u64,
    },
}

impl NativeCas {
    /// Where the first registered copy of `object_id` is, from metadata.
    pub fn locate(&self, object_id: &StoreObjectId) -> CasResult<Option<CasLocation>> {
        self.catalog()?.locate(self, object_id)
    }
}

impl RegisteredCatalog {
    fn locate(&self, cas: &NativeCas, id: &StoreObjectId) -> CasResult<Option<CasLocation>> {
        let Some(placement) = self.placements(id)?.into_iter().next() else {
            return self.complete(|| object_keys(id), None);
        };
        let length = self.placement_length(id, placement)?;
        let (pack, block) = match placement {
            Placement::Record { pack, ordinal } => {
                let (_, _, location) = self.packs[pack].pack.explicit(ordinal)?;
                (pack, location.block)
            }
            Placement::Chunk { pack, file } | Placement::Manifest { pack, file } => {
                let record = &self.packs[pack].pack.index.files.records[file];
                (pack, record.location.block)
            }
            Placement::Loose => {
                let path = cas.object_path(id)?;
                return Ok(Some(CasLocation::Loose { path, length }));
            }
        };
        let registered = &self.packs[pack];
        let loaded = &registered.pack;
        // A record has no bytes of its own on disk: its location is the
        // stored (compressed) bytes of the block that holds it.
        let offset = loaded.index.blocks[block as usize].offset;
        let pack = loaded.path.clone();
        Ok(Some(if loaded.is_inline() {
            CasLocation::Inline {
                pack,
                database: cas
                    .root
                    .join(crate::scm_v1::layout::METADATA_DIR_NAME)
                    .join(crate::scm_v1::layout::SQLITE_FILE_NAME),
                pack_seq: registered.seq,
                offset,
                length,
            }
        } else {
            CasLocation::Packed {
                pack,
                offset,
                length,
            }
        }))
    }
}

impl CasLocation {
    pub fn length(&self) -> u64 {
        match self {
            Self::Loose { length, .. }
            | Self::Packed { length, .. }
            | Self::Inline { length, .. } => *length,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Self::Loose { path, .. } => path,
            Self::Packed { pack, .. } | Self::Inline { pack, .. } => pack,
        }
    }

    /// Makes the copy at this location missing while it stays
    /// registered, as losing its file would: a loose or pack file is renamed
    /// aside (kept as evidence), an inline pack loses its image row.
    pub fn remove_stored_copy(&self) -> std::io::Result<()> {
        match self {
            Self::Loose { path, .. } | Self::Packed { pack: path, .. } => {
                std::fs::rename(path, path.with_extension("missing-test"))
            }
            Self::Inline {
                database, pack_seq, ..
            } => {
                let connection =
                    rusqlite::Connection::open(database).map_err(std::io::Error::other)?;
                connection
                    .execute("DELETE FROM cas_pack_inline WHERE pack_seq=?1", [pack_seq])
                    .map_err(std::io::Error::other)?;
                Ok(())
            }
        }
    }

    /// Inverts bits of the stored byte at this location (in a
    /// loose or pack file, or in an inline pack image), as damage would.
    pub fn flip_stored_byte(&self) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom, Write};
        let (path, at) = match self {
            Self::Loose { path, .. } => (path, 0),
            Self::Packed { pack, offset, .. } => (pack, *offset),
            Self::Inline {
                database,
                pack_seq,
                offset,
                ..
            } => {
                let connection =
                    rusqlite::Connection::open(database).map_err(std::io::Error::other)?;
                let mut image: Vec<u8> = connection
                    .query_row(
                        "SELECT image FROM cas_pack_inline WHERE pack_seq=?1",
                        [pack_seq],
                        |row| row.get(0),
                    )
                    .map_err(std::io::Error::other)?;
                let at = usize::try_from(*offset).map_err(std::io::Error::other)?;
                let byte = image
                    .get_mut(at)
                    .ok_or_else(|| std::io::Error::other("offset past the image"))?;
                *byte ^= 0x5a;
                connection
                    .execute(
                        "UPDATE cas_pack_inline SET image=?1 WHERE pack_seq=?2",
                        rusqlite::params![image, pack_seq],
                    )
                    .map_err(std::io::Error::other)?;
                return Ok(());
            }
        };
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        let mut byte = [0_u8; 1];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut byte)?;
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&[byte[0] ^ 0x5a])
    }
}
