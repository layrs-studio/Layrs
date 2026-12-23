use super::*;
use axum::http::StatusCode;
use serde_json::{Value, json};
#[path = "choose_drill.rs"]
mod choose_drill;
#[path = "comment_corrections.rs"]
mod comment_corrections;
#[path = "policy_root_drill.rs"]
mod policy_root_drill;
#[path = "proof_integrity.rs"]
mod proof_integrity;
#[path = "review_lifecycle.rs"]
mod review_lifecycle;
#[path = "review_pages.rs"]
mod review_pages;
#[path = "review_target_advance.rs"]
mod review_target_advance;
#[path = "run_cancellation.rs"]
mod run_cancellation;
#[path = "run_concurrency.rs"]
mod run_concurrency;
#[path = "run_execution.rs"]
mod run_execution;
#[path = "run_pages.rs"]
mod run_pages;
#[path = "team_drill.rs"]
mod team_drill;
pub async fn run(
    server: &Installation,
    repository: &PgV3Repository,
    admin: &Account,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
    first: &Step,
) {
    let who = admin.get("/v3/auth/whoami").await.ok();
    assert_eq!(who["kind"], "bootstrap_admin");
    let bob = server.account(admin, "Bob").await;
    let accounts = admin.get("/v3/auth/accounts").await.ok();
    assert!(
        accounts["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["principalId"] == bob.principal_id.as_str() && a["displayName"] == "Bob")
    );
    assert!(!accounts.to_string().contains("password"));
    bob.get("/v3/auth/accounts")
        .await
        .expect(StatusCode::UNAUTHORIZED);
    let service = admin
        .post(
            "/v3/auth/service-accounts",
            json!({"displayName":"CI","label":"integration-test","expiresIn":3600}),
        )
        .await
        .ok();
    let runner = &admin.with_token(service["access_token"].as_str().unwrap());
    let space: SpaceId = sqlx::query_scalar::<_, String>(
        "SELECT space_id FROM space_steps WHERE step_id=$1 ORDER BY space_id LIMIT 1",
    )
    .bind(first.id().as_str())
    .fetch_one(repository.pool())
    .await
    .map(|s| SpaceId::parse(s).unwrap())
    .unwrap();
    let base = format!("/v3/spaces/{}", space.as_str());
    bob.get(&format!("{base}/reviews"))
        .await
        .expect(StatusCode::FORBIDDEN);
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":bob.principal_id,"role":"member"}),
        )
        .await
        .ok();
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":service["principal_id"],"role":"automation"}),
        )
        .await
        .ok();
    bob.post(
        &format!("{base}/members"),
        json!({"principalId":service["principal_id"],"role":"member"}),
    )
    .await
    .expect(StatusCode::FORBIDDEN);
    let bootstrap = facade.bootstrap(principal, &space).await.unwrap();
    let layer = bootstrap.layers[0].record.id().clone();
    let candidate = Step::new(
        bootstrap.layers[0].head_step_ids.clone(),
        first.root_tree_id().clone(),
    )
    .unwrap();
    let mut admit = request(
        &bootstrap,
        &candidate,
        "review-admit",
        LayerMutationMode::Advance,
    );
    admit.view_mutation = None;
    admit.request_digest = admit.computed_request_digest().unwrap();
    assert_eq!(
        facade
            .transact(principal, admit)
            .await
            .unwrap()
            .receipt()
            .status,
        ReceiptStatus::Applied
    );
    let protection = admin.put(&format!("{base}/layers/{layer}/protection"), json!({"minimumApprovals":1,"allowSelfApproval":false,"rejectConflicts":true,"recipe":{"command":"cargo test --locked"},"trustedRunnerPrincipalIds":[service["principal_id"]],"maximumProofAgeSeconds":3600})).await.ok();
    let fresh = facade.bootstrap(principal, &space).await.unwrap();
    let denied = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-no-review",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied.receipt().status, ReceiptStatus::Rejected);
    assert_eq!(
        denied.receipt().rejections[0].code,
        RejectionCode::GateRejected
    );
    let proposal = json!({"idempotencyKey":"review-create-0000000001","layerId":layer,"proposedStepId":candidate.id(),"title":"Merge both branches","participants":[bob.principal_id],"expectedVersion":0});
    let review = admin
        .post(&format!("{base}/reviews"), proposal.clone())
        .await
        .ok();
    assert_eq!(
        admin.post(&format!("{base}/reviews"), proposal).await.ok(),
        review
    );
    let review_id = review["reviewId"].as_str().unwrap();
    review_lifecycle::closed_and_reopened(&base, admin, &bob, &review, repository).await;
    let detail_path = format!("{base}/reviews/{review_id}");
    assert_eq!(
        admin.get(&detail_path).await.ok()["decisionState"]["state"],
        "pending"
    );
    let actions = format!("{base}/reviews/{review_id}/actions");
    admin.post(&actions, json!({"idempotencyKey":"review-self-approve-001","version":1,"action":"approve","body":"Author decision is recorded but cannot satisfy protection","anchor":null,"replyTo":null})).await.ok();
    let blocked = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-self-approval",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(blocked.receipt().status, ReceiptStatus::Rejected);
    bob.post(&actions, json!({"idempotencyKey":"review-anchor-valid-01","version":1,"action":"comment","body":"Line anchored to exact immutable version","anchor":{"path":"docs/readme.txt","startLine":1,"endLine":1},"replyTo":null})).await.ok();
    for (key, path, line) in [
        ("review-anchor-missing1", "missing.txt", 1),
        ("review-anchor-lineout1", "docs/readme.txt", 2),
    ] {
        bob.post(&actions, json!({"idempotencyKey":key,"version":1,"action":"comment","body":"Invalid anchor","anchor":{"path":path,"startLine":line,"endLine":line},"replyTo":null})).await.expect(StatusCode::BAD_REQUEST);
    }
    let approve = json!({"idempotencyKey":"review-approve-00000001","version":1,"action":"approve","body":"Looks good","anchor":null,"replyTo":null});
    bob.post(&actions, approve.clone()).await.ok();
    assert_eq!(
        admin.get(&detail_path).await.ok()["decisionState"]["state"],
        "approved"
    );
    bob.post(&actions, json!({"idempotencyKey":"review-request-changes01","version":1,"action":"request_changes","body":"Please fix the reviewed version","anchor":null,"replyTo":null})).await.ok();
    assert_eq!(
        admin.get(&detail_path).await.ok()["decisionState"]["state"],
        "changes_requested"
    );
    bob.post(&actions, json!({"idempotencyKey":"review-approve-again-001","version":1,"action":"approve","body":"Fixed","anchor":null,"replyTo":null})).await.ok();
    runner
        .post(&actions, approve)
        .await
        .expect(StatusCode::FORBIDDEN);
    let denied = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-no-proof",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied.receipt().status, ReceiptStatus::Rejected);
    let evaluation_path = format!("{base}/layers/{layer}/gates/evaluate");
    let evaluation = admin
        .post(&evaluation_path, json!({"stepId":candidate.id()}))
        .await
        .ok();
    assert_eq!(evaluation["outcome"], "failed");
    run_execution::run(
        &base,
        admin,
        runner,
        candidate.id().as_str(),
        &protection["recipeObjectId"],
        repository.pool(),
    )
    .await;
    let run = runner.post(&format!("{base}/runs"), json!({"idempotencyKey":"run-start-00000000001","stepId":candidate.id(),"recipeObjectId":protection["recipeObjectId"]})).await.ok();
    let complete = format!("{base}/runs/{}/complete", run["runId"].as_str().unwrap());
    runner
        .post(
            &complete,
            json!({"outcome":"passed","log":"x".repeat(256*1024+1)}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let proof = runner
        .post(
            &complete,
            json!({"outcome":"passed","log":"real external runner fixture: 12 assertions passed"}),
        )
        .await
        .ok();
    assert_eq!(
        runner
            .post(&complete, json!({"outcome":"passed","log":"real external runner fixture: 12 assertions passed"}))
            .await
            .ok(),
        proof
    );
    runner
        .post(
            &complete,
            json!({"outcome":"failed","log":"contradictory retry"}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let run_detail = admin
        .get(&format!("{base}/runs/{}", run["runId"].as_str().unwrap()))
        .await
        .ok();
    assert_eq!(run_detail["evidence"][0]["outcome"], "passed");
    let expired = runner.post(&format!("{base}/runs"), json!({"idempotencyKey":"run-expiration-000001","stepId":candidate.id(),"recipeObjectId":protection["recipeObjectId"]})).await.ok();
    sqlx::query("UPDATE layrs_collaboration.runs SET expires_at=clock_timestamp()-interval '1 second' WHERE run_id=$1").bind(expired["runId"].as_str().unwrap()).execute(repository.pool()).await.unwrap();
    runner
        .post(
            &format!(
                "{base}/runs/{}/complete",
                expired["runId"].as_str().unwrap()
            ),
            json!({"outcome":"passed","log":"too late"}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    runner.post(&format!("{base}/runs"), json!({"idempotencyKey":"run-wrongrecipe-00001","stepId":candidate.id(),"recipeObjectId":format!("blake3:{}","f".repeat(64))})).await.expect(StatusCode::BAD_REQUEST);
    // A new immutable review version invalidates the old approval even for the same Step.
    admin.post(&format!("{base}/reviews/{review_id}/versions"), json!({"idempotencyKey":"review-version-00000002","layerId":layer,"proposedStepId":candidate.id(),"title":"Updated explanation","participants":[bob.principal_id],"expectedVersion":1})).await.ok();
    assert_eq!(
        admin.get(&detail_path).await.ok()["decisionState"]["state"],
        "pending"
    );
    let denied = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-stale-approval",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(denied.receipt().status, ReceiptStatus::Rejected);
    bob.post(&actions, json!({"idempotencyKey":"review-oldversion-0001","version":1,"action":"approve","body":"old","anchor":null,"replyTo":null})).await.expect(StatusCode::BAD_REQUEST);
    bob.post(&actions, json!({"idempotencyKey":"review-approve-00000002","version":2,"action":"approve","body":"Reviewed exact version","anchor":null,"replyTo":null})).await.ok();
    let evaluation = admin
        .post(&evaluation_path, json!({"stepId":candidate.id()}))
        .await
        .ok();
    assert_eq!(evaluation["outcome"], "passed");
    proof_integrity::run(
        &base,
        admin,
        runner,
        repository,
        facade,
        principal,
        &fresh,
        &candidate,
        first,
        &evaluation_path,
        &run_detail,
        &server.root,
    )
    .await;
    let notifications = bob.get(&format!("{base}/notifications?after=0")).await.ok();
    assert!(
        !notifications["notifications"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    // Version two already exists. Its earlier notifications must still open
    // version one rather than silently attaching old actions to the latest.
    let events = notifications["notifications"].as_array().unwrap();
    for kind in ["review.proposed", "review.action"] {
        let contexts: std::collections::BTreeSet<u64> = events
            .iter()
            .filter(|event| event["subjectId"] == review_id && event["kind"] == kind)
            .map(|event| {
                assert_eq!(event["reviewContext"]["reviewId"], review_id);
                event["reviewContext"]["version"].as_u64().unwrap()
            })
            .collect();
        assert_eq!(contexts, [1, 2].into_iter().collect());
    }
    assert!(
        events
            .iter()
            .any(|event| event["kind"] == "proof.completed")
    );
    assert!(
        events
            .iter()
            .filter(|event| !event["kind"].as_str().unwrap().starts_with("review."))
            .all(|event| event["reviewContext"].is_null())
    );
    let read = bob
        .post(
            &format!("{base}/notifications/read"),
            json!({"lastSequence":notifications["nextAfter"]}),
        )
        .await
        .ok();
    assert_eq!(read["lastReadSequence"], notifications["nextAfter"]);
    let accepted = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-accepted",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(
        accepted.receipt().status,
        ReceiptStatus::Applied,
        "{:?}",
        accepted.receipt().rejections
    );
    let detail = admin.get(&format!("{base}/reviews/{review_id}")).await.ok();
    assert_eq!(detail["versions"].as_array().unwrap().len(), 2);
    assert_eq!(detail["lifecycle"], "integrated");
    assert_eq!(
        detail["integration"]["record"]["transactionId"],
        accepted.receipt().transaction_id.as_str()
    );
    assert_eq!(
        detail["integration"]["record"]["receiptDigest"],
        accepted
            .receipt()
            .computed_storage_digest()
            .unwrap()
            .as_str()
    );
    let integrated_notices = admin
        .get(&format!(
            "{base}/notifications?after={}",
            notifications["nextAfter"]
        ))
        .await
        .ok();
    let integration_notice = integrated_notices["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "review.integrated" && event["subjectId"] == review_id)
        .unwrap();
    assert_eq!(
        integration_notice["reviewContext"],
        json!({"reviewId":review_id,"version":2})
    );
    assert_eq!(
        integration_notice["evidenceObjectId"],
        detail["integration"]["evidenceObjectId"]
    );
    let replay = facade
        .transact(
            principal,
            request(
                &fresh,
                &candidate,
                "gate-accepted",
                LayerMutationMode::Advance,
            ),
        )
        .await
        .unwrap();
    assert_eq!(replay.receipt(), accepted.receipt());
    assert_eq!(
        admin.get(&detail_path).await.ok()["integration"],
        detail["integration"]
    );
    for action in ["close", "reopen"] {
        admin.post(&actions, json!({"idempotencyKey":format!("integrated-review-{action}-001"),"version":2,"action":action,"body":"must preserve integrated state","anchor":null,"replyTo":null})).await.expect(StatusCode::BAD_REQUEST);
    }
    review_lifecycle::rebuild(&detail_path, admin, repository, review_id).await;
    let runs = admin.get(&format!("{base}/runs")).await.ok();
    for run in runs["runs"].as_array().unwrap() {
        for field in ["createdAt", "expiresAt"] {
            Timestamp::parse(run[field].as_str().unwrap()).unwrap();
        }
    }
    assert!(
        sqlx::query(
            "UPDATE layrs_collaboration.review_integrations SET version=version WHERE false"
        )
        .execute(repository.pool())
        .await
        .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM layrs_collaboration.review_integrations WHERE false")
            .execute(repository.pool())
            .await
            .is_err()
    );
    let corrected_comment =
        comment_corrections::run(&base, admin, &bob, review_id, repository.pool()).await;
    review_target_advance::run(
        &base,
        admin,
        &bob,
        runner,
        repository,
        facade,
        principal,
        &space,
        &protection["recipeObjectId"],
    )
    .await;
    run_cancellation::run(
        &base,
        admin,
        runner,
        &bob,
        (candidate.id().as_str(), &protection["recipeObjectId"]),
        repository.pool(),
    )
    .await;
    let run_cursor = run_pages::run(
        &base,
        admin,
        runner,
        candidate.id().as_str(),
        &protection["recipeObjectId"],
    )
    .await;
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":bob.principal_id,"role":"revoked"}),
        )
        .await
        .ok();
    bob.get(&format!("{base}/reviews"))
        .await
        .expect(StatusCode::FORBIDDEN);
    admin
        .get(&format!("{base}/runs?cursor={run_cursor}"))
        .await
        .expect(StatusCode::CONFLICT);
    bob.get(&format!("{base}/runs"))
        .await
        .expect(StatusCode::FORBIDDEN);
    bob.get(&format!("{base}/notifications"))
        .await
        .expect(StatusCode::FORBIDDEN);
    bob.post(&format!("{base}/reviews/{review_id}/actions/{corrected_comment}/corrections"), json!({"idempotencyKey":"comment-correction-revoked-001","version":1,"expectedRevision":3,"body":"Forbidden after revocation","reason":"test"})).await.expect(StatusCode::FORBIDDEN);
    review_pages::run(
        &base,
        admin,
        layer.as_str(),
        first.id().as_str(),
        bob.principal_id.as_str(),
    )
    .await;
    run_concurrency::run(
        &base,
        admin,
        runner,
        candidate.id().as_str(),
        &protection["recipeObjectId"],
        bob.principal_id.as_str(),
    )
    .await;
    let eve = team_drill::run(server, &base, admin, repository, facade, principal, &space).await;
    choose_drill::run(admin, &eve, repository, facade, principal, &server.root).await;
    policy_root_drill::run(server, admin, repository, facade, principal).await;
}
