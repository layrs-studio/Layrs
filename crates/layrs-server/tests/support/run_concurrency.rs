use super::*;

pub async fn run(base: &str, admin: &Api, runner: &Api, step: &str, recipe: &Value, bob: &str) {
    let path = format!("{base}/runs");
    let start =
        json!({"idempotencyKey":"run-concurrent-start-0001","stepId":step,"recipeObjectId":recipe});
    let (a, b) = tokio::join!(runner.post(&path, start.clone()), runner.post(&path, start));
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(b.status, StatusCode::OK);
    assert_eq!(a.body, b.body);
    let complete = format!("{path}/{}/complete", a.body["runId"].as_str().unwrap());
    let result = json!({"outcome":"passed","log":"same completion despite lost response"});
    let (a, b) = tokio::join!(
        runner.post(&complete, result.clone()),
        runner.post(&complete, result)
    );
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(b.status, StatusCode::OK);
    assert_eq!(a.body, b.body);
    let independent = runner
        .post(&path, json!({"idempotencyKey":"run-concurrent-attempt-02","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    let next = format!("{path}/{}/complete", independent["runId"].as_str().unwrap());
    let (passed, failed) = tokio::join!(
        runner.post(
            &next,
            json!({"outcome":"passed","log":"first competing verdict"})
        ),
        runner.post(
            &next,
            json!({"outcome":"failed","log":"contradictory competing verdict"})
        )
    );
    assert!(matches!(
        (passed.status, failed.status),
        (StatusCode::OK, StatusCode::BAD_REQUEST) | (StatusCode::BAD_REQUEST, StatusCode::OK)
    ));
    let winner = if passed.status == StatusCode::OK {
        &passed.body
    } else {
        &failed.body
    };
    assert_ne!(
        a.body["proofObjectId"], winner["proofObjectId"],
        "distinct attempt must create a distinct immutable proof"
    );
    // Two different executions coexist, rather than two deliveries of one key.
    let (left, right) = tokio::join!(
        runner.post(&path, json!({"idempotencyKey":"run-distinct-overlap-left", "stepId":step,"recipeObjectId":recipe})),
        runner.post(&path, json!({"idempotencyKey":"run-distinct-overlap-right","stepId":step,"recipeObjectId":recipe}))
    );
    assert_eq!(left.status, StatusCode::OK);
    assert_eq!(right.status, StatusCode::OK);
    assert_ne!(left.body["runId"], right.body["runId"]);
    let left_path = format!("{path}/{}", left.body["runId"].as_str().unwrap());
    let right_path = format!("{path}/{}", right.body["runId"].as_str().unwrap());
    for detail in [&left_path, &right_path] {
        let value = admin.get(detail).await.ok();
        assert_eq!(value["status"], "running");
        assert!(value["proofObjectId"].is_null());
    }
    let left_body = json!({"outcome":"passed","log":"distinct left completion"});
    let right_body = json!({"outcome":"failed","log":"distinct right completion"});
    let left_complete = format!("{left_path}/complete");
    let right_complete = format!("{right_path}/complete");
    let (left_done, right_done) = tokio::join!(
        runner.post(&left_complete, left_body.clone()),
        runner.post(&right_complete, right_body.clone())
    );
    assert_eq!(left_done.status, StatusCode::OK);
    assert_eq!(right_done.status, StatusCode::OK);
    assert_ne!(
        left_done.body["proofObjectId"],
        right_done.body["proofObjectId"]
    );
    for (detail, expected, body) in [
        (&left_path, &left_done.body, left_body),
        (&right_path, &right_done.body, right_body),
    ] {
        assert_eq!(
            runner.post(&format!("{detail}/complete"), body).await.ok(),
            *expected
        );
        let value = admin.get(detail).await.ok();
        assert_eq!(value["proofObjectId"], expected["proofObjectId"]);
        assert_eq!(value["outcome"], expected["outcome"]);
        assert_eq!(value["evidence"][0]["runId"], expected["runId"]);
    }
    let pending = runner
        .post(&path, json!({"idempotencyKey":"run-policy-changes-0001","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":bob,"role":"auditor"}),
        )
        .await
        .ok();
    let response = runner
        .post(
            &format!("{path}/{}/complete", pending["runId"].as_str().unwrap()),
            json!({"outcome":"passed","log":"policy changed while running"}),
        )
        .await;
    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(response.body["error"]["code"], "invalid_descriptor");
    runner
        .post("/v3/auth/logout", json!({}))
        .await
        .expect(StatusCode::NO_CONTENT);
    runner
        .post(
            &complete,
            json!({"outcome":"passed","log":"same completion despite lost response"}),
        )
        .await
        .expect(StatusCode::FORBIDDEN);
    runner.post(&format!("{path}/{}/cancel",pending["runId"].as_str().unwrap()), json!({"idempotencyKey":"cancel-revoked-session-001","reason":"revoked session must fail"})).await.expect(StatusCode::FORBIDDEN);
}
