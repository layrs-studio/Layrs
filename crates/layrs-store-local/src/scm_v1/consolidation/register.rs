//! The transaction that puts a consolidated pack in the place of the packs it
//! was written from.
use super::super::cas::{
    ConsolidatedPack, Consolidation, bit, check_bitmap, is_history_code, set_bit,
};
use super::super::{NativeStoreExclusive, sqlite};
use rusqlite::{Transaction, TransactionBehavior, params};
use std::collections::BTreeMap;

/// Registers the new pack, gives each Space the same admissions on it, then
/// removes every row of the old ones.
pub(super) fn register(
    store: &NativeStoreExclusive,
    consolidation: &Consolidation,
) -> Result<(), String> {
    let mut connection = store
        .begin_session_writer()
        .map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let replacement = Replacement {
        transaction: &transaction,
        consolidation,
        new_seq: consolidation.pack.register(&transaction).map_err(sql)?,
        old: consolidation
            .packs
            .iter()
            .map(|pack| (pack.seq, pack))
            .collect(),
        old_seqs: listed(consolidation.packs.iter().map(|pack| &pack.seq)),
    };
    let mut remapped = 0;
    for space in replacement.spaces()? {
        remapped += replacement.remap(&space)?;
    }
    replacement.retire(remapped)?;
    transaction.commit().map_err(sql)?;
    sqlite::finish_writer(connection, store.layout().sqlite_path())
        .map_err(|error| error.to_string())
}

/// `seqs` as the list of an `IN` condition.
pub(super) fn listed<'a>(seqs: impl Iterator<Item = &'a i64>) -> String {
    seqs.map(i64::to_string).collect::<Vec<_>>().join(",")
}

fn sql(error: rusqlite::Error) -> String {
    error.to_string()
}

struct Replacement<'a> {
    transaction: &'a Transaction<'a>,
    consolidation: &'a Consolidation,
    new_seq: i64,
    /// The packs replaced, by sequence.
    old: BTreeMap<i64, &'a ConsolidatedPack>,
    old_seqs: String,
}

impl Replacement<'_> {
    /// The Spaces with admissions on the old packs, in one scan (no index
    /// starts with `pack_seq`); their bitmaps are not kept.
    fn spaces(&self) -> Result<Vec<String>, String> {
        let mut statement = self
            .transaction
            .prepare(&format!(
                "SELECT DISTINCT space_id FROM space_pack_admissions \
                 WHERE pack_seq IN ({}) ORDER BY space_id",
                self.old_seqs
            ))
            .map_err(sql)?;
        let rows = statement.query_map([], |row| row.get(0)).map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)
    }

    /// Writes what `space` admits of the new pack, reads it back and compares
    /// it byte for byte. Returns how many rows it stands for. One Space at a
    /// time: only its bitmaps are in memory.
    fn remap(&self, space: &str) -> Result<usize, String> {
        let rows = self.admissions(space)?;
        let mut admitted = vec![0; self.consolidation.identities.len().div_ceil(8).max(1)];
        for (seq, bitmap) in &rows {
            self.admit_again(space, self.old[seq], bitmap, &mut admitted)?;
        }
        self.transaction
            .execute(
                "INSERT INTO space_pack_admissions(space_id,pack_seq,bitmap) VALUES(?1,?2,?3)",
                params![space, self.new_seq, admitted],
            )
            .map_err(sql)?;
        let written: Vec<u8> = self
            .transaction
            .query_row(
                "SELECT bitmap FROM space_pack_admissions WHERE space_id=?1 AND pack_seq=?2",
                params![space, self.new_seq],
                |row| row.get(0),
            )
            .map_err(sql)?;
        check_bitmap(&written, self.consolidation.identities.len() as u64)?;
        if written != admitted {
            return Err(format!("consolidation changed what {space} admits"));
        }
        Ok(rows.len())
    }

    /// What `space` admits of the old packs; its other bitmaps are never read.
    fn admissions(&self, space: &str) -> Result<Vec<(i64, Vec<u8>)>, String> {
        let mut statement = self
            .transaction
            .prepare_cached(&format!(
                "SELECT pack_seq, bitmap FROM space_pack_admissions \
                 WHERE space_id=?1 AND pack_seq IN ({})",
                self.old_seqs
            ))
            .map_err(sql)?;
        let rows = statement
            .query_map([space], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(sql)?;
        rows.collect::<Result<_, _>>().map_err(sql)
    }

    /// Sets in `admitted` the new ordinal of each record of `pack` that
    /// `bitmap` admits. Both must name the same identity, the old one read from
    /// the old index and the new one from the new.
    fn admit_again(
        &self,
        space: &str,
        pack: &ConsolidatedPack,
        bitmap: &[u8],
        admitted: &mut [u8],
    ) -> Result<(), String> {
        let seq = pack.seq;
        // A malformed bitmap is corruption: never remapped into a narrower
        // answer.
        check_bitmap(bitmap, pack.ordinals.len() as u64)
            .map_err(|reason| format!("{space} admissions of pack {seq}: {reason}"))?;
        for (old, &new) in pack.ordinals.iter().enumerate() {
            if !bit(bitmap, old as u64) {
                continue;
            }
            let identity = &pack.identities[old];
            if is_history_code(identity.0) {
                return Err(format!(
                    "{space} admissions of pack {seq} admit a history record"
                ));
            }
            let position = usize::try_from(new).map_err(|error| error.to_string())?;
            if self.consolidation.identities.get(position) != Some(identity) {
                return Err(format!("consolidation would change what {space} admits"));
            }
            set_bit(admitted, new);
        }
        Ok(())
    }

    /// Removes every row of the old packs: exactly the `remapped` admissions,
    /// the images of the inline ones, and the very packs consolidated.
    fn retire(&self, remapped: usize) -> Result<(), String> {
        if self.delete_from("space_pack_admissions")? != remapped {
            return Err("consolidation would drop admissions it did not remap".into());
        }
        // A pack without its keys row is replaced by one that has it: at most
        // one row each (`pack_seq` is its key).
        let keys = self.delete_from("cas_pack_keys")?;
        debug_assert!(keys <= self.old.len());
        let inline = self.old.values().filter(|pack| pack.inline).count();
        if self.delete_from("cas_pack_inline")? != inline {
            return Err("consolidated inline packs differ from their images".into());
        }
        for pack in self.old.values() {
            let name = pack.name.to_str().ok_or("pack name is not UTF-8")?;
            let removed = self
                .transaction
                .execute(
                    "DELETE FROM cas_packs WHERE pack_seq=?1 AND name=?2 AND index_digest=?3",
                    params![pack.seq, name, &pack.digest[..]],
                )
                .map_err(sql)?;
            if removed != 1 {
                return Err(format!("pack {} is not the one consolidated", pack.seq));
            }
        }
        Ok(())
    }

    fn delete_from(&self, table: &str) -> Result<usize, String> {
        self.transaction
            .execute(
                &format!("DELETE FROM {table} WHERE pack_seq IN ({})", self.old_seqs),
                [],
            )
            .map_err(sql)
    }
}
