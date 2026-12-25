use super::types::invalid;
use super::*;
use layrs_sync::v3::*;
mod policy;
mod read;
mod types;
pub use types::{ArchiveTeamRequest, TeamHistoryQuery, TeamRecord, TeamRequest, TeamRole};
use types::{response, team_id};

impl PgCollaborationStore {
    pub(super) async fn require_shared_team_context(&self, space: &SpaceId) -> V3StoreResult<()> {
        let kind: String = sqlx::query_scalar("SELECT COALESCE(c.kind,'organisation') FROM spaces s JOIN workspaces w USING(workspace_id) LEFT JOIN layrs_collaboration.workspace_contexts c USING(workspace_id) WHERE s.space_id=$1")
            .bind(space.as_str()).fetch_one(self.repository.pool()).await?;
        if kind == "personal" {
            return Err(V3StoreError::InvalidCapability);
        }
        Ok(())
    }
    pub async fn change_team(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
        existing: Option<&str>,
        mut request: TeamRequest,
    ) -> V3StoreResult<serde_json::Value> {
        request.normalize()?;
        if existing.is_none() && request.expected_version != 0 {
            return Err(invalid("team_version_conflict"));
        }
        if existing.is_some() && request.expected_version == 0 {
            return Err(invalid("team_version_conflict"));
        }
        let id = existing
            .map(str::to_owned)
            .unwrap_or_else(|| key_id("team", principal, space, &request.idempotency_key));
        team_id(&id)?;
        self.mutate_team(
            principal,
            space,
            &id,
            digest(&(existing, &request))?,
            TeamChange::Set(request),
        )
        .await
    }
    pub async fn archive_team(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
        id: &str,
        request: ArchiveTeamRequest,
    ) -> V3StoreResult<serde_json::Value> {
        team_id(id)?;
        super::types::validate_key(&request.idempotency_key)?;
        if request.reason.trim().is_empty()
            || request.reason.len() > 4096
            || !(1..1000).contains(&request.expected_version)
        {
            return Err(invalid("invalid_team_archive"));
        }
        self.mutate_team(
            principal,
            space,
            id,
            digest(&(id, &request))?,
            TeamChange::Archive(request),
        )
        .await
    }
    async fn mutate_team(
        &self,
        principal: &PrincipalContext,
        space: &SpaceId,
        id: &str,
        request_digest: String,
        change: TeamChange,
    ) -> V3StoreResult<serde_json::Value> {
        let authority = self
            .authority(principal, space, V3Action::AdministerPolicy)
            .await?;
        self.require_shared_team_context(space).await?;
        let _budget_writer = self.repository.cas_budget_writer().await;
        let mut tx = self.repository.pool().begin().await?;
        self.repository.lock_cas_budget(&mut tx).await?;
        if let TeamChange::Set(request) = &change {
            lock_members(&mut tx, principal, space, &request.member_principal_ids).await?;
        }
        super::super::transaction_store::lock_identity(&mut tx, principal, space).await?;
        lock_administered_space(&mut tx, principal, &authority).await?;
        let mutation = key_id("team-mutation", principal, space, change.key());
        if let Some(response) = replayed(&mut tx, space, &mutation, &request_digest).await? {
            return Ok(response);
        }
        let previous = lock_team(&mut tx, space, id).await?;
        change.check_version(previous.as_ref().map(|(record, _)| record))?;
        if previous.is_none() {
            check_team_count(&mut tx, space).await?;
        }
        let record = self
            .next_version(&mut tx, principal, &authority, id, previous, change)
            .await?;
        if jcs(&record)?.len() > 32768 {
            return Err(invalid("team_event_too_large"));
        }
        let evidence = self.evidence(&record).await?;
        let named = [&record.previous_policy_set_id, &record.policy_set_id]
            .into_iter()
            .chain(&record.previous_event_object_id)
            .chain(&record.policy_product_object_id)
            .map(ObjectId::as_str);
        self.install_naming(&mut tx, space, &evidence, named)
            .await?;
        let event = &evidence.descriptor.object_id;
        insert_version(&mut tx, &record, event, &mutation, &request_digest).await?;
        self.notify(&mut tx, principal, space, "team.changed", id, event)
            .await?;
        tx.commit().await?;
        Ok(response(&record, event))
    }

