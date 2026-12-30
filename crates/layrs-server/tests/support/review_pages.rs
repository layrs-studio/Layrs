use super::*;
use std::collections::BTreeSet;

pub async fn run(base: &str, admin: &Api, layer: &str, step: &str, bob: &str) {
    let path = format!("{base}/reviews");
    let mut expected = BTreeSet::new();
    for n in 0..101 {
        let review = admin.post(&path, json!({"idempotencyKey":format!("review-pagination-{n:04}"),"layerId":layer,"proposedStepId":step,"title":format!("Paged review {n}"),"participants":[],"expectedVersion":0})).await.ok();
        expected.insert(review["reviewId"].as_str().unwrap().to_owned());
    }
    let first = admin.get(&format!("{path}?limit=37")).await.ok();
    assert_eq!(first["reviews"].as_array().unwrap().len(), 37);
    assert_eq!(first["hasMore"], true);
    let late = admin.post(&path, json!({"idempotencyKey":"review-pagination-late-001","layerId":layer,"proposedStepId":step,"title":"Created between pages","participants":[],"expectedVersion":0})).await.ok();
    let mut seen = BTreeSet::new();
    let mut page = first.clone();
    loop {
        for review in page["reviews"].as_array().unwrap() {
            assert!(
                seen.insert(review["proposal"]["reviewId"].as_str().unwrap().to_owned()),
                "duplicate review across pages"
            );
        }
        let Some(cursor) = page["nextCursor"].as_str() else {
            break;
        };
        page = admin
            .get(&format!("{path}?limit=37&cursor={cursor}"))
            .await
            .ok();
    }
    assert!(expected.is_subset(&seen));
    assert!(!seen.contains(late["reviewId"].as_str().unwrap()));
    let fresh = admin.get(&format!("{path}?limit=1")).await.ok();
    assert_eq!(
        fresh["reviews"][0]["proposal"]["reviewId"],
        late["reviewId"]
    );
    for query in ["limit=0", "limit=101", "cursor=garbage"] {
        admin
            .get(&format!("{path}?{query}"))
            .await
            .expect(StatusCode::BAD_REQUEST);
    }
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":bob,"role":"revoked"}),
        )
        .await
        .ok();
    admin
        .get(&format!(
            "{path}?cursor={}",
            first["nextCursor"].as_str().unwrap()
        ))
        .await
        .expect(StatusCode::CONFLICT);
}
