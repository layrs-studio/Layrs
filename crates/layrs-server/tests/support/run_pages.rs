use super::*;
use std::collections::BTreeSet;

pub async fn run(base: &str, admin: &Api, runner: &Api, step: &str, recipe: &Value) -> String {
    let path = format!("{base}/runs");
    let mut expected = BTreeSet::new();
    for n in 0..101 {
        let run = runner.post(&path, json!({"idempotencyKey":format!("run-pagination-{n:04}"),"stepId":step,"recipeObjectId":recipe})).await.ok();
        expected.insert(run["runId"].as_str().unwrap().to_owned());
    }
    let first = admin.get(&format!("{path}?limit=37")).await.ok();
    assert_eq!(first["runs"].as_array().unwrap().len(), 37);
    assert_eq!(first["hasMore"], true);
    let cursor = first["nextCursor"].as_str().unwrap().to_owned();
    let late = runner
        .post(&path, json!({"idempotencyKey":"run-pagination-late-0001","stepId":step,"recipeObjectId":recipe}))
        .await
        .ok();
    let mut page = first;
    let mut seen = BTreeSet::new();
    loop {
        for run in page["runs"].as_array().unwrap() {
            assert!(
                seen.insert(run["runId"].as_str().unwrap().to_owned()),
                "duplicate run across pages"
            );
        }
        let Some(next) = page["nextCursor"].as_str() else {
            break;
        };
        page = admin
            .get(&format!("{path}?limit=37&cursor={next}"))
            .await
            .ok();
    }
    assert!(expected.is_subset(&seen));
    assert!(!seen.contains(late["runId"].as_str().unwrap()));
    let fresh = admin.get(&format!("{path}?limit=1")).await.ok();
    assert_eq!(fresh["runs"][0]["runId"], late["runId"]);
    for query in ["limit=0", "limit=101", "cursor=garbage"] {
        admin
            .get(&format!("{path}?{query}"))
            .await
            .expect(StatusCode::BAD_REQUEST);
    }
    cursor
}
