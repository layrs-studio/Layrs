//! Space-scoped append-only event paging.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use layrs_core::scm::{ObjectId, SpaceId};
use layrs_sync::v3::{
    ActorKind, Cursor, EventPageResponseType, PrincipalId, SpaceEvent, SpaceEventPage,
    SyncV3Protocol,
};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use sqlx::{Row, postgres::PgRow};

use super::{
    AuthorizationCheck, AuthorizationDecision, AuthorizationTarget, PgV3Repository,
    PrincipalContext, V3Action, V3StoreError, V3StoreResult, require_allowed,
};

type HmacSha256 = Hmac<Sha256>;

pub trait BootstrapCursorIssuer: Clone + Send + Sync + 'static {
    fn issue_bootstrap_cursor(
        &self,
        space_id: &SpaceId,
        principal_id: &PrincipalId,
        authorization_epoch: u64,
        sequence: u64,
    ) -> V3StoreResult<Cursor>;
}

#[derive(Debug, Clone)]
pub struct EventCursorCodec {
    signing_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EventCursorClaims {
    version: u8,
    space_id: SpaceId,
    principal_id: PrincipalId,
    authorization_epoch: u64,
    sequence: u64,
}

impl EventCursorCodec {
    pub fn new(signing_key: impl AsRef<[u8]>) -> V3StoreResult<Self> {
        if signing_key.as_ref().len() < 32 {
            return Err(V3StoreError::InvalidCursor);
        }
        Ok(Self {
            signing_key: blake3::derive_key("layrs.sync.v3/event-cursor-key", signing_key.as_ref()),
        })
    }

    pub fn issue(
        &self,
        space_id: &SpaceId,
        principal_id: &PrincipalId,
        authorization_epoch: u64,
        sequence: u64,
    ) -> V3StoreResult<Cursor> {
        let body = serde_jcs::to_vec(&EventCursorClaims {
            version: 1,
            space_id: space_id.clone(),
            principal_id: principal_id.clone(),
            authorization_epoch,
            sequence,
        })
        .map_err(|error| V3StoreError::Backend(error.to_string()))?;
        let mut mac = HmacSha256::new_from_slice(&self.signing_key)
            .map_err(|_| V3StoreError::InvalidCursor)?;
        mac.update(&body);
        let signature = mac.finalize().into_bytes();
        Cursor::parse(format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(body),
            URL_SAFE_NO_PAD.encode(signature)
        ))
        .map_err(|_| V3StoreError::InvalidCursor)
    }

    pub(crate) fn verify(
        &self,
        cursor: &Cursor,
        space_id: &SpaceId,
        principal_id: &PrincipalId,
        current_authorization_epoch: u64,
    ) -> V3StoreResult<u64> {
        let (body, signature) = cursor
            .as_str()
            .split_once('.')
            .ok_or(V3StoreError::InvalidCursor)?;
        let body = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| V3StoreError::InvalidCursor)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature)
            .map_err(|_| V3StoreError::InvalidCursor)?;
        let mut mac = HmacSha256::new_from_slice(&self.signing_key)
            .map_err(|_| V3StoreError::InvalidCursor)?;
        mac.update(&body);
        mac.verify_slice(&signature)
            .map_err(|_| V3StoreError::InvalidCursor)?;
        let claims: EventCursorClaims =
            serde_json::from_slice(&body).map_err(|_| V3StoreError::InvalidCursor)?;
        if claims.version != 1
            || claims.space_id != *space_id
            || claims.principal_id != *principal_id
        {
            return Err(V3StoreError::InvalidCursor);
        }
        if claims.authorization_epoch != current_authorization_epoch {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        Ok(claims.sequence)
    }
}

impl BootstrapCursorIssuer for EventCursorCodec {
    fn issue_bootstrap_cursor(
        &self,
        space_id: &SpaceId,
        principal_id: &PrincipalId,
        authorization_epoch: u64,
        sequence: u64,
    ) -> V3StoreResult<Cursor> {
        self.issue(space_id, principal_id, authorization_epoch, sequence)
    }
}

#[derive(Clone)]
pub struct PgEventStore {
    repository: PgV3Repository,
    cursors: EventCursorCodec,
    max_scan_per_page: usize,
}