    /// The next version of a team, its policy installed.
    async fn next_version(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        principal: &PrincipalContext,
        authority: &SpaceAuthority,
        id: &str,
        previous: Option<(TeamRecord, ObjectId)>,
        change: TeamChange,
    ) -> V3StoreResult<TeamRecord> {
        let updated_at = now()?;
        let (old, previous_event_object_id) = previous.unzip();
        let version = old.as_ref().map_or(0, |old| old.version) + 1;
        let created_at = old.as_ref().map(|old| old.created_at.clone());
        let (name, role, members, state, reason) = match change {
            TeamChange::Set(set) => (set.name, set.role, set.member_principal_ids, "active", None),
            TeamChange::Archive(archive) => {
                let old = old.ok_or(V3StoreError::NotFound)?;
                (old.name, old.role, vec![], "archived", Some(archive.reason))
            }
        };
        let (policy_set_id, policy_product_object_id) = self
            .install_team_policy(tx, authority, id, role, &members)
            .await?;
        Ok(TeamRecord {
            schema_version: "layrs.space-team.v1".into(),
            team_id: id.into(),
            space_id: authority.space_id.clone(),
            version,
            name,
            role,
            member_principal_ids: members,
            state: state.into(),
            previous_event_object_id,
            policy_product_object_id,
            previous_policy_set_id: authority.policy_set_id.clone(),
            policy_set_id,
            authorization_epoch: authority.authorization_epoch + 1,
            changed_by: principal.principal_id.clone(),
            created_at: created_at.unwrap_or_else(|| updated_at.clone()),
            updated_at,
            reason,
        })
    }
}

enum TeamChange {
    Set(TeamRequest),
    Archive(ArchiveTeamRequest),
}

impl TeamChange {
    fn key(&self) -> &str {
        match self {
            Self::Set(request) => &request.idempotency_key,
            Self::Archive(request) => &request.idempotency_key,
        }
    }

    fn check_version(&self, current: Option<&TeamRecord>) -> V3StoreResult<()> {
        let expected = match self {
            Self::Set(request) => request.expected_version,
            Self::Archive(request) => request.expected_version,
        };
        if current.map_or(0, |team| team.version) != expected
            || current.is_some_and(|team| team.state != "active")
        {
            return Err(invalid("team_version_conflict"));
        }
        Ok(())
    }
}

/// A team never adds a member to the Workspace nor brings one back. Identities
/// are locked before the Space, as Gates and transactions do.
async fn lock_members(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    space: &SpaceId,
    members: &[PrincipalId],
) -> V3StoreResult<()> {
    let ids: Vec<_> = members.iter().map(PrincipalId::as_str).collect();
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT p.status,m.state,p.principal_kind FROM principals p JOIN workspace_memberships m USING(principal_id) JOIN spaces s ON s.workspace_id=m.workspace_id WHERE s.space_id=$1 AND p.deployment_id=$2 AND p.principal_id=ANY($3) ORDER BY p.principal_id FOR SHARE OF p,m")
        .bind(space.as_str()).bind(&principal.deployment_id).bind(ids).fetch_all(&mut **tx).await?;
    let active = |(status, state, kind): &(String, String, String)| {
        status == "active"
            && state == "active"
            && matches!(kind.as_str(), "account" | "bootstrap_admin")
    };
    if rows.len() != members.len() || !rows.iter().all(active) {
        return Err(invalid("team_member_not_active_human_workspace_member"));
    }
    Ok(())
}

async fn lock_administered_space(
    tx: &mut Transaction<'_, Postgres>,
    principal: &PrincipalContext,
    authority: &SpaceAuthority,
) -> V3StoreResult<()> {
    let current = sqlx::query("SELECT s.current_policy_set_id,s.authorization_epoch,s.created_by_principal_id,m.role FROM spaces s JOIN workspace_memberships m ON m.workspace_id=s.workspace_id AND m.principal_id=$2 WHERE s.space_id=$1 FOR UPDATE OF s")
        .bind(authority.space_id.as_str()).bind(principal.principal_id.as_str()).fetch_one(&mut **tx).await?;
    if !super::super::space_access::administers_workspace(current.get("role"))
        && current.get::<&str, _>("created_by_principal_id") != principal.principal_id.as_str()
    {
        return Err(V3StoreError::InvalidCapability);
    }
    if current.get::<&str, _>("current_policy_set_id") != authority.policy_set_id.as_str()
        || current.get::<i64, _>("authorization_epoch") != authority.authorization_epoch as i64
    {
        return Err(V3StoreError::AuthorizationEpochChanged);
    }
    Ok(())
}

