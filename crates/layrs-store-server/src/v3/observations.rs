//! Authenticated observation provenance, separate from local capture authority.
use super::*;
use layrs_core::scm::{
    ActorId, CaptureReason, Metadata, MetadataEntry, ObjectId, ObservationId, SpaceId, StepId,
    StepObservation, Timestamp,
};
use layrs_sync::v3::PrincipalId;
use serde::{Deserialize, Serialize};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use std::collections::BTreeMap;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) mod assertions;

const MAX_ROWS: u64 = 100_000;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_RECORD: usize = 4096;
fn invalid() -> V3StoreError {
    V3StoreError::InvalidDescriptor("invalid published observation snapshot or filter".into())
}
fn corrupt() -> V3StoreError {
    V3StoreError::CorruptObject("published observation provenance mismatch".into())
}
fn instant(value: &Timestamp) -> V3StoreResult<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str(), &Rfc3339).map_err(|_| invalid())
}
fn digest(bytes: &[u8]) -> ObjectId {
    ObjectId::parse(format!("blake3:{}", blake3::hash(bytes))).expect("digest")
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishedObservationFilter {
    pub actor_id: Option<ActorId>,
    pub since: Option<Timestamp>,
    pub until: Option<Timestamp>,
}
impl PublishedObservationFilter {
    pub fn validate(&self) -> V3StoreResult<()> {
        if let (Some(since), Some(until)) = (&self.since, &self.until) {
            if instant(since)? > instant(until)? {
                return Err(invalid());
            }
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishedObservationSnapshot {
    pub version: u32,
    pub space_id: SpaceId,
    pub max_ordinal: u64,
    pub count: u64,
    pub digest: ObjectId,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublishedObservationProvenance {
    ServerAdmission,
    ClientAssertion,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PublishedStepObservation {
    pub observation: StepObservation,
    pub provenance: PublishedObservationProvenance,
    pub principal_id: PrincipalId,
    pub received_at: Timestamp,
    pub request_digest: ObjectId,
}
pub(crate) struct PublishedObservationIndex {
    snapshot: PublishedObservationSnapshot,
    by_step: BTreeMap<StepId, Vec<PublishedStepObservation>>,
}
impl PublishedObservationIndex {
    pub(crate) fn snapshot(&self) -> &PublishedObservationSnapshot {
        &self.snapshot
    }
    pub(crate) fn observations(&self, step: &StepId) -> &[PublishedStepObservation] {
        self.by_step.get(step).map(Vec::as_slice).unwrap_or(&[])
    }
    pub(crate) fn matches(
        &self,
        step: &StepId,
        filter: &PublishedObservationFilter,
    ) -> V3StoreResult<bool> {
        filter.validate()?;
        if filter.actor_id.is_none() && filter.since.is_none() && filter.until.is_none() {
            return Ok(true);
        }
        let since = filter.since.as_ref().map(instant).transpose()?;
        let until = filter.until.as_ref().map(instant).transpose()?;
        for value in self.observations(step) {
            let when = instant(&value.received_at)?;
            if filter
                .actor_id
                .as_ref()
                .is_none_or(|actor| value.observation.actor_id() == Some(actor))
                && since.is_none_or(|start| when >= start)
                && until.is_none_or(|end| when <= end)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Called after Step admission under the same identity and Space locks. New
/// Steps only: republishing an old graph must not claim authorship or append noise.
pub(crate) async fn record_admissions(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    space: &SpaceId,
    request_digest: &ObjectId,
    steps: &[StepId],
    received_at: &Timestamp,
) -> V3StoreResult<Vec<ObservationId>> {
    let received_at = server_timestamp(received_at)?;
    let metadata = admission_metadata(&principal.principal_id, request_digest)?;
    let mut observations = Vec::with_capacity(steps.len());
    for step in steps {
        let identity = serde_jcs::to_vec(&(
            "layrs.server-admission-observation.v1",
            space,
            step,
            request_digest,
        ))
        .map_err(|_| corrupt())?;
        let id = ObservationId::parse(format!("observation:{}", blake3::hash(&identity)))
            .map_err(|_| corrupt())?;
        let observation = StepObservation::new(
            id,
            step.clone(),
            Some(space.clone()),
            None,
            None,
            Some(principal.actor_id.clone()),
            None,
            received_at.clone(),
            CaptureReason::Received,
            metadata.clone(),
        );
        let canonical = serde_jcs::to_string(&observation).map_err(|_| corrupt())?;
        observations.push((observation, canonical));
    }
    append(
        tx,
        principal,
        space,
        request_digest,
        "server_admission",
        &observations
            .iter()
            .map(|(observation, canonical)| (observation, canonical.as_str()))
            .collect::<Vec<_>>(),
        &received_at,
    )
    .await?;
    let mut ids: Vec<_> = observations.iter().map(|(o, _)| o.id().clone()).collect();
    ids.sort();
    Ok(ids)
}

fn admission_metadata(
    principal: &PrincipalId,
    request_digest: &ObjectId,
) -> V3StoreResult<Metadata> {
    let entries = [
        ("provenance", "server_admission"),
        ("principalId", principal.as_str()),
        ("requestDigest", request_digest.as_str()),
    ];
    let entries = entries.map(|(name, value)| MetadataEntry::new(name, value));
    let entries = entries.into_iter().collect::<Result<_, _>>();
    Metadata::new(entries.map_err(|_| corrupt())?).map_err(|_| corrupt())
}

/// Records observations with their canonical bytes after those `space` has.
async fn append(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    space: &SpaceId,
    request_digest: &ObjectId,
    provenance: &str,
    observations: &[(&StepObservation, &str)],
    received_at: &Timestamp,
) -> V3StoreResult<()> {
    let ids: Vec<_> = observations.iter().map(|(o, _)| o.id().as_str()).collect();
    let steps: Vec<_> = observations
        .iter()
        .map(|(o, _)| o.step_id().as_str())
        .collect();
    let records: Vec<_> = observations.iter().map(|(_, record)| *record).collect();
    let observed: Vec<_> = observations
        .iter()
        .map(|(o, _)| o.observed_at().as_str())
        .collect();
    let digests: Vec<_> = records
        .iter()
        .map(|record| digest(record.as_bytes()).to_string())
        .collect();
    sqlx::query("INSERT INTO step_observations(observation_id,space_id,step_id,canonical_record_jcs,observed_at) SELECT id,$1,step,record,observed::timestamptz FROM UNNEST($2::TEXT[],$3::TEXT[],$4::TEXT[],$5::TEXT[]) AS o(id,step,record,observed)")
        .bind(space.as_str()).bind(&ids).bind(&steps).bind(&records).bind(observed).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO layrs_collaboration.published_step_observations(observation_id,space_id,step_id,principal_id,request_digest,record_digest,received_at,provenance,ordinal) SELECT id,$1,step,$2,$3,digest,$4::timestamptz,$5,ordinal+(SELECT COALESCE(max(ordinal),0) FROM layrs_collaboration.published_step_observations WHERE space_id=$1) FROM UNNEST($6::TEXT[],$7::TEXT[],$8::TEXT[]) WITH ORDINALITY AS o(id,step,digest,ordinal)")
        .bind(space.as_str()).bind(principal.principal_id.as_str()).bind(request_digest.as_str()).bind(received_at.as_str()).bind(provenance).bind(&ids).bind(&steps).bind(digests).execute(&mut **tx).await?;
    Ok(())
}

fn server_timestamp(value: &Timestamp) -> V3StoreResult<Timestamp> {
    let when = instant(value)?;
    let when = when
        .replace_nanosecond(when.nanosecond() / 1000 * 1000)
        .map_err(|_| corrupt())?;
    Timestamp::parse(when.format(&Rfc3339).map_err(|_| corrupt())?).map_err(|_| corrupt())
}

impl PgV3Repository {
    /// Internal index only: history must still authorize each returned Step and
    /// revalidate the captured identity/epoch before exposing metadata.
    pub(crate) async fn published_observations(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        pinned: Option<&PublishedObservationSnapshot>,
    ) -> V3StoreResult<PublishedObservationIndex> {
        self.history_allowed(
            principal,
            authority,
            vec![AuthorizationTarget::Space(authority.space_id.clone())],
        )
        .await?;
        if pinned.is_some_and(|s| {
            s.version != 2
                || s.space_id != authority.space_id
                || s.count > MAX_ROWS
                || s.max_ordinal > i64::MAX as u64
        }) {
            return Err(invalid());
        }
        let space = &authority.space_id;
        let mut read = self.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *read)
            .await?;
        let max_ordinal = last_ordinal(&mut read, space, pinned).await?;
        let rows=sqlx::query("SELECT p.ordinal,p.observation_id,p.step_id,p.principal_id,p.request_digest,p.record_digest,p.provenance,to_char(p.received_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS received_at,o.canonical_record_jcs,o.space_id AS observation_space,a.actor_id FROM layrs_collaboration.published_step_observations p LEFT JOIN step_observations o ON o.observation_id=p.observation_id JOIN principals a ON a.principal_id=p.principal_id WHERE p.space_id=$1 AND p.ordinal<=$2 ORDER BY p.ordinal")
            .bind(space.as_str()).bind(max_ordinal as i64).fetch_all(&mut *read).await?;
        read.commit().await?;

        let mut digest = SnapshotDigest::new();
        let mut by_step: BTreeMap<StepId, Vec<PublishedStepObservation>> = BTreeMap::new();
        for row in &rows {
            let canonical: Option<&str> = row.get("canonical_record_jcs");
            let canonical = canonical.ok_or_else(corrupt)?;
            let published = verified(row, canonical, space)?;
            digest.add(row.get("ordinal"), canonical, &published)?;
            let step = published.observation.step_id().clone();
            by_step.entry(step).or_default().push(published);
        }
        let snapshot = PublishedObservationSnapshot {
            version: 2,
            space_id: space.clone(),
            max_ordinal,
            count: rows.len() as u64,
            digest: digest.finish(),
        };
        if pinned.is_some_and(|old| old != &snapshot) {
            return Err(invalid());
        }
        Ok(PublishedObservationIndex { snapshot, by_step })
    }
}

/// The last ordinal of the snapshot, whose observations are few and small
/// enough to be read.
async fn last_ordinal(
    read: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    pinned: Option<&PublishedObservationSnapshot>,
) -> V3StoreResult<u64> {
    let current: i64 = sqlx::query_scalar("SELECT COALESCE(max(ordinal),0) FROM layrs_collaboration.published_step_observations WHERE space_id=$1")
        .bind(space.as_str()).fetch_one(&mut **read).await?;
    let last = pinned.map_or(current as u64, |s| s.max_ordinal);
    if last > current as u64 {
        return Err(invalid());
    }
    let (count, bytes): (i64, i64) = sqlx::query_as("SELECT count(*),COALESCE(sum(octet_length(o.canonical_record_jcs)),0)::bigint FROM layrs_collaboration.published_step_observations p LEFT JOIN step_observations o ON o.observation_id=p.observation_id WHERE p.space_id=$1 AND p.ordinal<=$2")
        .bind(space.as_str()).bind(last as i64).fetch_one(&mut **read).await?;
    if count as u64 > MAX_ROWS || bytes as u64 > MAX_BYTES {
        return Err(V3StoreError::LimitExceeded {
            resource: "published observations",
            limit: MAX_ROWS,
        });
    }
    Ok(last)
}

/// An observation that says what the server wrote about it.
fn verified(
    row: &PgRow,
    canonical: &str,
    space: &SpaceId,
) -> V3StoreResult<PublishedStepObservation> {
    if canonical.len() > MAX_RECORD {
        return Err(corrupt());
    }
    let observation: StepObservation = serde_json::from_str(canonical).map_err(|_| corrupt())?;
    let received = Timestamp::parse(row.get::<String, _>("received_at")).map_err(|_| corrupt())?;
    let published = PublishedStepObservation {
        provenance: match row.get("provenance") {
            "server_admission" => PublishedObservationProvenance::ServerAdmission,
            "client_assertion" => PublishedObservationProvenance::ClientAssertion,
            _ => return Err(corrupt()),
        },
        principal_id: PrincipalId::parse(row.get::<String, _>("principal_id"))
            .map_err(|_| corrupt())?,
        received_at: server_timestamp(&received)?,
        request_digest: ObjectId::parse(row.get::<String, _>("request_digest"))
            .map_err(|_| corrupt())?,
        observation,
    };
    let observation = &published.observation;
    if digest(canonical.as_bytes()).as_str() != row.get::<&str, _>("record_digest")
        || serde_jcs::to_string(observation).map_err(|_| corrupt())? != canonical
        || observation.id().as_str() != row.get::<&str, _>("observation_id")
        || observation.space_id() != Some(space)
        || row.get::<Option<&str>, _>("observation_space") != Some(space.as_str())
        || observation.step_id().as_str() != row.get::<&str, _>("step_id")
        || observation.actor_id().map(ActorId::as_str) != Some(row.get("actor_id"))
        || observation.operation_id().is_some()
        || observation.worktree_id().is_some()
        || observation.device_id().is_some()
        || !has_provenance(&published, space)?
    {
        return Err(corrupt());
    }
    Ok(published)
}

fn has_provenance(published: &PublishedStepObservation, space: &SpaceId) -> V3StoreResult<bool> {
    let observation = &published.observation;
    match published.provenance {
        PublishedObservationProvenance::ServerAdmission => {
            let metadata = admission_metadata(&published.principal_id, &published.request_digest)?;
            Ok(observation.capture_reason() == CaptureReason::Received
                && observation.metadata() == &metadata
                && instant(observation.observed_at())? == instant(&published.received_at)?)
        }
        PublishedObservationProvenance::ClientAssertion => {
            let id = layrs_sync::v3::client_observation_id(
                space,
                &published.principal_id,
                observation.step_id(),
                observation.observed_at(),
                observation.capture_reason(),
            );
            Ok(observation.id() == &id.map_err(|_| corrupt())?
                && observation.metadata().entries().is_empty())
        }
    }
}

/// The digest of a snapshot, observation by observation.
struct SnapshotDigest(blake3::Hasher);

impl SnapshotDigest {
    fn new() -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"layrs.published-observation-snapshot.v2\0");
        Self(hasher)
    }

    fn add(
        &mut self,
        ordinal: i64,
        canonical: &str,
        published: &PublishedStepObservation,
    ) -> V3StoreResult<()> {
        let provenance = serde_jcs::to_vec(&(
            &published.provenance,
            &published.principal_id,
            &published.received_at,
            &published.request_digest,
        ))
        .map_err(|_| corrupt())?;
        self.0.update(&ordinal.to_le_bytes());
        for part in [canonical.as_bytes(), &provenance] {
            self.0.update(&(part.len() as u64).to_le_bytes());
            self.0.update(part);
        }
        Ok(())
    }

    fn finish(self) -> ObjectId {
        ObjectId::parse(format!("blake3:{}", self.0.finalize())).expect("digest")
    }
}
