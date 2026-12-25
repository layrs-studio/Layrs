//! The history section: the place of each Operation and StepObservation in the
//! history of the Store, and its Space.
use super::metadata::{Checked, MetadataReader};
use super::*;
use std::collections::HashMap;

/// Longest Space id the section names.
const MAX_SPACE_ID_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HistoryEntry {
    pub(crate) ordinal: u32,
    /// Its sequence in the Store's history clock.
    pub(crate) sequence: u64,
    /// Its Space, as a position in the section's table.
    pub(crate) space: Option<u32>,
}

/// A history record of a pack being built.
#[derive(PartialEq, Eq)]
pub(super) struct HistoryRecord {
    pub(super) sequence: u64,
    pub(super) space: Option<String>,
    /// The blake3 of its canonical form.
    pub(super) body: blake3::Hash,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct HistorySection {
    /// One per history record, by (Space, sequence).
    pub(crate) entries: Vec<HistoryEntry>,
    /// The Space ids they name, sorted.
    pub(crate) spaces: Vec<String>,
    /// The position in `entries` of each explicit record's, by ordinal;
    /// `NO_HISTORY` for the other kinds.
    by_ordinal: Vec<u32>,
}

/// Past every position: a pack has at most `MAX_PACK_ENTRIES` records.
const NO_HISTORY: u32 = u32::MAX;

impl HistorySection {
    /// The section of `records`, by kind code and key.
    pub(super) fn build(
        records: &HashMap<(u8, [u8; 32]), HistoryRecord>,
        explicit: &ExplicitRecords,
    ) -> Checked<Self> {
        let mut spaces: Vec<String> = records
            .values()
            .filter_map(|record| record.space.clone())
            .collect();
        spaces.sort_unstable();
        spaces.dedup();
        let mut entries = Vec::with_capacity(records.len());
        for ((code, key), record) in records {
            let ordinal = explicit
                .find(*code, key)
                .ok_or("a history record is not in the pack")?;
            let space = record.space.as_ref();
            entries.push(HistoryEntry {
                ordinal: ordinal as u32,
                sequence: record.sequence,
                space: space.and_then(|space| Some(spaces.binary_search(space).ok()? as u32)),
            });
        }
        entries.sort_unstable_by_key(|entry| (entry.space, entry.sequence));
        Self::checked(entries, spaces, explicit)
    }

    /// Every history record has one entry, every entry names one, and
    /// sequences are positive and unique in the pack.
    fn checked(
        entries: Vec<HistoryEntry>,
        spaces: Vec<String>,
        explicit: &ExplicitRecords,
    ) -> Checked<Self> {
        if spaces.first().is_some_and(String::is_empty)
            || spaces.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("pack history Spaces are not sorted");
        }
        let records = [OPERATION_KIND, OBSERVATION_KIND].map(|code| explicit.range(code));
        if entries.len() != records.iter().map(ExactSizeIterator::len).sum::<usize>() {
            return Err("pack history section does not cover every history record");
        }
        let mut by_ordinal = vec![NO_HISTORY; explicit.len()];
        for (position, entry) in entries.iter().enumerate() {
            let ordinal = entry.ordinal as usize;
            if !records.iter().any(|records| records.contains(&ordinal))
                || std::mem::replace(&mut by_ordinal[ordinal], position as u32) != NO_HISTORY
            {
                return Err("pack history entry names no history record or repeats one");
            }
        }
        let mut sequences: Vec<u64> = entries.iter().map(|entry| entry.sequence).collect();
        sequences.sort_unstable();
        if sequences.first() == Some(&0) || sequences.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err("pack history sequence is invalid");
        }
        let place = |entry: &HistoryEntry| (entry.space, entry.sequence);
        if entries
            .windows(2)
            .any(|pair| place(&pair[0]) >= place(&pair[1]))
        {
            return Err("pack history section is not sorted");
        }
        Ok(Self {
            entries,
            spaces,
            by_ordinal,
        })
    }

    pub(super) fn read(
        reader: &mut MetadataReader<'_>,
        explicit: &ExplicitRecords,
    ) -> CasResult<Self> {
        let count = reader.count(MAX_PACK_ENTRIES)?;
        let mut spaces = Vec::with_capacity(count.min(1 << 12));
        for _ in 0..count {
            let length = reader.count(MAX_SPACE_ID_BYTES)?;
            let space = std::str::from_utf8(reader.take(length)?)
                .map_err(|_| reader.refusal("pack history Space is not UTF-8"))?;
            spaces.push(space.to_owned());
        }
        let count = reader.count(explicit.len() as u64)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(HistoryEntry {
                ordinal: reader.varint(explicit.len() as u64 - 1)? as u32,
                sequence: reader.varint(i64::MAX as u64)?,
                // 0: none.
                space: (reader.varint(spaces.len() as u64)? as u32).checked_sub(1),
            });
        }
        reader.checked(Self::checked(entries, spaces, explicit))
    }

    pub(super) fn write(&self, metadata: &mut Vec<u8>) {
        put_varint(metadata, self.spaces.len() as u64);
        for space in &self.spaces {
            put_varint(metadata, space.len() as u64);
            metadata.extend_from_slice(space.as_bytes());
        }
        put_varint(metadata, self.entries.len() as u64);
        for entry in &self.entries {
            put_varint(metadata, u64::from(entry.ordinal));
            put_varint(metadata, entry.sequence);
            put_varint(
                metadata,
                entry.space.map_or(0, |space| u64::from(space) + 1),
            );
        }
    }

    /// The entry of the explicit record `ordinal`, when it is one of history.
    pub(crate) fn entry(&self, ordinal: usize) -> Option<&HistoryEntry> {
        let position = *self.by_ordinal.get(ordinal)?;
        self.entries.get(position as usize)
    }

    pub(crate) fn space_of(&self, entry: &HistoryEntry) -> Option<&str> {
        self.spaces.get(entry.space? as usize).map(String::as_str)
    }
}
