//! Immutable-root DAG pages. Cursor state never grants access to an object.
use super::history_path::PathHistory;
use super::observations::PublishedObservationIndex;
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
/// Steps a page may walk through.
const MAX_VISITED: usize = 100_000;
const RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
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

fn too_large(resource: &'static str, limit: u64) -> V3StoreError {
    V3StoreError::LimitExceeded { resource, limit }
}

/// Where a page starts, and the observations that its first page pinned.
fn page_start(
    principal: &PrincipalContext,
    authority: &SpaceAuthority,
    request: &StepHistoryRequest,
) -> V3StoreResult<(usize, Option<PublishedObservationSnapshot>)> {
    let Some(encoded) = &request.cursor else {
        return Ok((0, None));
    };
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
        || cursor.offset > MAX_VISITED
    {
        return Err(invalid());
    }
    if cursor.epoch != authority.authorization_epoch {
        return Err(V3StoreError::AuthorizationEpochChanged);
    }
    Ok((cursor.offset, Some(cursor.observation_snapshot)))
}

/// Visits a Step and all its ancestors once, parents in canonical order.
struct Walk<'a> {
    repository: &'a PgV3Repository,
    principal: &'a PrincipalContext,
    authority: &'a SpaceAuthority,
    pending: Vec<StepId>,
    visited: BTreeSet<StepId>,
    ahead: BTreeMap<StepId, (Step, u64)>,
    read_ahead: bool,
    total_bytes: u64,
}

impl Walk<'_> {
    /// The next Step and its length. `needed` more Steps may be asked for.
    async fn next(&mut self, needed: usize) -> V3StoreResult<Option<(Step, u64)>> {
        let id = loop {
            match self.pending.pop() {
                None => return Ok(None),
                Some(id) if self.visited.insert(id.clone()) => break id,
                Some(_) => {}
            }
        };
        if self.visited.len() > MAX_VISITED {
            return Err(too_large("history traversal", MAX_VISITED as u64));
        }
        if !self.ahead.contains_key(&id) {
            self.read(&id, needed.min(READ_TOGETHER)).await?;
        }
        let (step, bytes) = self.ahead.remove(&id).ok_or(V3StoreError::NotFound)?;
        self.total_bytes += bytes;
        if self.total_bytes > PAGE_BYTES {
            return Err(too_large("history bytes", PAGE_BYTES));
        }
        self.pending
            .extend(step.parent_step_ids().iter().rev().cloned());
        Ok(Some((step, bytes)))
    }

    async fn read(&mut self, id: &StepId, needed: usize) -> V3StoreResult<()> {
        let (principal, authority) = (self.principal, self.authority);
        if self.read_ahead && needed > 1 {
            let unread = |id: &StepId| !self.visited.contains(id) && !self.ahead.contains_key(id);
            let held: u64 = self.ahead.values().map(|(_, bytes)| bytes).sum();
            let room = AHEAD_BYTES.saturating_sub(held);
            // A failure further back counts once the page reaches it.
            let read = self
                .repository
                .read_ancestry(principal, authority, id, needed, unread, room)
                .await;
            if let Ok(read) = read {
                self.ahead.extend(read);
                return Ok(());
            }
            self.read_ahead = false;
        }
        let room = PAGE_BYTES - self.total_bytes;
        let read = self
            .repository
            .read_ancestry(principal, authority, id, 1, |_| false, room)
            .await?;
        self.ahead.extend(read);
        Ok(())
    }
}

#[derive(Default)]
struct Page {
    steps: Vec<Step>,
    observations: BTreeMap<StepId, Vec<PublishedStepObservation>>,
    bytes: u64,
    has_next: bool,
}

