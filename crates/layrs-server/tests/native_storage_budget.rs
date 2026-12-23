//! Explicit real-PostgreSQL authorization and monitor CLI recipe.
#[path = "support/installation.rs"]
mod installation;
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use installation::{
    Account, Installation,
    api::{Api, Reply, respond},
};
use layrs_server::storage_budget::{self, StorageMonitor, StorageThresholds};
use serde_json::{Value, json};
use sqlx::ConnectOptions;
use std::collections::BTreeMap;

#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL; creates isolated database/runtime role"]
async fn administrator_capacity_http_and_monitor_exit_codes() {
    let endpoint = std::env::var("LAYRS_TEST_DATABASE_URL").expect("explicit PostgreSQL recipe");
    let server = Installation::new("capacity", &[("LAYRS_DATABASE_URL", &endpoint)]).await;
    let (root, identity) = (&server.root, server.identity.as_ref().clone());
    let monitor = StorageMonitor::new(
        server.pool.clone(),
        root.clone(),
        server.config.cas_quotas,
        StorageThresholds::default(),
        server.config.deployment_id.clone(),
    )
    .unwrap();
    let router = storage_budget::router(identity.clone(), monitor);
    let admin = Account::new(&router, server.bootstrap().await);
    let path = "/v3/admin/storage-budget";
    let unauthorized = json!({"error":{"code":"unauthorized"}});
    for api in [Api::anonymous(&router), admin.with_token("bogus")] {
        let body = budget(&api, path).await.expect(StatusCode::UNAUTHORIZED);
        assert_eq!(body, unauthorized);
    }
    let report = budget(&admin, path).await.expect(StatusCode::OK);
    assert_eq!(report["schemaVersion"], "layrs.storage-budget.v1");
    assert!(report["databaseBytes"].as_u64().unwrap() > 0);
    let volume = &report["casVolume"];
    assert!(volume["totalBytes"].as_u64().unwrap() >= volume["availableBytes"].as_u64().unwrap());
    assert!(volume["availableBytes"].as_u64().unwrap() > 0);
    assert!(report["physicalCasBytes"].is_null());
    assert!(!report.to_string().contains(&root.display().to_string()));
    assert!(!report.to_string().contains(admin.token()));
    assert!(!report.to_string().contains(&endpoint));
    let foreign = Request::get(path)
        .header("authorization", format!("Bearer {}", admin.token()))
        .header("origin", "https://elsewhere.example")
        .body(Body::empty())
        .unwrap();
    let foreign = uncached(respond(&router, foreign).await);
    assert_eq!(foreign.expect(StatusCode::UNAUTHORIZED), unauthorized);

    let accounts = admin.on(&identity.clone().router());
    let reader = server.account(&accounts, "Reader").await.on(&router);
    let unknown_space = "/v3/admin/storage-budget?spaceId=space:does-not-exist";
    for uri in [path, unknown_space] {
        let body = budget(&reader, uri).await.expect(StatusCode::UNAUTHORIZED);
        assert_eq!(body, unauthorized);
    }
    assert_eq!(
        budget(&admin, unknown_space)
            .await
            .expect(StatusCode::BAD_REQUEST),
        json!({"error":{"code":"invalid_identity_request"}})
    );
    identity.revoke(admin.token()).await.unwrap();
    let body = budget(&admin, path).await.expect(StatusCode::UNAUTHORIZED);
    assert_eq!(body, unauthorized);

    // Same real monitor via the operator CLI, using the non-privileged writer.
    let mut environment = server.variables.clone();
    let runtime_url = server.pool.connect_options().to_url_lossy();
    environment.insert("LAYRS_DATABASE_URL".into(), runtime_url.to_string());
    environment.insert("LAYRS_STORAGE_DATABASE_CRITICAL_BYTES".into(), "1".into());
    let (code, report) = cli(&environment);
    assert_eq!(code, 2);
    assert_eq!(report["severity"], "critical");
    environment.insert(
        "LAYRS_STORAGE_DATABASE_CRITICAL_BYTES".into(),
        u64::MAX.to_string(),
    );
    environment.insert("LAYRS_STORAGE_DATABASE_WARN_BYTES".into(), "1".into());
    environment.insert("LAYRS_STORAGE_VOLUME_WARN_PERCENT".into(), "99".into());
    environment.insert("LAYRS_STORAGE_VOLUME_CRITICAL_PERCENT".into(), "100".into());
    let (code, report) = cli(&environment);
    assert_eq!(code, 1);
    assert_eq!(report["severity"], "warning");
    environment.insert(
        "LAYRS_CAS_ROOT".into(),
        root.join("missing-volume-probe").display().to_string(),
    );
    let (code, report) = cli(&environment);
    assert_eq!(code, 3);
    assert_eq!(
        report,
        json!({"schemaVersion":"layrs.storage-budget.v1","severity":"unknown","error":{"code":"storage_observation_unavailable"}})
    );
    environment.insert("LAYRS_STORAGE_QUOTA_WARN_PERCENT".into(), "wrong".into());
    assert_eq!(cli(&environment).0, 3);

    server.close().await;
}

async fn budget(api: &Api, uri: &str) -> Reply {
    uncached(api.get(uri).await)
}
/// Refusals included, the capacity route never lets an answer be cached.
fn uncached(reply: Reply) -> Reply {
    assert_eq!(reply.headers["cache-control"], "no-store");
    reply
}
fn cli(environment: &BTreeMap<String, String>) -> (i32, Value) {
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_layrs-server"))
        .arg("storage-check")
        .envs(environment)
        .output()
        .unwrap();
    (
        result.status.code().unwrap(),
        serde_json::from_slice(&result.stdout).unwrap(),
    )
}
