//! The explicit records: all but the file records, by (kind, id). The position
//! of one is its ordinal.
use super::identity::{Fanout, fanned, fanout_of, stored_key_bytes};
use super::metadata::{Checked, MetadataReader, write_location};
use super::*;
use std::ops::Range;

/// The nine `StoreObjectKind`s, Operations and StepObservations.
const MAX_KINDS: u64 = 11;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExplicitRecords {
    runs: Vec<KindRun>,
    ids: Vec<[u8; 32]>,
    locations: Vec<Location>,
}

/// The records of one kind.
#[derive(Debug, PartialEq, Eq)]
struct KindRun {
    kind: u8,
    ordinals: Range<usize>,
    fanout: Fanout,
}

impl ExplicitRecords {
    /// The section of `records`, in any order.
    pub(super) fn build(mut records: Vec<(u8, [u8; 32], Location)>) -> Checked<Self> {
        records.sort_unstable_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
        let mut section = Self::default();
        for run in records.chunk_by(|left, right| left.0 == right.0) {
            if run.windows(2).any(|pair| pair[0].1 == pair[1].1) {
                return Err("duplicate record in a pack");
            }
            let kind = run[0].0;
            let stored = stored_key_bytes(kind);
            if run
                .iter()
                .any(|(_, id, _)| id[stored..].iter().any(|byte| *byte != 0))
            {
                return Err("a history key longer than a pack stores");
            }
            section.ids.extend(run.iter().map(|(_, id, _)| *id));
            section
                .locations
                .extend(run.iter().map(|(_, _, location)| *location));
            section.end_run(kind);
        }
        Ok(section)
    }

    pub(super) fn read(reader: &mut MetadataReader<'_>, blocks: &[BlockInfo]) -> CasResult<Self> {
        let mut section = Self::default();
        for _ in 0..reader.count(MAX_KINDS)? {
            let kind = reader.u8()?;
            let known = kind_of_code(kind).is_some() || is_history_code(kind);
            if !known || section.runs.last().is_some_and(|run| run.kind >= kind) {
                return Err(reader.refusal("pack index kinds are invalid"));
            }
            section.read_run(reader, blocks, kind)?;
        }
        Ok(section)
    }

    fn read_run(
        &mut self,
        reader: &mut MetadataReader<'_>,
        blocks: &[BlockInfo],
        kind: u8,
    ) -> CasResult<()> {
        let start = self.ids.len();
        let count = reader.count(MAX_PACK_ENTRIES)?;
        if count == 0 || (start + count) as u64 > MAX_PACK_ENTRIES {
            return Err(reader.refusal("pack index kind count is invalid"));
        }
        let stored = stored_key_bytes(kind);
        // The keys first: a count past the metadata is refused before
        // anything is reserved for it.
        let keys = reader.take(count * stored)?;
        self.ids.extend(keys.chunks_exact(stored).map(|key| {
            let mut id = [0_u8; 32];
            id[..stored].copy_from_slice(key);
            id
        }));
        if self.ids[start..].windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(reader.refusal("pack index is not strictly sorted"));
        }
        self.locations.reserve(count);
        for _ in 0..count {
            self.locations
                .push(reader.location(blocks, max_record_body(kind))?);
        }
        self.end_run(kind);
        Ok(())
    }

    /// Makes the ids added since the last run the run of `kind`.
    fn end_run(&mut self, kind: u8) {
        let ordinals = self.runs.last().map_or(0, |run| run.ordinals.end)..self.ids.len();
        self.runs.push(KindRun {
            kind,
            fanout: fanout_of(self.ids[ordinals.clone()].iter()),
            ordinals,
        });
    }

    pub(super) fn write(&self, metadata: &mut Vec<u8>) {
        put_varint(metadata, self.runs.len() as u64);
        for run in &self.runs {
            metadata.push(run.kind);
            put_varint(metadata, run.ordinals.len() as u64);
            let stored = stored_key_bytes(run.kind);
            for id in &self.ids[run.ordinals.clone()] {
                metadata.extend_from_slice(&id[..stored]);
            }
            for location in &self.locations[run.ordinals.clone()] {
                write_location(metadata, *location);
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.ids.len()
    }

    pub(crate) fn find(&self, kind: u8, id: &[u8; 32]) -> Option<usize> {
        let run = self.runs.iter().find(|run| run.kind == kind)?;
        let near = fanned(&run.fanout, id);
        let first = run.ordinals.start + near.start;
        self.ids[first..run.ordinals.start + near.end]
            .binary_search(id)
            .ok()
            .map(|found| first + found)
    }

    /// Kind, id and location of record `ordinal`.
    pub(crate) fn get(&self, ordinal: usize) -> Option<(u8, &[u8; 32], Location)> {
        let run = self
            .runs
            .iter()
            .find(|run| run.ordinals.contains(&ordinal))?;
        Some((run.kind, &self.ids[ordinal], self.locations[ordinal]))
    }

    /// The ordinals of one kind, in id order.
    pub(crate) fn range(&self, kind: u8) -> Range<usize> {
        self.runs
            .iter()
            .find(|run| run.kind == kind)
            .map_or(0..0, |run| run.ordinals.clone())
    }

    pub(super) fn ids(&self, kind: u8) -> &[[u8; 32]] {
        &self.ids[self.range(kind)]
    }

    /// Kind and id of every record.
    pub(crate) fn identities(&self) -> impl Iterator<Item = (u8, &[u8; 32])> {
        self.runs.iter().flat_map(|run| {
            let ids = self.ids[run.ordinals.clone()].iter();
            ids.map(|id| (run.kind, id))
        })
    }

    /// Where every record is.
    pub(super) fn locations(&self) -> &[Location] {
        &self.locations
    }
}
