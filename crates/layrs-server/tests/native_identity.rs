//! Run explicitly against a disposable PostgreSQL administrator endpoint.
#[path = "support/installation.rs"]
mod installation;
use axum::http::StatusCode;
use installation::{Installation, PASSWORD, api::Api};
use layrs_server::{
    config::ServerConfig,
    identity::{BearerVerifier, BootstrapRequest, Credentials, PgIdentity},
    installation::{initialize, verify_identity_schema},
};
use serde_json::json;

#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL and CREATE DATABASE/ROLE privileges"]
async fn native_bootstrap_sessions_revocation_and_recovery() {
    let server = Installation::new("identity", &[]).await;
    let (pool, config) = (&server.maintenance, &server.config);
    // Idempotent rerun neither rotates nor re-arms bootstrap.
    initialize(pool, config).await.unwrap();
    verify_identity_schema(pool).await.unwrap();
    verify_identity_schema(&server.pool).await.unwrap();
    let identity = server.identity.as_ref();
    let request = || BootstrapRequest {
        secret: config.bootstrap_secret.clone().unwrap(),
        login: "alice@example.com".into(),
        password: PASSWORD.into(),
        display_name: "Alice".into(),
    };
    let (a, b) = tokio::join!(identity.bootstrap(request()), identity.bootstrap(request()));
    assert_ne!(
        a.is_ok(),
        b.is_ok(),
        "exactly one concurrent bootstrap succeeds"
    );
    let session = a.or(b).unwrap();
    assert_eq!(
        identity.verify_bearer(&session.access_token).await.unwrap(),
        session.principal_id
    );
    assert!(identity.bootstrap(request()).await.is_err());
    identity.revoke(&session.access_token).await.unwrap();
    assert!(identity.verify_bearer(&session.access_token).await.is_err());
    let login = || Credentials {
        login: "alice@example.com".into(),
        password: PASSWORD.into(),
    };
    let session = identity.login(login()).await.unwrap();
    exercise_http_identity(&server, &session.access_token).await;
    identity
        .recover_password("alice@example.com", "replacement password 2026".into())
        .await
        .unwrap();
    assert!(identity.verify_bearer(&session.access_token).await.is_err());
    assert!(identity.login(login()).await.is_err());
    let session = identity
        .login(Credentials {
            login: "alice@example.com".into(),
            password: "replacement password 2026".into(),
        })
        .await
        .unwrap();
    sqlx::query("UPDATE layrs_identity.tokens SET created_at=clock_timestamp()-interval '2 days',expires_at=clock_timestamp()-interval '1 day'").execute(pool).await.unwrap();
    assert!(identity.verify_bearer(&session.access_token).await.is_err());
    let mut variables = server.variables.clone();
    variables.remove("LAYRS_BOOTSTRAP_SECRET");
    initialize(pool, &ServerConfig::parse(&variables).unwrap())
        .await
        .unwrap();
    assert!(identity.bootstrap(request()).await.is_err());
    let role: String =
        sqlx::query_scalar("SELECT writer_role_name FROM schema_metadata WHERE singleton_id=1")
            .fetch_one(pool)
            .await
            .unwrap();
    assert!(
        role.starts_with("layrs_v3_w_")
            && role.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    server.close().await;
}

async fn exercise_http_identity(server: &Installation, admin: &str) {
    let identity: &PgIdentity = &server.identity;
    let router = identity.clone().router();
    let admin = Api::new(&router, admin);
    let anonymous = Api::anonymous(&router);
    let bob = server.account(&admin, "Bob").await;
    bob.post(
        "/v3/auth/accounts",
        json!({"login":"eve@example.com","password":PASSWORD,"displayName":"Eve"}),
    )
    .await
    .expect(StatusCode::UNAUTHORIZED);
    let service = admin
        .post(
            "/v3/auth/service-accounts",
            json!({"displayName":"CI","label":"runner","expiresIn":3600}),
        )
        .await
        .expect(StatusCode::CREATED);
    let service_token = service["access_token"].as_str().unwrap();
    assert!(identity.verify_bearer(service_token).await.is_ok());
    let memberships: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_memberships WHERE principal_id=$1")
            .bind(service["principal_id"].as_str().unwrap())
            .fetch_one(&server.maintenance)
            .await
            .unwrap();
    assert_eq!(
        memberships, 0,
        "service principal inherits no administrator rights"
    );
    let rotated = admin
        .post("/v3/auth/service-accounts/rotate", json!({"principalId":service["principal_id"],"label":"rotated runner","expiresIn":3600}))
        .await
        .expect(StatusCode::OK);
    assert!(identity.verify_bearer(service_token).await.is_err());
    assert!(
        identity
            .verify_bearer(rotated["access_token"].as_str().unwrap())
            .await
            .is_ok()
    );
    let start = anonymous
        .post("/v3/auth/devices/start", json!({"label":"Alice laptop"}))
        .await
        .expect(StatusCode::OK);
    let poll = json!({"deviceCode":start["deviceCode"]});
    anonymous
        .post("/v3/auth/devices/poll", poll.clone())
        .await
        .expect(StatusCode::ACCEPTED);
    anonymous
        .post("/v3/auth/devices/poll", poll.clone())
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS);
    let preview = admin
        .post(
            "/v3/auth/devices/inspect",
            json!({"userCode":start["userCode"]}),
        )
        .await
        .expect(StatusCode::OK);
    assert_eq!(preview["label"], "Alice laptop");
    assert_eq!(
        admin
            .with_token(rotated["access_token"].as_str().unwrap())
            .post(
                "/v3/auth/devices/approve",
                json!({"userCode":start["userCode"]})
            )
            .await
            .status,
        StatusCode::UNAUTHORIZED,
        "service token cannot mint a longer lived device token"
    );
    admin
        .post(
            "/v3/auth/devices/approve",
            json!({"userCode":start["userCode"]}),
        )
        .await
        .expect(StatusCode::NO_CONTENT);
    sqlx::query("UPDATE layrs_identity.device_requests SET next_poll_at=clock_timestamp()-interval '1 second'").execute(&server.maintenance).await.unwrap();
    let device = anonymous
        .post("/v3/auth/devices/poll", poll.clone())
        .await
        .expect(StatusCode::OK);
    assert!(
        identity
            .verify_bearer(device["access_token"].as_str().unwrap())
            .await
            .is_ok()
    );
    assert_eq!(
        anonymous.post("/v3/auth/devices/poll", poll).await.status,
        StatusCode::UNAUTHORIZED,
        "token emitted once"
    );
    admin
        .post(
            "/v3/auth/accounts/revoke",
            json!({"principalId":bob.principal_id}),
        )
        .await
        .expect(StatusCode::NO_CONTENT);
    assert!(identity.verify_bearer(bob.token()).await.is_err());
}
