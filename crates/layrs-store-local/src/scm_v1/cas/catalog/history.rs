//! The history records (Operations and StepObservations) of the registered packs.
use super::super::pack::{self, Location};
use super::*;
use std::collections::{BTreeMap, HashMap};

impl RegisteredCatalog {
    /// A history record's body, from a block checked against its registered
    /// hash: a history id is not a content address.
    fn history_body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let raw = self.history_raw_body(cas, pack, kind, location)?;
        let loaded = &self.packs[pack].pack;
        history_canonical(&raw, &loaded.path)
    }

    /// A history record's stored body, from a block checked against its
    /// registered hash.
    fn history_raw_body(
        &self,
        cas: &NativeCas,
        pack: usize,
        kind: u8,
        location: Location,
    ) -> CasResult<Vec<u8>> {
        let block = self.checked_block(cas, pack, location.block)?;
        let loaded = &self.packs[pack].pack;
        Ok(pack::record_body(&block, location, kind, &loaded.path)?.to_vec())
    }

    /// The history record of `code` and `key` with its sequence, from the packs
    /// before `horizon` (all of them without one). Complete: an unreadable pack
    /// that may hold it, a damaged block, or two registered copies that differ
    /// is an error, never an answer.
    pub(crate) fn history_record(
        &self,
        cas: &NativeCas,
        code: u8,
        key: &[u8; 32],
        horizon: Option<&DurableHorizon>,
    ) -> CasResult<Option<(Vec<u8>, u64)>> {
        let mut found: Option<(Vec<u8>, u64)> = None;
        for (position, registered) in self.packs.iter().enumerate() {
            if horizon
                .and_then(|horizon| horizon.pack_seq)
                .is_some_and(|seq| registered.seq >= seq)
            {
                continue;
            }
            let index = &registered.pack.index;
            let Some(ordinal) = index.find(code, key) else {
                continue;
            };
            let vanished = || pack::pack_corruption(&self_path(), "history record vanished");
            let entry = index.history_entry(ordinal).ok_or_else(vanished)?;
            let sequence = entry.sequence;
            let (_, _, location) = index.explicit(ordinal).ok_or_else(vanished)?;
            let body = self.history_body(cas, position, code, location)?;
            match &found {
                None => found = Some((body, sequence)),
                Some((other, other_sequence)) => {
                    if *other != body || *other_sequence != sequence {
                        return Err(pack::pack_corruption(
                            &self_path(),
                            "two registered copies of a history record differ",
                        ));
                    }
                }
            }
        }
        // Complete whether or not a readable copy was found: an unreadable pack
        // that may hold the key could hold other bytes.
        self.complete(|| Ok(vec![super::keys::explicit_key(code, key)]), ())?;
        Ok(found)
    }

    /// The history records of `code` in `space`, in sequence order (equal
    /// copies once), from the packs before `horizon`. Complete: an
    /// unreadable pack that may hold history of `space` is an error.
    pub(crate) fn history_in_space(
        &self,
        cas: &NativeCas,
        code: u8,
        space: &str,
        horizon: Option<&DurableHorizon>,
        bounds: HistoryBounds,
    ) -> CasResult<Option<SpaceHistory>> {
        self.complete(|| Ok(vec![super::keys::space_history_key(space)]), ())?;
        // The section and the locations bound what is read before any body
        // is: records at or below the watermark, their count and stored
        // lengths.
        let vanished = || pack::pack_corruption(&self_path(), "history record vanished");
        let mut wanted: Vec<(usize, u64, [u8; 32], Location)> = Vec::new();
        let mut bytes = 0_u64;
        for (position, registered) in self.packs.iter().enumerate() {
            if horizon
                .and_then(|horizon| horizon.pack_seq)
                .is_some_and(|seq| registered.seq >= seq)
            {
                continue;
            }
            let index = &registered.pack.index;
            let Ok(table) = index
                .spaces
                .binary_search_by(|name| name.as_str().cmp(space))
            else {
                continue;
            };
            for entry in &index.history {
                if entry.space != Some(table as u32)
                    || bounds
                        .watermark
                        .is_some_and(|watermark| entry.sequence > watermark)
                {
                    continue;
                }
                let (kind, key, location) = index
                    .explicit(entry.ordinal as usize)
                    .ok_or_else(vanished)?;
                if kind != code {
                    continue;
                }
                bytes = bytes.saturating_add(u64::from(location.length));
                wanted.push((position, entry.sequence, *key, location));
                if wanted.len() > bounds.max_records || bytes > bounds.max_bytes {
                    return Ok(None);
                }
            }
        }
        let mut records: BTreeMap<u64, ([u8; 32], Vec<u8>)> = BTreeMap::new();
        let mut sequences_of: HashMap<[u8; 32], u64> = HashMap::new();
        let mut decoded = 0_u64;
        for (position, sequence, key, location) in wanted {
            // The canonical bytes it will hold are bounded before the record
            // is decoded.
            let path = &self.packs[position].pack.path;
            let raw = self.history_raw_body(cas, position, code, location)?;
            let expanded = binary_expanded_len(code, None, &raw).ok_or_else(|| {
                pack::pack_corruption(path, "binary history record does not walk")
            })?;
            decoded = decoded.saturating_add(expanded);
            if decoded > bounds.max_bytes {
                return Ok(None);
            }
            let body = history_canonical(&raw, path)?;
            if let Some(other) = sequences_of.insert(key, sequence) {
                if other != sequence {
                    return Err(pack::pack_corruption(
                        &self_path(),
                        "a history record is registered at two sequences",
                    ));
                }
            }
            match records.get(&sequence) {
                None => {
                    records.insert(sequence, (key, body));
                }
                Some((other_key, other)) if *other_key == key && *other == body => {}
                Some(_) => {
                    return Err(pack::pack_corruption(
                        &self_path(),
                        "two history records share a sequence",
                    ));
                }
            }
        }
        Ok(Some(
            records
                .into_iter()
                .map(|(sequence, (key, body))| (sequence, key, body))
                .collect(),
        ))
    }

    /// The highest history sequence of the readable packs (0: none).
    pub(crate) fn max_history_sequence(&self) -> u64 {
        self.packs
            .iter()
            .flat_map(|registered| registered.pack.index.history.iter())
            .map(|entry| entry.sequence)
            .max()
            .unwrap_or(0)
    }
}

