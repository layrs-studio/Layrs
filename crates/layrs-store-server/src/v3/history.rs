//! Immutable-root DAG pages. Cursor state never grants access to an object.
use super::*;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use layrs_core::scm::{ObjectId, RepoPath, SpaceId, Step, StepId};
use layrs_sync::v3::ObjectKind;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StepHistoryRequest {
    pub anchor: StepId,
    pub cursor: Option<String>,
    pub limit: u16,
    #[serde(default)]
    pub path: Option<RepoPath>,
    #[serde(default)]
    pub filter: PublishedObservationFilter,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StepHistoryResponse {
    pub anchor: StepId,
    pub steps: Vec<Step>,
    pub next: Option<String>,
    pub path: Option<RepoPath>,
    pub filter: PublishedObservationFilter,
    pub observation_snapshot: PublishedObservationSnapshot,
    pub observations: BTreeMap<StepId, Vec<PublishedStepObservation>>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cursor {
    version: u8,
    space: SpaceId,
    principal: layrs_sync::v3::PrincipalId,
    epoch: u64,
    anchor: StepId,
    offset: usize,
    #[serde(default)]
    path: Option<RepoPath>,
    filter: PublishedObservationFilter,
    observation_snapshot: PublishedObservationSnapshot,
}
fn invalid() -> V3StoreError {
    V3StoreError::InvalidDescriptor("invalid history page or cursor".into())
}

/// Steps a page authorizes and reads together.
const READ_TOGETHER: usize = 64;
/// Canonical bytes a page may read.
pub(super) const PAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Canonical bytes read for Steps the page has not reached, on top of these.
pub(super) const AHEAD_BYTES: u64 = 16 * 1024 * 1024;

pub(super) fn history_objects(
    authority: &SpaceAuthority,
    ids: &[&str],
) -> V3StoreResult<Vec<AuthorizationTarget>> {
    ids.iter()
        .map(|id| {
            Ok(AuthorizationTarget::Object {
                space_id: authority.space_id.clone(),
                object_id: ObjectId::parse(*id).map_err(|_| V3StoreError::IdentityMismatch)?,
            })
        })
        .collect()
}
impl PgV3Repository {
    /// Parents retain canonical order. New publications cannot change a page
    /// anchored to this immutable Step. Local observations are not fabricated.
    pub async fn step_history(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        request: StepHistoryRequest,
    ) -> V3StoreResult<StepHistoryResponse> {
        if !(1..=100).contains(&request.limit)
            || request
                .path
                .as_ref()
                .is_some_and(|path| path.as_str().len() > 256)
        {
            return Err(invalid());
        }
        request.filter.validate()?;
        self.history_allowed(
            principal,
            authority,
            vec![AuthorizationTarget::Space(authority.space_id.clone())],
        )
        .await?;
        if let Some(path) = &request.path {
            self.history_allowed(
                principal,
                authority,
                vec![AuthorizationTarget::Path {
                    space_id: authority.space_id.clone(),
                    repo_path: path.clone(),
                }],
            )
            .await?;
        }
        let (offset, pinned) = if let Some(encoded) = &request.cursor {
            if encoded.len() > 4096 {
                return Err(invalid());
            }
            let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?;
            let cursor: Cursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
            if cursor.version != 2
                || cursor.space != authority.space_id
                || cursor.principal != principal.principal_id
                || cursor.anchor != request.anchor
                || cursor.path != request.path
                || cursor.filter != request.filter
                || cursor.offset > 100_000
            {
                return Err(invalid());
            }
            if cursor.epoch != authority.authorization_epoch {
                return Err(V3StoreError::AuthorizationEpochChanged);
            }
            (cursor.offset, Some(cursor.observation_snapshot))
        } else {
            (0, None)
        };
        let projection = self
            .published_observations(principal, authority, pinned.as_ref())
            .await?;
        let mut observations = BTreeMap::new();
        let mut pending = vec![request.anchor.clone()];
        let mut visited = BTreeSet::new();
        let mut ahead: BTreeMap<StepId, (Step, u64)> = BTreeMap::new();
        let mut read_ahead = true;
        let mut steps = Vec::new();
        let mut has_next = false;
        let mut total_bytes = 0u64;
        let mut output_bytes = 0u64;
        let mut matched = 0usize;
        let mut path_reader = request
            .path
            .as_ref()
            .map(|path| super::history_path::PathHistory::new(self, principal, authority, path));
        while let Some(id) = pending.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            if visited.len() > 100_000 {
                return Err(V3StoreError::LimitExceeded {
                    resource: "history traversal",
                    limit: 100_000,
                });
            }
            if !ahead.contains_key(&id) {
                let needed = match &request.path {
                    Some(_) => READ_TOGETHER,
                    None => (offset + usize::from(request.limit) + 1 - matched).min(READ_TOGETHER),
                };
                let mut read = None;
                if read_ahead && needed > 1 {
                    let unread = |id: &StepId| !visited.contains(id) && !ahead.contains_key(id);
                    let held: u64 = ahead.values().map(|(_, bytes)| bytes).sum();
                    let room = AHEAD_BYTES.saturating_sub(held);
                    // A failure further back counts once the page reaches it.
                    read = self
                        .read_ancestry(principal, authority, &id, needed, unread, room)
                        .await
                        .ok();
                    read_ahead = read.is_some();
                }
                if read.is_none() {
                    let room = PAGE_BYTES - total_bytes;
                    read = Some(
                        self.read_ancestry(principal, authority, &id, 1, |_| false, room)
                            .await?,
                    );
                }
                ahead.extend(read.into_iter().flatten());
            }
            let (step, step_bytes) = ahead.remove(&id).ok_or(V3StoreError::NotFound)?;
            total_bytes += step_bytes;
            if total_bytes > PAGE_BYTES {
                return Err(V3StoreError::LimitExceeded {
                    resource: "history bytes",
                    limit: PAGE_BYTES,
                });
            }
            pending.extend(step.parent_step_ids().iter().rev().cloned());
            if !projection.matches(&id, &request.filter)? {
                continue;
            }
            if let Some(reader) = path_reader.as_mut() {
                let changed = reader
                    .changed(&step, ahead.values().map(|(step, _)| step))
                    .await?;
                if total_bytes + reader.byte_count() > PAGE_BYTES {
                    return Err(V3StoreError::LimitExceeded {
                        resource: "history bytes",
                        limit: PAGE_BYTES,
                    });
                }
                if !changed {
                    continue;
                }
            }
            matched += 1;
            if matched <= offset {
                continue;
            }
            if steps.len() == usize::from(request.limit) {
                has_next = true;
                break;
            }
            let step_observations = projection.observations(&id).to_vec();
            let entry_bytes = step_bytes
                + id.as_str().len() as u64
                + 64
                + serde_json::to_vec(&step_observations)
                    .map_err(|_| invalid())?
                    .len() as u64;
            // Reserve envelope/cursor bytes and split only between complete
            // Steps. Cursor offset counts returned matches, never the deferred
            // match, so a byte-limited page cannot skip any observations.
            if output_bytes + entry_bytes > 2 * 1024 * 1024 - 16 * 1024 {
                if !steps.is_empty() {
                    has_next = true;
                    break;
                }
                return Err(V3StoreError::LimitExceeded {
                    resource: "history page bytes",
                    limit: 2 * 1024 * 1024,
                });
            }
            output_bytes += entry_bytes;
            observations.insert(id, step_observations);
            steps.push(step);
        }
        // Revocation cannot race a successful response under the writer lock order.
        let mut tx = self.pool().begin().await?;
        super::transaction_store::lock_identity(&mut tx, principal, &authority.space_id).await?;
        let row = sqlx::query("SELECT current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1 FOR SHARE")
            .bind(authority.space_id.as_str()).fetch_one(&mut *tx).await?;
        if row.get::<String, _>("current_policy_set_id") != authority.policy_set_id.as_str()
            || row.get::<i64, _>("authorization_epoch") != authority.authorization_epoch as i64
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        self.history_allowed(
            principal,
            authority,
            vec![AuthorizationTarget::Space(authority.space_id.clone())],
        )
        .await?;
        tx.commit().await?;
        let next = if has_next {
            Some(
                URL_SAFE_NO_PAD.encode(
                    serde_json::to_vec(&Cursor {
                        version: 2,
                        space: authority.space_id.clone(),
                        principal: principal.principal_id.clone(),
                        epoch: authority.authorization_epoch,
                        anchor: request.anchor.clone(),
                        offset: offset + steps.len(),
                        path: request.path.clone(),
                        filter: request.filter.clone(),
                        observation_snapshot: projection.snapshot().clone(),
                    })
                    .map_err(|_| invalid())?,
                ),
            )
        } else {
            None
        };
        Ok(StepHistoryResponse {
            anchor: request.anchor,
            steps,
            next,
            path: request.path,
            filter: request.filter,
            observation_snapshot: projection.snapshot().clone(),
            observations,
        })
    }

    /// Reads `first` and the nearest of its `unread` ancestors, `limit` Steps
    /// and `room` bytes at most.
    async fn read_ancestry(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        first: &StepId,
        limit: usize,
        unread: impl Fn(&StepId) -> bool,
        mut room: u64,
    ) -> V3StoreResult<Vec<(StepId, (Step, u64))>> {
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "WITH RECURSIVE ancestry(step_id,depth) AS (
                 SELECT $2::TEXT,0
                 UNION
                 SELECT p.parent_step_id,a.depth+1 FROM ancestry a CROSS JOIN LATERAL (
                     SELECT parent_step_id FROM step_parents WHERE step_id=a.step_id
                     ORDER BY ordinal LIMIT 1000
                 ) p
             )
             SELECT a.step_id,(SELECT step_id FROM space_steps
                               WHERE space_id=$1 AND step_id=a.step_id) IS NOT NULL
             FROM (SELECT step_id FROM ancestry LIMIT $3) a",
        )
        .bind(authority.space_id.as_str())
        .bind(first.as_str())
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?;
        let mut ancestry = BTreeMap::new();
        for (id, admitted) in rows {
            let id = StepId::parse(id).map_err(|_| V3StoreError::IdentityMismatch)?;
            if &id == first || unread(&id) {
                ancestry.insert(id, admitted);
            }
        }
        let ids: Vec<_> = ancestry.keys().map(StepId::as_str).collect();
        let objects = history_objects(authority, &ids)?;
        self.history_allowed(principal, authority, objects).await?;
        if ancestry.values().any(|admitted| !admitted) {
            return Err(V3StoreError::NotFound);
        }
        let read: Vec<(Step, u64)> = self
            .read_history(authority, ObjectKind::Step, &ids, &mut room)
            .await?;
        if ancestry.keys().ne(read.iter().map(|(step, _)| step.id())) {
            return Err(V3StoreError::IdentityMismatch);
        }
        Ok(ancestry.into_keys().zip(read).collect())
    }

    /// The canonical objects `ids` of one kind with their lengths, in order,
    /// once `room` holds them all.
    pub(super) async fn read_history<T: serde::de::DeserializeOwned>(
        &self,
        authority: &SpaceAuthority,
        kind: ObjectKind,
        ids: &[&str],
        room: &mut u64,
    ) -> V3StoreResult<Vec<(T, u64)>> {
        let mut found = load_space_descriptors(self.pool(), &authority.space_id, ids).await?;
        let mut descriptors = Vec::with_capacity(ids.len());
        for id in ids {
            let descriptor = found.remove(*id).ok_or(V3StoreError::NotFound)?;
            if descriptor.kind != kind {
                return Err(V3StoreError::IdentityMismatch);
            }
            let left = room.checked_sub(descriptor.canonical_byte_len);
            *room = left.ok_or(V3StoreError::LimitExceeded {
                resource: "history bytes",
                limit: PAGE_BYTES,
            })?;
            descriptors.push(descriptor);
        }
        let mut read = Vec::with_capacity(ids.len());
        for descriptor in descriptors {
            let bytes =
                read_canonical_object(self.cas().as_ref(), &descriptor, 1024 * 1024).await?;
            let object =
                serde_json::from_slice(&bytes).map_err(|_| V3StoreError::IdentityMismatch)?;
            read.push((object, descriptor.canonical_byte_len));
        }
        Ok(read)
    }

    pub(super) async fn history_allowed(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        targets: Vec<AuthorizationTarget>,
    ) -> V3StoreResult<()> {
        let check = authority.check(principal, V3Action::FetchObject);
        let checks: Vec<_> = targets.into_iter().map(|target| check.at(target)).collect();
        let decisions = self.authorizer().authorize_all(&checks).await?;
        decisions.into_iter().try_for_each(require_allowed)
    }
}