impl PgEventStore {
    pub fn new(repository: PgV3Repository, cursors: EventCursorCodec) -> Self {
        Self {
            repository,
            cursors,
            max_scan_per_page: 40_000,
        }
    }

    pub async fn page(
        &self,
        principal: &PrincipalContext,
        space_id: &SpaceId,
        cursor: &Cursor,
        max_events: u16,
    ) -> V3StoreResult<SpaceEventPage> {
        if max_events == 0 || max_events > 10_000 {
            return Err(V3StoreError::LimitExceeded {
                resource: "event page",
                limit: 10_000,
            });
        }
        let authority = load_event_authority(self.repository.pool(), space_id).await?;
        let start = self.cursors.verify(
            cursor,
            space_id,
            &principal.principal_id,
            authority.authorization_epoch,
        )?;
        if start > authority.watermark_sequence {
            return Err(V3StoreError::InvalidCursor);
        }
        let read_space = AuthorizationTarget::Space(space_id.clone());
        require_allowed(self.authorize(principal, &authority, read_space).await?)?;

        let max_events = usize::from(max_events);
        let mut visible = Vec::with_capacity(max_events);
        let mut scanned = start;
        let mut remaining_scan = self.max_scan_per_page;
        while visible.len() < max_events
            && scanned < authority.watermark_sequence
            && remaining_scan > 0
        {
            let batch = remaining_scan.min(max_events.saturating_mul(4).max(64));
            let rows = self
                .stored(space_id, scanned, authority.watermark_sequence, batch)
                .await?;
            remaining_scan -= rows.len();
            for row in rows {
                let event = verified(&row, scanned + 1)?;
                scanned = event.sequence();
                let read_event = AuthorizationTarget::Event {
                    space_id: space_id.clone(),
                    event_kind: event.kind().to_owned(),
                };
                let decision = self.authorize(principal, &authority, read_event).await?;
                if decision.allowed {
                    visible.push(event);
                    if visible.len() == max_events {
                        break;
                    }
                }
            }
        }

        let final_authority = load_event_authority(self.repository.pool(), space_id).await?;
        if final_authority.authorization_epoch != authority.authorization_epoch
            || final_authority.policy_set_id != authority.policy_set_id
        {
            return Err(V3StoreError::AuthorizationEpochChanged);
        }
        let has_more = scanned < final_authority.watermark_sequence;
        let next_cursor = self.cursors.issue(
            space_id,
            &principal.principal_id,
            authority.authorization_epoch,
            scanned,
        )?;
        Ok(SpaceEventPage {
            protocol: SyncV3Protocol::V3,
            message_type: EventPageResponseType::Response,
            principal_id: principal.principal_id.clone(),
            authorization_epoch: authority.authorization_epoch,
            current_policy_set_id: authority.policy_set_id,
            space_id: space_id.clone(),
            events: visible,
            scanned_through_sequence: scanned,
            next_cursor,
            has_more,
        })
    }

    async fn authorize(
        &self,
        principal: &PrincipalContext,
        authority: &EventAuthority,
        target: AuthorizationTarget,
    ) -> V3StoreResult<AuthorizationDecision> {
        let check = AuthorizationCheck {
            principal: principal.clone(),
            action: V3Action::ReadEvents,
            target,
            policy_set_id: authority.policy_set_id.clone(),
            authorization_epoch: authority.authorization_epoch,
        };
        self.repository.authorizer().authorize(&check).await
    }

    /// The events after `scanned`, never none: sequences have no gap up to the
    /// watermark.
    async fn stored(
        &self,
        space_id: &SpaceId,
        scanned: u64,
        watermark: u64,
        batch: usize,
    ) -> V3StoreResult<Vec<PgRow>> {
        let bound = |value: u64| i64::try_from(value).map_err(|_| V3StoreError::InvalidCursor);
        let rows = sqlx::query(
            r#"
            SELECT sequence, event_kind, actor_kind, actor_id, device_id,
                   payload_canonical_jcs
            FROM space_events
            WHERE space_id=$1 AND sequence>$2 AND sequence<=$3
            ORDER BY sequence
            LIMIT $4
            "#,
        )
        .bind(space_id.as_str())
        .bind(bound(scanned)?)
        .bind(bound(watermark)?)
        .bind(bound(batch as u64)?)
        .fetch_all(self.repository.pool())
        .await?;
        if rows.is_empty() {
            return Err(corrupt("event sequence gap before watermark"));
        }
        Ok(rows)
    }
}