impl Page {
    /// False when the page is full. It is split between complete Steps only,
    /// and room is reserved for its envelope and its cursor.
    fn push(
        &mut self,
        step: Step,
        step_bytes: u64,
        observations: Vec<PublishedStepObservation>,
    ) -> V3StoreResult<bool> {
        let observation_bytes = serde_json::to_vec(&observations).map_err(|_| invalid())?;
        let bytes =
            step_bytes + step.id().as_str().len() as u64 + 64 + observation_bytes.len() as u64;
        if self.bytes + bytes > RESPONSE_BYTES - 16 * 1024 {
            if self.steps.is_empty() {
                return Err(too_large("history page bytes", RESPONSE_BYTES));
            }
            return Ok(false);
        }
        self.bytes += bytes;
        self.observations.insert(step.id().clone(), observations);
        self.steps.push(step);
        Ok(true)
    }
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
        let path = request.path.as_ref();
        if !(1..=100).contains(&request.limit) || path.is_some_and(|path| path.as_str().len() > 256)
        {
            return Err(invalid());
        }
        request.filter.validate()?;
        let whole_space = AuthorizationTarget::Space(authority.space_id.clone());
        self.history_allowed(principal, authority, vec![whole_space.clone()])
            .await?;
        if let Some(path) = path {
            let target = AuthorizationTarget::Path {
                space_id: authority.space_id.clone(),
                repo_path: path.clone(),
            };
            self.history_allowed(principal, authority, vec![target])
                .await?;
        }
        let (offset, pinned) = page_start(principal, authority, &request)?;
        let projection = self
            .published_observations(principal, authority, pinned.as_ref())
            .await?;
        let page = self
            .history_page(principal, authority, &request, offset, &projection)
            .await?;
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
        self.history_allowed(principal, authority, vec![whole_space])
            .await?;
        tx.commit().await?;
        let next = if page.has_next {
            let cursor = Cursor {
                version: 2,
                space: authority.space_id.clone(),
                principal: principal.principal_id.clone(),
                epoch: authority.authorization_epoch,
                anchor: request.anchor.clone(),
                offset: offset + page.steps.len(),
                path: request.path.clone(),
                filter: request.filter.clone(),
                observation_snapshot: projection.snapshot().clone(),
            };
            let cursor = serde_json::to_vec(&cursor).map_err(|_| invalid())?;
            Some(URL_SAFE_NO_PAD.encode(cursor))
        } else {
            None
        };
        Ok(StepHistoryResponse {
            anchor: request.anchor,
            steps: page.steps,
            next,
            path: request.path,
            filter: request.filter,
            observation_snapshot: projection.snapshot().clone(),
            observations: page.observations,
        })
    }

    async fn history_page(
        &self,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        request: &StepHistoryRequest,
        offset: usize,
        projection: &PublishedObservationIndex,
    ) -> V3StoreResult<Page> {
        let limit = usize::from(request.limit);
        let mut walk = Walk {
            repository: self,
            principal,
            authority,
            pending: vec![request.anchor.clone()],
            visited: BTreeSet::new(),
            ahead: BTreeMap::new(),
            read_ahead: true,
            total_bytes: 0,
        };
        let mut path_history =
            (request.path.as_ref()).map(|path| PathHistory::new(self, principal, authority, path));
        let mut page = Page::default();
        let mut matched = 0;
        loop {
            // Any number of Steps may leave a path as it is.
            let needed = match path_history {
                Some(_) => READ_TOGETHER,
                None => offset + limit + 1 - matched,
            };
            let Some((step, step_bytes)) = walk.next(needed).await? else {
                break;
            };
            if !projection.matches(step.id(), &request.filter)? {
                continue;
            }
            if let Some(history) = path_history.as_mut() {
                let ahead = walk.ahead.values().map(|(step, _)| step);
                let changed = history.changed(&step, ahead).await?;
                if walk.total_bytes + history.byte_count() > PAGE_BYTES {
                    return Err(too_large("history bytes", PAGE_BYTES));
                }
                if !changed {
                    continue;
                }
            }
            matched += 1;
            if matched <= offset {
                continue;
            }
            let observations = projection.observations(step.id()).to_vec();
            if page.steps.len() == limit || !page.push(step, step_bytes, observations)? {
                page.has_next = true;
                break;
            }
        }
        Ok(page)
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
