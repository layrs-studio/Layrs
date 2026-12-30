//! The Operations and StepObservations of a batch, records of its pack.
use super::*;
use crate::scm_v1::cas::{HistoryPut, OBSERVATION_KIND, OPERATION_KIND, history_key};

/// The history records a batch places, and the clock move they take.
type PlannedHistory = (Vec<HistoryPut>, Option<(u64, u64)>);

/// The batch's new history records (Operations, then StepObservations, in
/// batch order), with consecutive sequences from the clock and the clock
/// move. Complete: a record the Store holds with other bytes, or that an
/// unreadable pack may hold, refuses the batch; one it holds with equal
/// bytes keeps its sequence and is not placed again.
pub(super) fn plan_history(
    connection: &Connection,
    cas: &NativeCasWriter<'_>,
    catalog: &RegisteredCatalog,
    batch: &WriteBatch,
) -> Result<PlannedHistory> {
    let mut planned: Vec<HistoryPut> = Vec::new();
    let mut placed: HashMap<(u8, [u8; 32]), &str> = HashMap::new();
    for (code, id, body, space) in history_records(batch)? {
        let key = history_key(code, id);
        // Keys keep 16 bytes: an id whose key another id holds, stored or in
        // this batch, is refused, never merged.
        let collision = || StoreError::AdmissionRejected {
            kind: "history key collision",
            id: id.to_owned(),
        };
        let stored = catalog
            .history_record(cas.reader(), code, &key, None)
            .map_err(cas_backend)?;
        if let Some((stored, _)) = stored {
            if stored == body {
                continue;
            }
            return Err(match body_id(code, &stored) {
                Some(other) if other != id => collision(),
                Some(_) => corruption(format!("immutable entity {id} has conflicting payload")),
                None => corruption(format!("the history record filed for {id} does not decode")),
            });
        }
        if placed
            .insert((code, key), id)
            .is_some_and(|other| other != id)
        {
            return Err(collision());
        }
        planned.push(HistoryPut {
            code,
            key,
            body,
            sequence: planned.len() as u64,
            space,
        });
    }
    if planned.is_empty() {
        return Ok((planned, None));
    }
    let from = next_sequence(connection, catalog)?;
    let to = from
        .checked_add(planned.len() as u64)
        .filter(|to| *to <= i64::MAX as u64)
        .ok_or_else(|| corruption("the history clock is exhausted"))?;
    for record in &mut planned {
        record.sequence += from;
    }
    Ok((planned, Some((from, to))))
}

/// Each history record of a batch: its kind, id, canonical body and Space.
type HistoryRecord<'b> = (u8, &'b str, Vec<u8>, Option<String>);

/// Operations first, then StepObservations, in batch order.
fn history_records(batch: &WriteBatch) -> Result<Vec<HistoryRecord<'_>>> {
    let (mut records, mut observations) = (Vec::new(), Vec::new());
    for record in batch.entity_records() {
        match record {
            EntityRecord::Operation(value) => records.push((
                OPERATION_KIND,
                value.id().as_str(),
                json(value)?.into_bytes(),
                Some(value.space_id().to_string()),
            )),
            EntityRecord::StepObservation(value) => observations.push((
                OBSERVATION_KIND,
                value.id().as_str(),
                json(value)?.into_bytes(),
                value.space_id().map(ToString::to_string),
            )),
            _ => {}
        }
    }
    records.append(&mut observations);
    Ok(records)
}

fn next_sequence(connection: &Connection, catalog: &RegisteredCatalog) -> Result<u64> {
    let next: i64 = connection
        .query_row(
            "SELECT next_sequence FROM history_clock WHERE singleton=1",
            [],
            |row| row.get(0),
        )
        .map_err(sql_backend)?;
    u64::try_from(next)
        .ok()
        .filter(|next| *next >= 1 && *next > catalog.max_history_sequence())
        .ok_or_else(|| corruption("the history clock is behind the registered history"))
}

/// Whether a registered pack holds the record of `id`, not only its key: keys
/// keep 16 bytes, two ids may share one.
pub(super) fn holds(
    catalog: &RegisteredCatalog,
    cas: &NativeCas,
    code: u8,
    id: &str,
) -> Result<bool> {
    let record = catalog
        .history_record(cas, code, &history_key(code, id), None)
        .map_err(cas_backend)?;
    Ok(record.is_some_and(|(body, _)| body_id(code, &body).as_deref() == Some(id)))
}

/// The id a history record's canonical `body` (kind `code`) names, `None`
/// when it does not decode: its key keeps 16 bytes of a derivation, so
/// another id's record may be filed under the same key.
pub(super) fn body_id(code: u8, body: &[u8]) -> Option<String> {
    if code == OPERATION_KIND {
        serde_json::from_slice::<Operation>(body)
            .ok()
            .map(|value| value.id().as_str().to_owned())
    } else {
        serde_json::from_slice::<StepObservation>(body)
            .ok()
            .map(|value| value.id().as_str().to_owned())
    }
}
