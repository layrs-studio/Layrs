use super::*;
use async_trait::async_trait;
use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use layrs_server::{
    collaboration::{self, CollaborationHttpState},
    identity::BearerVerifier,
    webhooks::{WebhookPolicy, WebhookService, sign},
};
use layrs_store_server::v3::{
    AuthorizationCheck, AuthorizationDecision, PgCollaborationStore, PolicyAuthorizer,
    ReviewProposalRequest, V3StoreError, V3StoreResult,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
/// A database that does not answer.
struct Unreachable;
#[async_trait]
impl BearerVerifier for Unreachable {
    async fn verify_bearer(
        &self,
        _token: &str,
    ) -> std::result::Result<PrincipalId, V3ServiceError> {
        Err(V3ServiceError::Unavailable)
    }
}
#[async_trait]
impl PolicyAuthorizer for Unreachable {
    async fn authorize(&self, _: &AuthorizationCheck) -> V3StoreResult<AuthorizationDecision> {
        Err(V3StoreError::Backend("unreachable".into()))
    }
}
#[derive(Clone)]
struct Receiver {
    secret: Arc<Mutex<Vec<u8>>>,
    deliveries: Arc<Mutex<Vec<String>>>,
    fail: Arc<AtomicBool>,
}
async fn receive(State(state): State<Receiver>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let timestamp = headers.get("x-layrs-timestamp").unwrap().to_str().unwrap();
    let id = headers.get("x-layrs-delivery").unwrap().to_str().unwrap();
    assert_eq!(
        headers.get("x-layrs-signature").unwrap().to_str().unwrap(),
        format!(
            "v1={}",
            sign(&state.secret.lock().unwrap(), timestamp, id, &body)
        )
    );
    let document: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(document["deliveryId"], id);
    assert_eq!(document["kind"], "review.proposed");
    state.deliveries.lock().unwrap().push(id.into());
    if state.fail.swap(false, Ordering::SeqCst) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::NO_CONTENT
    }
}
pub async fn run(
    installation: &Installation,
    repository: PgV3Repository,
    alice: &Account,
    space: &SpaceId,
    layer: &LayerId,
    step: &Step,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("https://{}", listener.local_addr().unwrap());
    let cert = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let ca = cert.cert.pem();
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
        ca.clone().into_bytes(),
        cert.key_pair.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();
    let receiver = Receiver {
        secret: Arc::new(Mutex::new(vec![])),
        deliveries: Arc::new(Mutex::new(vec![])),
        fail: Arc::new(AtomicBool::new(true)),
    };
    let app = Router::new()
        .route("/events", post(receive))
        .route(
            "/redirect",
            post(|| async { axum::response::Redirect::temporary("https://127.0.0.1:1/forbidden") }),
        )
        .with_state(receiver.clone());
    let server = tokio::spawn(
        axum_server::from_tcp_rustls(listener.into_std().unwrap(), tls)
            .serve(app.into_make_service()),
    );
    let policy = WebhookPolicy {
        allowed_origins: BTreeSet::from([origin.clone()]),
        private_origins: BTreeSet::from([origin.clone()]),
        ca_pem: Some(ca.into_bytes()),
    };
    let key = vec![77; 32];
    let service = WebhookService::new(
        repository.clone(),
        installation.identity.clone(),
        policy.clone(),
        key.clone(),
    )
    .unwrap();
    let down = Arc::new(Unreachable);
    let silent = WebhookService::new(
        repository.clone(),
        down.clone(),
        policy.clone(),
        key.clone(),
    );
    let collaboration = CollaborationHttpState::new(repository.clone(), down.clone());
    for (router, route) in [
        (silent.unwrap().router(), "webhooks"),
        (collaboration::router(collaboration), "reviews"),
    ] {
        // Not a refused token: the client must not forget its session.
        let route = format!("/v3/spaces/{space}/{route}");
        let answer = alice.on(&router).get(&route).await;
        answer.expect(StatusCode::SERVICE_UNAVAILABLE);
    }
    let admin = alice.on(&service.clone().router());
    let base = format!("/v3/spaces/{space}/webhooks");
    admin
        .post(
            &base,
            json!({"url":"https://forbidden.example/events","eventKinds":["review.proposed"]}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let hook = admin
        .post(
            &base,
            json!({"url":format!("{origin}/events"),"eventKinds":["review.proposed"]}),
        )
        .await
        .expect(StatusCode::OK);
    *receiver.secret.lock().unwrap() = hex::decode(hook["secret"].as_str().unwrap()).unwrap();
    let hook_id = hook["webhookId"].as_str().unwrap();
    let principal = installation.principal(&alice.principal_id).await;
    let store = PgCollaborationStore::new(repository.clone());
    let create = |key: &str| ReviewProposalRequest {
        idempotency_key: key.into(),
        layer_id: layer.clone(),
        proposed_step_id: step.id().clone(),
        title: "Webhook committed event".into(),
        participants: vec![],
        expected_version: 0,
    };
    store
        .propose_review(&principal, space, None, create("webhook-review-000001"))
        .await
        .unwrap();
    // Event is committed before the dispatcher exists again: restart cannot lose it.
    drop(service);
    let service = WebhookService::new(
        repository.clone(),
        installation.identity.clone(),
        policy.clone(),
        key.clone(),
    )
    .unwrap();
    assert!(service.dispatch_once().await.unwrap());
    let pending = admin
        .get(&format!("{base}/{hook_id}/deliveries"))
        .await
        .body;
    assert_eq!(pending["deliveries"][0]["state"], "pending");
    assert_eq!(pending["deliveries"][0]["lastStatus"], 503);
    sqlx::query("UPDATE layrs_collaboration.webhook_deliveries SET next_attempt_at=clock_timestamp()-interval '1 second'").execute(repository.pool()).await.unwrap();
    assert!(service.dispatch_once().await.unwrap());
    let delivered = admin
        .get(&format!("{base}/{hook_id}/deliveries"))
        .await
        .body;
    assert_eq!(delivered["deliveries"][0]["state"], "delivered");
    assert_eq!(delivered["deliveries"][0]["attempts"], 2);
    let ids = receiver.deliveries.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(
        ids[0], ids[1],
        "retries preserve recipient deduplication identity"
    );
    let rotated = admin
        .post(&format!("{base}/{hook_id}/rotate"), json!({}))
        .await
        .expect(StatusCode::OK);
    assert_ne!(rotated["secret"], hook["secret"]);
    *receiver.secret.lock().unwrap() = hex::decode(rotated["secret"].as_str().unwrap()).unwrap();
    admin
        .post(
            &format!("{base}/{hook_id}/replay"),
            json!({"deliveryId":ids[0]}),
        )
        .await
        .expect(StatusCode::NO_CONTENT);
    // The creator's right that cannot be read is not a revoked one: the
    // delivery comes back when its lease ends.
    let unread = PgV3Repository::new(
        repository.pool().clone(),
        repository.cas().clone(),
        repository.capabilities().clone(),
        down,
    );
    let unread = WebhookService::new(
        unread,
        installation.identity.clone(),
        policy.clone(),
        key.clone(),
    );
    assert!(unread.unwrap().dispatch_once().await.is_err());
    sqlx::query("UPDATE layrs_collaboration.webhook_deliveries SET lease_until=clock_timestamp()-interval '1 second' WHERE state='sending'").execute(repository.pool()).await.unwrap();
    assert!(service.dispatch_once().await.unwrap());
    let list = admin.get(&base).await.body;
    // Simulate a worker loss after its durable claim but before recording success.
    sqlx::query("UPDATE layrs_collaboration.webhook_deliveries SET state='sending',lease_until=clock_timestamp()-interval '1 second' WHERE webhook_id=$1").bind(hook_id).execute(repository.pool()).await.unwrap();
    assert!(service.dispatch_once().await.unwrap());
    assert!(
        !list
            .to_string()
            .contains(rotated["secret"].as_str().unwrap())
    );
    // What was handed over is not looked at again. Autovacuum gives a server
    // these statistics; a database this young has none yet.
    let analyze = "ANALYZE layrs_collaboration.notifications";
    let analyzed = sqlx::query(analyze).execute(&installation.maintenance);
    analyzed.await.unwrap();
    let read = rows_read(repository.pool(), &["notifications"]).await;
    assert!(!service.dispatch_once().await.unwrap());
    assert_eq!(rows_read(repository.pool(), &["notifications"]).await, read);
    // Private DNS/IP requires the separate explicit private-origin permission.
    store
        .propose_review(&principal, space, None, create("webhook-review-000002"))
        .await
        .unwrap();
    let mut public_only = policy.clone();
    public_only.private_origins.clear();
    let denied = WebhookService::new(
        repository.clone(),
        installation.identity.clone(),
        public_only,
        key.clone(),
    )
    .unwrap();
    assert!(denied.dispatch_once().await.unwrap());
    assert_eq!(receiver.deliveries.lock().unwrap().len(), 4);
    admin
        .post(&format!("{base}/{hook_id}/disable"), json!({}))
        .await
        .expect(StatusCode::NO_CONTENT);
    assert!(!service.dispatch_once().await.unwrap());
    let redirect = admin
        .post(
            &base,
            json!({"url":format!("{origin}/redirect"),"eventKinds":["review.proposed"]}),
        )
        .await
        .expect(StatusCode::OK);
    store
        .propose_review(&principal, space, None, create("webhook-review-000003"))
        .await
        .unwrap();
    assert!(service.dispatch_once().await.unwrap());
    let delivery = admin
        .get(&format!(
            "{base}/{}/deliveries",
            redirect["webhookId"].as_str().unwrap()
        ))
        .await
        .body;
    assert_eq!(
        delivery["deliveries"][0]["lastStatus"], 307,
        "redirect must not be followed"
    );
    server.abort();
}
