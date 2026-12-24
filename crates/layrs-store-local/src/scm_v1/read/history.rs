//! Reconstructible observation projection. The history sequence is only a
//! local snapshot boundary, never a Step timestamp or a portable ordering.
use super::*;
use serde::Deserialize;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ObservationSnapshot {
    pub space_id: SpaceId,
    pub watermark: i64,
    pub count: usize,
    pub digest: String,
}

pub struct ObservationProjection {
    pub snapshot: ObservationSnapshot,
    pub by_step: BTreeMap<StepId, Vec<StepObservation>>,
}

impl NativeScmReader<'_> {
    /// The Space's observations in history sequence order, the watermark a
    /// sequence. Complete: an unreadable pack that may hold the Space's
    /// history fails the query, never a partial page. The digest hashes each
    /// sequence and canonical payload; consolidation and metadata compaction
    /// leave it unchanged. A resumed snapshot excludes even backdated
    /// observations appended later; an invalidated one fails closed, and
    /// callers must start a new traversal explicitly.
    pub fn observation_projection(
        &self,
        space: &SpaceId,
        snapshot: Option<&ObservationSnapshot>,
    ) -> Result<ObservationProjection> {
        if snapshot.is_some_and(|s| s.space_id != *space || s.watermark < 0 || s.count > 100_000) {
            return Err(corruption("invalid observation snapshot scope or bounds"));
        }
        let catalog = self.catalog()?;
        // Bounded before any body is read: the section and the record lengths
        // decide.
        let records = catalog
            .history_in_space(
                &self.cas,
                crate::scm_v1::cas::OBSERVATION_KIND,
                space.as_str(),
                self.horizon.as_ref(),
                crate::scm_v1::cas::HistoryBounds {
                    watermark: snapshot
                        .map(|snapshot| u64::try_from(snapshot.watermark).unwrap_or(0)),
                    max_records: 100_000,
                    max_bytes: 64 * 1024 * 1024,
                },
            )
            .map_err(cas_read_error)?
            .ok_or(StoreError::AdmissionBudgetExceeded {
                resource: "history observations",
                limit: 100_000,
            })?;
        let watermark = match snapshot {
            Some(snapshot) => snapshot.watermark,
            None => records.last().map_or(0, |(sequence, _, _)| {
                i64::try_from(*sequence).unwrap_or(i64::MAX)
            }),
        };
        let mut digest = blake3::Hasher::new();
        digest.update(b"layrs-local-observation-snapshot-v2\0");
        digest.update(space.as_str().as_bytes());
        let mut by_step: BTreeMap<StepId, Vec<StepObservation>> = BTreeMap::new();
        for (sequence, key, body) in &records {
            let payload =
                std::str::from_utf8(body).map_err(|_| corruption("observation is not UTF-8"))?;
            let record: StepObservation =
                decode_payload(payload, "StepObservation", space.as_str())?;
            // Its id is the one its key names.
            if crate::scm_v1::cas::history_key(
                crate::scm_v1::cas::OBSERVATION_KIND,
                record.id().as_str(),
            ) != *key
            {
                return Err(corruption("observation is filed under another id's key"));
            }
            if record.space_id() != Some(space)
                || !self.object_admitted_to_space(
                    &StoreObjectId::Step(record.step_id().clone()),
                    space,
                )?
            {
                return Err(corruption("observation projection scope mismatch"));
            }
            digest.update(&sequence.to_le_bytes());
            digest.update(&(body.len() as u64).to_le_bytes());
            digest.update(body);
            by_step
                .entry(record.step_id().clone())
                .or_default()
                .push(record);
        }
        let rebuilt = ObservationSnapshot {
            space_id: space.clone(),
            watermark,
            count: records.len(),
            digest: digest.finalize().to_hex().to_string(),
        };
        if snapshot.is_some_and(|expected| expected != &rebuilt) {
            return Err(corruption(
                "observation snapshot changed; restart history query",
            ));
        }
        Ok(ObservationProjection {
            snapshot: rebuilt,
            by_step,
        })
    }
}