/// The answer already given to this change.
async fn replayed(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    mutation: &str,
    request_digest: &str,
) -> V3StoreResult<Option<serde_json::Value>> {
    let version = sqlx::query("SELECT request_digest,evidence_object_id,canonical_document_jcs FROM layrs_collaboration.team_versions WHERE mutation_id=$1 AND space_id=$2")
        .bind(mutation).bind(space.as_str()).fetch_optional(&mut **tx).await?;
    let Some(version) = version else {
        return Ok(None);
    };
    if version.get::<&str, _>("request_digest") != request_digest {
        return Err(invalid("idempotency_digest_mismatch"));
    }
    let (record, event) = recorded(&version)?;
    Ok(Some(response(&record, &event)))
}

/// The present version of a team and its event.
async fn lock_team(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
    id: &str,
) -> V3StoreResult<Option<(TeamRecord, ObjectId)>> {
    let version = sqlx::query("SELECT v.evidence_object_id,v.canonical_document_jcs FROM layrs_collaboration.space_teams t JOIN layrs_collaboration.team_versions v ON v.team_id=t.team_id AND v.version=t.current_version WHERE t.team_id=$1 AND t.space_id=$2 FOR UPDATE OF t")
        .bind(id).bind(space.as_str()).fetch_optional(&mut **tx).await?;
    version.as_ref().map(recorded).transpose()
}

fn recorded(version: &PgRow) -> V3StoreResult<(TeamRecord, ObjectId)> {
    let record = serde_json::from_str(version.get("canonical_document_jcs")).map_err(bad)?;
    Ok((record, parse(version.get("evidence_object_id"))?))
}

async fn check_team_count(
    tx: &mut Transaction<'_, Postgres>,
    space: &SpaceId,
) -> V3StoreResult<()> {
    let count = "SELECT count(*) FROM layrs_collaboration.space_teams WHERE space_id=$1";
    let count = sqlx::query_scalar::<_, i64>(count).bind(space.as_str());
    if count.fetch_one(&mut **tx).await? >= 32 {
        return Err(invalid("space_team_limit"));
    }
    Ok(())
}

async fn insert_version(
    tx: &mut Transaction<'_, Postgres>,
    record: &TeamRecord,
    event: &ObjectId,
    mutation: &str,
    request_digest: &str,
) -> V3StoreResult<()> {
    let (team, space) = (record.team_id.as_str(), record.space_id.as_str());
    let version = record.version as i32;
    sqlx::query("INSERT INTO layrs_collaboration.space_teams(team_id,space_id,current_version) VALUES($1,$2,$3) ON CONFLICT(team_id) DO UPDATE SET current_version=EXCLUDED.current_version")
        .bind(team).bind(space).bind(version).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO layrs_collaboration.team_versions(team_id,space_id,version,mutation_id,actor_principal_id,request_digest,evidence_object_id,canonical_document_jcs) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(team).bind(space).bind(version).bind(mutation).bind(record.changed_by.as_str()).bind(request_digest).bind(event.as_str()).bind(jcs(record)?).execute(&mut **tx).await?;
    sqlx::query("DELETE FROM layrs_collaboration.team_members WHERE team_id=$1")
        .bind(team)
        .execute(&mut **tx)
        .await?;
    let members: Vec<_> = record
        .member_principal_ids
        .iter()
        .map(PrincipalId::as_str)
        .collect();
    sqlx::query("INSERT INTO layrs_collaboration.team_members(team_id,space_id,principal_id) SELECT $1,$2,UNNEST($3::TEXT[])")
        .bind(team).bind(space).bind(members).execute(&mut **tx).await?;
    Ok(())
}