/// A Space's history records in sequence order: (sequence, key, body).
pub(crate) type SpaceHistory = Vec<(u64, [u8; 32], Vec<u8>)>;

/// A history record's typed form, checked: its bytes canonical, its id the
/// one `key` names, its Space the one its section entry names.
pub(crate) fn decode_history_record(
    code: u8,
    key: &[u8; 32],
    body: &[u8],
    space: Option<&str>,
) -> Result<layrs_store::scm::EntityRecord, String> {
    use layrs_store::scm::EntityRecord;
    let record = if code == pack::OPERATION_KIND {
        serde_json::from_slice(body).map(EntityRecord::Operation)
    } else {
        serde_json::from_slice(body).map(EntityRecord::StepObservation)
    }
    .map_err(|error| format!("history record does not decode: {error}"))?;
    let (canonical, record_space) = match &record {
        EntityRecord::Operation(value) => (
            layrs_core::scm::canonical_json(value),
            Some(value.space_id().as_str()),
        ),
        EntityRecord::StepObservation(value) => (
            layrs_core::scm::canonical_json(value),
            value.space_id().map(|space| space.as_str()),
        ),
        _ => return Err("history record of an unknown kind".into()),
    };
    if canonical.map_err(|error| error.to_string())? != body {
        return Err("history record is not canonical".into());
    }
    if pack::history_key(code, record.id_str()) != *key {
        return Err("history record is filed under another id's key".into());
    }
    if record_space != space {
        return Err("history record's Space differs from its section entry".into());
    }
    Ok(record)
}

/// What a history query may read: records at or below `watermark` (all
/// without one), at most `max_records` of them and `max_bytes` stored bytes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryBounds {
    pub(crate) watermark: Option<u64>,
    pub(crate) max_records: usize,
    pub(crate) max_bytes: u64,
}
