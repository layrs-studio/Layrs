//! Real PostgreSQL tests of shared directory teams and project-specific grants.
#[path = "support/installation.rs"]
mod installation;
use axum::http::StatusCode;
use installation::{Account, Installation, api::Api};
use layrs_store_server::v3::*;
use serde_json::{Value, json};

async fn visible_spaces(api: &Api) -> Vec<String> {
    api.get("/v3/spaces").await.ok()["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["spaceId"].as_str().unwrap().to_owned())
        .collect()
}

async fn team_authority_snapshot(pool: &sqlx::PgPool) -> Value {
    sqlx::query_scalar("SELECT jsonb_build_object('spaces',(SELECT jsonb_agg(to_jsonb(s) ORDER BY space_id) FROM spaces s),'directory',(SELECT jsonb_agg(to_jsonb(t) ORDER BY team_id,version) FROM layrs_collaboration.organisation_team_versions t),'assignments',(SELECT jsonb_agg(to_jsonb(a) ORDER BY team_id,space_id,version) FROM layrs_collaboration.organisation_team_assignment_versions a),'currentTeams',(SELECT jsonb_agg(to_jsonb(t) ORDER BY team_id) FROM layrs_collaboration.organisation_teams t),'members',(SELECT jsonb_agg(to_jsonb(m) ORDER BY team_id,principal_id) FROM layrs_collaboration.organisation_team_members m),'currentAssignments',(SELECT jsonb_agg(to_jsonb(a) ORDER BY team_id,space_id) FROM layrs_collaboration.organisation_team_assignments a),'roots',(SELECT jsonb_agg(to_jsonb(h) ORDER BY space_id,authorization_epoch) FROM policy_root_history h),'policies',(SELECT count(*) FROM policy_sets))")
        .fetch_one(pool).await.unwrap()
}

/// Inject a prior valid policy root on the last project to exercise rollback
/// after earlier project policies have already been prepared. This is a fault
/// injection into authority state, not evidence of the custom-policy UI flow.
async fn linked_policy_failure_is_atomic(
    alice: &Api,
    pool: &sqlx::PgPool,
    path: &str,
    team: &str,
    later_space: &str,
) {
    let current: String =
        sqlx::query_scalar("SELECT current_policy_set_id FROM spaces WHERE space_id=$1")
            .bind(later_space)
            .fetch_one(pool)
            .await
            .unwrap();
    let original: String = sqlx::query_scalar("SELECT policy_set_id FROM policy_root_history WHERE space_id=$1 ORDER BY authorization_epoch LIMIT 1").bind(later_space).fetch_one(pool).await.unwrap();
    assert_ne!(current, original);
    sqlx::query("UPDATE spaces SET current_policy_set_id=$2 WHERE space_id=$1")
        .bind(later_space)
        .bind(&original)
        .execute(pool)
        .await
        .unwrap();
    let before = team_authority_snapshot(pool).await;
    for (method, suffix, request) in [
        (
            "PUT",
            "",
            json!({"idempotencyKey":"orgteam-atomic-update-0001","expectedVersion":1,"name":"Engineering","memberPrincipalIds":[]}),
        ),
        (
            "POST",
            "/archive",
            json!({"idempotencyKey":"orgteam-atomic-archive-0001","expectedVersion":1,"reason":"Atomic rollback test"}),
        ),
    ] {
        alice
            .send(method, &format!("{path}/{team}{suffix}"), request)
            .await
            .expect(StatusCode::CONFLICT);
        assert_eq!(before, team_authority_snapshot(pool).await);
    }
    sqlx::query("UPDATE spaces SET current_policy_set_id=$2 WHERE space_id=$1")
        .bind(later_space)
        .bind(current)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires explicit isolated LAYRS_TEST_DATABASE_URL"]
async fn directory_membership_updates_all_assigned_projects_without_changing_legacy_teams() {
    let multiple = [("LAYRS_MULTI_ORGANISATION_ENABLED", "true")];
    let server = Installation::new("orgteams", &multiple).await;
    let (pool, maintenance) = (&server.pool, &server.maintenance);
    let repository = server.repository().await;
    let alice = Account::new(&server.router(&repository), server.bootstrap().await);
    let bob = server.account(&alice, "Bob").await;
    let alice_ctx = server.principal(&alice.principal_id).await;
    let provision = |context: &str, slug: &str| {
        let request = ProvisionSpaceRequest {
            context_id: Some(context.into()),
            workspace_slug: "ignored".into(),
            space_slug: slug.into(),
            name: slug.into(),
            initial_layer: None,
        };
        let (repository, principal) = (&repository, &alice_ctx);
        async move {
            repository
                .provision_space(principal, &request)
                .await
                .unwrap()
                .space_id
        }
    };
    let company = repository
        .project_contexts(&alice_ctx)
        .await
        .unwrap()
        .default_context_id;
    let p1 = provision(&company, "first").await;
    let p2 = provision(&company, "second").await;
    let organisation = repository
        .create_organisation(
            &alice_ctx,
            &CreateOrganisationRequest {
                slug: "other".into(),
                name: "Other".into(),
            },
        )
        .await
        .unwrap();
    let p3 = provision(&organisation.id, "third").await;
    // Bob is a company member but no project is visible before an explicit assignment.
    bob.get("/v3/contexts").await.ok();
    assert!(visible_spaces(&bob).await.is_empty());
    let legacy = alice.post(&format!("/v3/spaces/{p1}/teams"), json!({"idempotencyKey":"legacy-organisation-preservation-0001","expectedVersion":0,"name":"Legacy","role":"auditor","memberPrincipalIds":[]})).await.ok();
    let legacy_id = legacy["team"]["teamId"].clone();
    let path = format!("/v3/spaces/{p1}/organisation-teams");
    let created = alice.post(&path, json!({"idempotencyKey":"orgteam-create-0001","expectedVersion":0,"name":"Engineering","memberPrincipalIds":[bob.principal_id]})).await.ok();
    let team = created["team"]["teamId"].as_str().unwrap();
    assert!(team.starts_with("org-team:"));
    let assign = |space: &str| format!("/v3/spaces/{space}/organisation-teams/{team}/assignment");
    let first = json!({"idempotencyKey":"orgteam-assignment-first-0001","expectedVersion":0,"role":"member"});
    let result = alice.put(&assign(p1.as_str()), first.clone()).await.ok();
    assert_eq!(result["version"], 1);
    let replay = alice.put(&assign(p1.as_str()), first).await.ok();
    assert_eq!(replay, result);
    alice.put(&assign(p2.as_str()), json!({"idempotencyKey":"orgteam-assignment-second-0001","expectedVersion":0,"role":"auditor"})).await.ok();
    let cross_status = alice
        .put(
            &assign(p3.as_str()),
            json!({"idempotencyKey":"orgteam-cross-org-0001","expectedVersion":0,"role":"member"}),
        )
        .await
        .status;
    assert!(cross_status == StatusCode::FORBIDDEN || cross_status == StatusCode::NOT_FOUND);
    let before = visible_spaces(&bob).await;
    assert_eq!(before.len(), 2);
    assert!(before.contains(&p1.to_string()) && before.contains(&p2.to_string()));
    linked_policy_failure_is_atomic(
        &alice,
        maintenance,
        &path,
        team,
        std::cmp::max(p1.as_str(), p2.as_str()),
    )
    .await;
    let update = alice.put(&format!("{path}/{team}"), json!({"idempotencyKey":"orgteam-update-0001","expectedVersion":1,"name":"Engineering","memberPrincipalIds":[]})).await.ok();
    assert_eq!(update["team"]["version"], 2);
    assert!(visible_spaces(&bob).await.is_empty());
    let historical = alice.get(&format!("/v3/spaces/{p1}/teams")).await.ok();
    assert_eq!(historical["teams"][0]["teamId"], legacy_id);
    // A stale concurrent editor cannot add back an old member or alter either project.
    let _ = alice.put(&format!("{path}/{team}"), json!({"idempotencyKey":"orgteam-stale-0001","expectedVersion":1,"name":"Engineering","memberPrincipalIds":[bob.principal_id]})).await.expect(StatusCode::BAD_REQUEST);
    assert!(visible_spaces(&bob).await.is_empty());
    let restored = alice.put(&format!("{path}/{team}"), json!({"idempotencyKey":"orgteam-restore-0001","expectedVersion":2,"name":"Engineering","memberPrincipalIds":[bob.principal_id]})).await.ok();
    assert_eq!(restored["team"]["version"], 3);
    assert_eq!(visible_spaces(&bob).await.len(), 2);
    let archive = alice.post(&format!("{path}/{team}/archive"), json!({"idempotencyKey":"orgteam-archive-0001","expectedVersion":3,"reason":"Team no longer needed"})).await.ok();
    assert_eq!(archive["team"]["state"], "archived");
    assert!(visible_spaces(&bob).await.is_empty());
    let assignment_versions:i64=sqlx::query_scalar("SELECT count(*) FROM layrs_collaboration.organisation_team_assignment_versions WHERE team_id=$1")
        .bind(team).fetch_one(pool).await.unwrap();
    assert_eq!(
        assignment_versions, 4,
        "creation and archive of each project grant are audited"
    );
    let directory_versions: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM layrs_collaboration.organisation_team_versions WHERE team_id=$1",
    )
    .bind(team)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(directory_versions, 4);

    // Reserve the final version for revocation. Seed the boundary instead of
    // performing a thousand unrelated HTTP mutations.
    let boundary = alice.post(&path, json!({"idempotencyKey":"orgteam-boundary-create","expectedVersion":0,"name":"Boundary","memberPrincipalIds":[bob.principal_id]})).await.ok();
    let boundary_id = boundary["team"]["teamId"].as_str().unwrap();
    for (index, space) in [&p1, &p2].into_iter().enumerate() {
        alice.put(&format!("/v3/spaces/{space}/organisation-teams/{boundary_id}/assignment"), json!({"idempotencyKey":format!("boundary-assign-{index}"),"expectedVersion":0,"role":"member"})).await.ok();
    }
    let mut record = boundary["team"].clone();
    record["version"] = json!(999);
    sqlx::query("INSERT INTO layrs_collaboration.organisation_team_versions(team_id,version,mutation_id,request_digest,actor_principal_id,canonical_document_jcs) VALUES($1,999,'fixture-boundary-version','fixture-boundary',$2,$3)")
        .bind(boundary_id).bind(alice.principal_id.as_str()).bind(serde_jcs::to_string(&record).unwrap()).execute(maintenance).await.unwrap();
    sqlx::query(
        "UPDATE layrs_collaboration.organisation_teams SET current_version=999 WHERE team_id=$1",
    )
    .bind(boundary_id)
    .execute(maintenance)
    .await
    .unwrap();
    sqlx::query("UPDATE layrs_collaboration.organisation_team_assignments SET current_version=999 WHERE team_id=$1").bind(boundary_id).execute(maintenance).await.unwrap();
    let _ = alice.put(&format!("{path}/{boundary_id}"), json!({"idempotencyKey":"boundary-edit-0001","expectedVersion":999,"name":"Boundary","memberPrincipalIds":[]})).await.expect(StatusCode::BAD_REQUEST);
    alice
        .put(&format!("/v3/spaces/{p2}/organisation-teams/{boundary_id}/assignment"), json!({"idempotencyKey":"boundary-regrant-0001","expectedVersion":999,"role":"auditor"}))
        .await
        .expect(StatusCode::BAD_REQUEST);
    let removed = alice
        .put(
            &format!("/v3/spaces/{p2}/organisation-teams/{boundary_id}/assignment"),
            json!({"idempotencyKey":"boundary-remove-0001","expectedVersion":999,"role":null}),
        )
        .await
        .ok();
    assert_eq!(removed["version"], 1000);
    let archived = alice.post(&format!("{path}/{boundary_id}/archive"), json!({"idempotencyKey":"boundary-archive-0001","expectedVersion":999,"reason":"Revoke at version limit"})).await.ok();
    assert_eq!(archived["team"]["version"], 1000);
    assert_eq!(archived["team"]["state"], "archived");
    let active:i64=sqlx::query_scalar("SELECT count(*) FROM layrs_collaboration.organisation_team_assignments WHERE team_id=$1 AND role IS NOT NULL").bind(boundary_id).fetch_one(maintenance).await.unwrap();
    assert_eq!(active, 0);
    assert!(visible_spaces(&bob).await.is_empty());
    server.close().await;
}
