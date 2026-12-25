//! Real PostgreSQL/runtime-role/CAS identities and adversarial invitation API.
#[path = "support/installation.rs"]
mod installation;
use axum::http::StatusCode;
use installation::{Account, Installation, new_space, repository};
use layrs_store_server::v3::*;
use layrs_sync::v3::PrincipalId;
use serde_json::json;
use sqlx::{Executor, postgres::PgPoolOptions};
use std::time::Duration;

#[tokio::test]
#[ignore = "requires explicit isolated LAYRS_TEST_DATABASE_URL"]
async fn invitations_are_nominative_atomic_expiring_and_never_regrant_on_replay() {
    let server = Installation::new("invitations", &[]).await;
    let (pool, maintenance) = (&server.pool, &server.maintenance);
    let identity = server.identity.as_ref().clone();
    let repo = server.repository().await;
    let alice = server.bootstrap().await;
    let alice_context = server.principal(&alice.principal_id).await;
    let space = repo
        .provision_space(
            &alice_context,
            &new_space("invites", "project", "Invitations"),
        )
        .await
        .unwrap()
        .space_id;
    let telemetry = layrs_server::telemetry::Telemetry::default();
    let router = identity
        .clone()
        .router()
        .merge(layrs_server::telemetry::router(
            identity,
            pool.clone(),
            telemetry.clone(),
        ))
        .merge(server.collaboration(&repo))
        .layer(axum::middleware::from_fn_with_state(
            telemetry,
            layrs_server::telemetry::observe,
        ));
    let alice = Account::new(&router, alice);
    let bob = server.account(&alice, "Bob").await;
    let charlie = server.account(&alice, "Charlie").await;
    let dana = server.account(&alice, "Dana").await;
    alice
        .with_token("")
        .get("/v3/admin/metrics")
        .await
        .expect(StatusCode::UNAUTHORIZED);
    bob.get("/v3/admin/metrics")
        .await
        .expect(StatusCode::UNAUTHORIZED);
    let metrics = alice.get("/v3/admin/metrics").await.expect(StatusCode::OK);
    assert_eq!(metrics["schemaVersion"], "layrs.telemetry.v1");
    assert!(metrics["http"]["completed"].as_u64().unwrap() >= 2);
    let path = format!("/v3/spaces/{space}/invitations");
    let create = |recipient: &PrincipalId, key: &str| json!({"idempotencyKey":key,"recipientPrincipalId":recipient,"role":"member","expiresInSeconds":3600});
    let request = create(&bob.principal_id, "invite-bob-00000001");
    charlie
        .post(&path, request.clone())
        .await
        .expect(StatusCode::FORBIDDEN);
    let invite = alice
        .post(&path, request.clone())
        .await
        .expect(StatusCode::OK);
    let invitation = invite["invitationId"].as_str().unwrap();
    let action = format!("/v3/invitations/{invitation}/actions");
    assert_eq!(alice.post(&path, request.clone()).await.body, invite);
    let mut collision = request.clone();
    collision["role"] = json!("auditor");
    alice
        .post(&path, collision)
        .await
        .expect(StatusCode::BAD_REQUEST);
    assert_eq!(
        charlie.get("/v3/invitations").await.body["invitations"],
        json!([])
    );
    charlie
        .post(&action, json!({"action":"accept"}))
        .await
        .expect(StatusCode::NOT_FOUND);
    let membership: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_memberships WHERE principal_id=$1")
            .bind(bob.principal_id.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(membership, 0, "creation cannot grant rights");
    let before: i64 =
        sqlx::query_scalar("SELECT authorization_epoch FROM spaces WHERE space_id=$1")
            .bind(space.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    let (a, b) = tokio::join!(
        bob.post(&action, json!({"action":"accept"})),
        bob.post(&action, json!({"action":"accept"}))
    );
    assert!(a.status == StatusCode::OK || b.status == StatusCode::OK);
    assert!([StatusCode::OK, StatusCode::CONFLICT].contains(&a.status));
    assert!([StatusCode::OK, StatusCode::CONFLICT].contains(&b.status));
    let after: i64 = sqlx::query_scalar("SELECT authorization_epoch FROM spaces WHERE space_id=$1")
        .bind(space.as_str())
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(after, before + 1);
    let accepted = bob.post(&action, json!({"action":"accept"})).await;
    assert_eq!(accepted.status, StatusCode::OK);
    assert_eq!(accepted.body["state"], "accepted");
    let context = server.principal(&bob.principal_id).await;
    let collaboration = PgCollaborationStore::new(repo.clone());
    assert!(
        collaboration
            .list_reviews_page(&context, &space, ReviewListQuery::default())
            .await
            .is_ok()
    );
    // Who holds the Space may need a second connection: those who wait for it
    // must not have taken them all.
    let connections = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with((*server.pool.connect_options()).clone());
    let connections = connections.await.unwrap();
    let busy = PgCollaborationStore::new(repository(&connections, &server.config).await);
    let lists = (0..6).map(|_| busy.list_scoped_reviews(&context, &space, Default::default()));
    for list in futures_util::future::join_all(lists).await {
        assert!(list.unwrap().reviews.is_empty());
    }
    collaboration
        .grant_member(
            &alice_context,
            &space,
            GrantMemberRequest {
                principal_id: bob.principal_id.clone(),
                role: MemberRole::Revoked,
            },
        )
        .await
        .unwrap();
    bob.post(&action, json!({"action":"accept"}))
        .await
        .expect(StatusCode::OK);
    assert!(
        collaboration
            .list_reviews_page(&context, &space, ReviewListQuery::default())
            .await
            .is_err(),
        "replay must not grant again"
    );
    let rejected = alice
        .post(&path, create(&charlie.principal_id, "invite-charlie-00001"))
        .await
        .body;
    let rejected_action = format!(
        "/v3/invitations/{}/actions",
        rejected["invitationId"].as_str().unwrap()
    );
    assert_eq!(
        charlie
            .post(&rejected_action, json!({"action":"reject"}))
            .await
            .body["state"],
        "rejected"
    );
    charlie
        .post(&rejected_action, json!({"action":"accept"}))
        .await
        .expect(StatusCode::BAD_REQUEST);
    let stale = alice
        .post(
            &path,
            create(&charlie.principal_id, "invite-charlie-stale1"),
        )
        .await
        .body;
    collaboration
        .grant_member(
            &alice_context,
            &space,
            GrantMemberRequest {
                principal_id: bob.principal_id.clone(),
                role: MemberRole::Auditor,
            },
        )
        .await
        .unwrap();
    charlie
        .post(
            &format!(
                "/v3/invitations/{}/actions",
                stale["invitationId"].as_str().unwrap()
            ),
            json!({"action":"accept"}),
        )
        .await
        .expect(StatusCode::CONFLICT);
    let expired = alice
        .post(
            &path,
            create(&charlie.principal_id, "invite-charlie-expire"),
        )
        .await
        .body;
    sqlx::query("UPDATE layrs_collaboration.space_invitations SET created_at=clock_timestamp()-interval '2 hours',expires_at=clock_timestamp()-interval '1 hour' WHERE invitation_id=$1").bind(expired["invitationId"].as_str().unwrap()).execute(maintenance).await.unwrap();
    charlie
        .post(
            &format!(
                "/v3/invitations/{}/actions",
                expired["invitationId"].as_str().unwrap()
            ),
            json!({"action":"accept"}),
        )
        .await
        .expect(StatusCode::CONFLICT);
    let revoked = alice
        .post(
            &path,
            create(&charlie.principal_id, "invite-charlie-revoke"),
        )
        .await
        .body;
    let revoked_path = format!(
        "/v3/invitations/{}/actions",
        revoked["invitationId"].as_str().unwrap()
    );
    assert_eq!(
        alice
            .post(&revoked_path, json!({"action":"revoke"}))
            .await
            .body["state"],
        "revoked"
    );
    charlie
        .post(&revoked_path, json!({"action":"accept"}))
        .await
        .expect(StatusCode::BAD_REQUEST);
    let suspended = alice
        .post(&path, create(&dana.principal_id, "invite-dana-suspend1"))
        .await
        .body;
    sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) SELECT workspace_id,$2,'member','suspended' FROM spaces WHERE space_id=$1").bind(space.as_str()).bind(dana.principal_id.as_str()).execute(maintenance).await.unwrap();
    dana.post(
        &format!(
            "/v3/invitations/{}/actions",
            suspended["invitationId"].as_str().unwrap()
        ),
        json!({"action":"accept"}),
    )
    .await
    .expect(StatusCode::BAD_REQUEST);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM layrs_collaboration.space_invitations WHERE invitation_id=$1",
    )
    .bind(suspended["invitationId"].as_str().unwrap())
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(state, "pending");
    let no_access: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_memberships WHERE principal_id=$1")
            .bind(charlie.principal_id.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(no_access, 0);
    // Fault after policy installation proves the invitation decision and grant
    // roll back together, including the first workspace membership insertion.
    let interrupted = alice
        .post(&path, create(&charlie.principal_id, "invite-atomic-fault1"))
        .await
        .body;
    let interrupted_id = interrupted["invitationId"].as_str().unwrap();
    let interrupted_path = format!("/v3/invitations/{interrupted_id}/actions");
    let epoch_before: i64 =
        sqlx::query_scalar("SELECT authorization_epoch FROM spaces WHERE space_id=$1")
            .bind(space.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    maintenance.execute("CREATE FUNCTION layrs_collaboration.test_invitation_fault() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected decision failure'; END $$; CREATE TRIGGER test_invitation_fault BEFORE UPDATE ON layrs_collaboration.space_invitations FOR EACH ROW EXECUTE FUNCTION layrs_collaboration.test_invitation_fault() ").await.unwrap();
    charlie
        .post(&interrupted_path, json!({"action":"accept"}))
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE);
    maintenance.execute("DROP TRIGGER test_invitation_fault ON layrs_collaboration.space_invitations; DROP FUNCTION layrs_collaboration.test_invitation_fault()").await.unwrap();
    let epoch_after: i64 =
        sqlx::query_scalar("SELECT authorization_epoch FROM spaces WHERE space_id=$1")
            .bind(space.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(epoch_before, epoch_after);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM layrs_collaboration.space_invitations WHERE invitation_id=$1",
    )
    .bind(interrupted_id)
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(state, "pending");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_memberships WHERE principal_id=$1")
            .bind(charlie.principal_id.as_str())
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    sqlx::query("UPDATE principals SET status='suspended' WHERE principal_id=$1")
        .bind(alice.principal_id.as_str())
        .execute(maintenance)
        .await
        .unwrap();
    assert_ne!(
        charlie
            .post(&interrupted_path, json!({"action":"accept"}))
            .await
            .status,
        StatusCode::OK
    );
    sqlx::query("UPDATE principals SET status='active' WHERE principal_id=$1")
        .bind(alice.principal_id.as_str())
        .execute(maintenance)
        .await
        .unwrap();
    charlie
        .post(&interrupted_path, json!({"action":"accept"}))
        .await
        .expect(StatusCode::OK);
    server.close().await;
}