fn corrupt(message: impl Into<String>) -> V3StoreError {
    V3StoreError::CorruptObject(message.into())
}

/// The event stored in a row, which says the same as its columns.
fn verified(row: &PgRow, sequence: u64) -> V3StoreResult<SpaceEvent> {
    if u64::try_from(row.get::<i64, _>("sequence")) != Ok(sequence) {
        return Err(corrupt("non-contiguous event sequence"));
    }
    let stored: &str = row.get("payload_canonical_jcs");
    let event: SpaceEvent = serde_json::from_str(stored)
        .map_err(|error| corrupt(format!("invalid stored SpaceEvent: {error}")))?;
    if event.sequence() != sequence || event.kind() != row.get::<&str, _>("event_kind") {
        return Err(corrupt("stored SpaceEvent metadata mismatch"));
    }
    let actor = event.actor();
    if actor_kind(actor.kind) != row.get::<&str, _>("actor_kind")
        || actor.actor_id.as_str() != row.get::<&str, _>("actor_id")
        || actor.device_id.as_ref().map(|id| id.as_str()) != row.get("device_id")
    {
        return Err(corrupt("stored SpaceEvent actor mismatch"));
    }
    let canonical =
        serde_jcs::to_string(&event).map_err(|error| V3StoreError::Backend(error.to_string()))?;
    if canonical != stored {
        return Err(corrupt("stored SpaceEvent is not canonical JCS"));
    }
    Ok(event)
}

#[derive(Debug)]
struct EventAuthority {
    policy_set_id: ObjectId,
    authorization_epoch: u64,
    watermark_sequence: u64,
}

async fn load_event_authority(
    pool: &sqlx::PgPool,
    space_id: &SpaceId,
) -> V3StoreResult<EventAuthority> {
    let row = sqlx::query(
        r#"
        SELECT current_policy_set_id, authorization_epoch,
               next_event_sequence - 1 AS watermark
        FROM spaces
        WHERE space_id=$1 AND lifecycle_state='ready'
        "#,
    )
    .bind(space_id.as_str())
    .fetch_optional(pool)
    .await?
    .ok_or(V3StoreError::InvalidCapability)?;
    Ok(EventAuthority {
        policy_set_id: ObjectId::parse(row.get::<String, _>("current_policy_set_id"))
            .map_err(|_| corrupt("invalid PolicySet ID"))?,
        authorization_epoch: u64::try_from(row.get::<i64, _>("authorization_epoch"))
            .map_err(|_| corrupt("invalid epoch"))?,
        watermark_sequence: u64::try_from(row.get::<i64, _>("watermark"))
            .map_err(|_| corrupt("invalid watermark"))?,
    })
}

fn actor_kind(kind: ActorKind) -> &'static str {
    match kind {
        ActorKind::Account => "account",
        ActorKind::Device => "device",
        ActorKind::Automation => "automation",
        ActorKind::Server => "server",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_is_bound_to_principal_space_epoch_and_sequence() {
        let codec = EventCursorCodec::new([7_u8; 32]).unwrap();
        let space = SpaceId::parse("space:a").unwrap();
        let principal = PrincipalId::parse("principal:a").unwrap();
        let cursor = codec.issue(&space, &principal, 9, 42).unwrap();
        assert_eq!(codec.verify(&cursor, &space, &principal, 9).unwrap(), 42);
        assert!(matches!(
            codec.verify(&cursor, &space, &principal, 10),
            Err(V3StoreError::AuthorizationEpochChanged)
        ));
        assert!(matches!(
            codec.verify(
                &cursor,
                &space,
                &PrincipalId::parse("principal:b").unwrap(),
                9
            ),
            Err(V3StoreError::InvalidCursor)
        ));
    }
}
