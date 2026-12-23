use super::*;

pub async fn run(
    base: &str,
    admin: &Api,
    runner: &Api,
    member: &Api,
    target: (&str, &Value),
    pool: &sqlx::PgPool,
) {
    let (step, recipe) = target;
    // Another automation principal has proof.run but is not this run's producer.
    let other = admin
        .post(
            "/v3/auth/service-accounts",
            json!({"displayName":"Other CI","label":"cancellation-test","expiresIn":3600}),
        )
        .await
        .ok();
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":other["principal_id"],"role":"automation"}),
        )
        .await
        .ok();
    let path = format!("{base}/runs");
    let started = runner
        .post(&path, json!({"idempotencyKey":"cancel-run-start-00001","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    let run = started["runId"].as_str().unwrap();
    let cancel = format!("{path}/{run}/cancel");
    let complete = format!("{path}/{run}/complete");
    let request =
        json!({"idempotencyKey":"cancel-run-request-001","reason":"Superseded by another capture"});
    let other = admin.with_token(other["access_token"].as_str().unwrap());
    for api in [member, &other] {
        api.post(&cancel, request.clone())
            .await
            .expect(StatusCode::FORBIDDEN);
    }
    for reason in [String::new(), " ".into(), "x".repeat(4097)] {
        admin
            .post(
                &cancel,
                json!({"idempotencyKey":"cancel-run-invalid-001","reason":reason}),
            )
            .await
            .expect(StatusCode::BAD_REQUEST);
    }
    let (first, replay) = tokio::join!(
        admin.post(&cancel, request.clone()),
        admin.post(&cancel, request.clone())
    );
    assert_eq!(first.status, StatusCode::OK);
    assert_eq!(replay.status, StatusCode::OK);
    assert_eq!(first.body, replay.body);
    assert_eq!(first.body["status"], "cancelled");
    assert_eq!(
        first.body["cancellation"]["record"]["schemaVersion"],
        "layrs.run-cancellation.v1"
    );
    assert_eq!(first.body["cancellation"]["record"]["stepId"], step);
    assert_eq!(admin.post(&cancel, request).await.ok(), first.body);
    admin
        .post(
            &cancel,
            json!({"idempotencyKey":"cancel-run-request-001","reason":"changed"}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    runner
        .post(
            &complete,
            json!({"outcome":"passed","log":"arrived after cancellation"}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let detail = admin.get(&format!("{path}/{run}")).await.ok();
    assert_eq!(detail["status"], "cancelled");
    assert!(
        detail["outcome"].is_null()
            && detail["proofObjectId"].is_null()
            && detail["product"].is_null()
            && detail["completedAt"].is_null()
    );
    assert_eq!(detail["cancellation"], first.body["cancellation"]);
    let listed = admin.get(&path).await.ok();
    assert_eq!(
        listed["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["runId"] == run)
            .unwrap()["status"],
        "cancelled"
    );
    let notices = admin
        .get(&format!("{base}/notifications?after=0"))
        .await
        .ok();
    assert_eq!(
        notices["notifications"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["subjectId"] == run && item["kind"] == "proof.cancelled")
            .count(),
        1
    );
    assert!(sqlx::query("UPDATE layrs_collaboration.run_cancellations SET request_digest=request_digest WHERE false").execute(pool).await.is_err());
    assert!(
        sqlx::query("DELETE FROM layrs_collaboration.run_cancellations WHERE false")
            .execute(pool)
            .await
            .is_err()
    );

    let own = runner
        .post(&path, json!({"idempotencyKey":"cancel-run-producer-001","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    let own_cancel = format!("{path}/{}/cancel", own["runId"].as_str().unwrap());
    let producer_cancel = runner
        .post(&own_cancel, json!({"idempotencyKey":"cancel-run-producer-stop","reason":"Producer stops this attempt"}))
        .await
        .ok();
    assert_eq!(producer_cancel["status"], "cancelled");

    let finished = runner
        .post(&path, json!({"idempotencyKey":"cancel-run-finished-001","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    let finished_path = format!("{path}/{}", finished["runId"].as_str().unwrap());
    let proof = runner
        .post(
            &format!("{finished_path}/complete"),
            json!({"outcome":"passed","log":"completed first"}),
        )
        .await
        .ok();
    admin
        .post(
            &format!("{finished_path}/cancel"),
            json!({"idempotencyKey":"cancel-run-finished-stop","reason":"Too late"}),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let finished_detail = admin.get(&finished_path).await.ok();
    assert_eq!(finished_detail["status"], "completed");
    assert_eq!(finished_detail["proofObjectId"], proof["proofObjectId"]);
    assert!(finished_detail["cancellation"].is_null());

    for attempt in 0..6 {
        let racing = runner.post(&path, json!({"idempotencyKey":format!("cancel-race-attempt-{attempt:04}"),"stepId":step,"recipeObjectId":recipe})).await.ok();
        let racing_path = format!("{path}/{}", racing["runId"].as_str().unwrap());
        let cancel_path = format!("{racing_path}/cancel");
        let complete_path = format!("{racing_path}/complete");
        let (cancelled, completed) = tokio::join!(
            admin.post(&cancel_path, json!({"idempotencyKey":format!("cancel-race-request-{attempt:04}"),"reason":"Concurrent explicit cancellation"})),
            runner.post(&complete_path, json!({"outcome":"failed","log":"Concurrent real verdict"}))
        );
        assert!(matches!(
            (cancelled.status, completed.status),
            (StatusCode::OK, StatusCode::BAD_REQUEST) | (StatusCode::BAD_REQUEST, StatusCode::OK)
        ));
        let after = admin.get(&racing_path).await.ok();
        if cancelled.status == StatusCode::OK {
            assert_eq!(after["status"], "cancelled");
            assert!(after["proofObjectId"].is_null() && after["outcome"].is_null());
        } else {
            assert_eq!(after["status"], "completed");
            assert_eq!(after["outcome"], "failed");
            assert!(after["cancellation"].is_null());
        }
    }
}
