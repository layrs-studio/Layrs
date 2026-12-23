use super::*;

pub async fn run(
    base: &str,
    admin: &Api,
    runner: &Api,
    step: &str,
    recipe: &Value,
    pool: &sqlx::PgPool,
) {
    let request =
        json!({"idempotencyKey":"run-pending-execution-001","stepId":step,"recipeObjectId":recipe});
    let pending = format!("{base}/runs/pending");
    let created = runner.post(&pending, request.clone()).await.ok();
    assert_eq!(runner.post(&pending, request.clone()).await.ok(), created);
    runner
        .post(&format!("{base}/runs"), request)
        .await
        .expect(StatusCode::BAD_REQUEST);
    let run = created["runId"].as_str().unwrap();
    let path = format!("{base}/runs/{run}");
    assert_eq!(admin.get(&path).await.ok()["status"], "queued");
    let list = admin.get(&format!("{base}/runs")).await.ok();
    assert!(
        list["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["runId"] == run && r["status"] == "queued")
    );
    let complete = format!("{path}/complete");
    runner
        .post(&complete, json!({"outcome":"passed","log":"not started"}))
        .await
        .expect(StatusCode::BAD_REQUEST);
    assert!(
        !admin
            .post(&format!("{path}/begin"), json!({}))
            .await
            .status
            .is_success()
    );
    let begin = format!("{path}/begin");
    let (left, right) = tokio::join!(
        runner.post(&begin, json!({})),
        runner.post(&begin, json!({}))
    );
    assert_eq!(left.status, StatusCode::OK);
    assert_eq!(left.status, right.status);
    assert_eq!(left.body, right.body);
    assert!(
        left.body["executionStartedAt"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );
    assert_eq!(admin.get(&path).await.ok()["status"], "running");
    runner
        .post(
            &complete,
            json!({"outcome":"failed","log":"explicit failed verdict"}),
        )
        .await
        .ok();
    let detail = admin.get(&path).await.ok();
    assert_eq!(detail["status"], "completed");
    assert_eq!(detail["outcome"], "failed");
    runner
        .post(&begin, json!({}))
        .await
        .expect(StatusCode::BAD_REQUEST);
    for case in ["cancelled", "expired", "pending", "stale"] {
        let next = runner.post(&pending, json!({"idempotencyKey":format!("run-execution-{case}-002"),"stepId":step,"recipeObjectId":recipe})).await.ok();
        let id = next["runId"].as_str().unwrap();
        let item = format!("{base}/runs/{id}");
        match case {
            "cancelled" => {
                admin.post(&format!("{item}/cancel"), json!({"idempotencyKey":"cancel-before-begin-001","reason":"Stop before execution"})).await.ok();
            }
            "expired" => {
                sqlx::query("UPDATE layrs_collaboration.runs SET expires_at=clock_timestamp()-interval '1 second' WHERE run_id=$1").bind(id).execute(pool).await.unwrap();
            }
            "stale" => {
                sqlx::query("UPDATE layrs_collaboration.runs SET authorization_epoch=authorization_epoch+1 WHERE run_id=$1").bind(id).execute(pool).await.unwrap();
            }
            _ => continue,
        }
        runner
            .post(&format!("{item}/begin"), json!({}))
            .await
            .expect(StatusCode::BAD_REQUEST);
        let untouched:bool=sqlx::query_scalar("SELECT execution_started_at IS NULL AND proof_object_id IS NULL FROM layrs_collaboration.runs WHERE run_id=$1").bind(id).fetch_one(pool).await.unwrap();
        assert!(untouched);
    }
}
