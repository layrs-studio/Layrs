use crate::endpoint::{Endpoint, ok};
use layrs_core::scm::{SpaceId, StepId};
use serde_json::{Value, json};
pub fn run(
    server: &Endpoint,
    space: &SpaceId,
    foreign_space: &SpaceId,
    before: &StepId,
    after: &StepId,
) {
    let compare = |space: &SpaceId, before: &StepId, after: &StepId| {
        let request = json!({"before":before,"after":after});
        server.post(&format!("/v3/spaces/{space}/compare"), request)
    };
    let value: Value = ok(compare(space, before, after));
    assert_eq!(value["before"], before.as_str());
    assert_eq!(value["after"], after.as_str());
    let changes = value["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 3);
    assert_eq!(changes[0]["path"], "alice.txt");
    assert_eq!(changes[0]["status"], "added");
    assert_eq!(changes[0]["textDiff"][0]["text"], "alice concurrent");
    assert_eq!(changes[1]["path"], "bob.txt");
    assert_eq!(changes[2]["path"], "docs/readme.txt");
    assert_eq!(
        ok::<Value>(compare(space, after, after))["changes"],
        json!([])
    );
    assert!(
        !compare(foreign_space, before, after).status().is_success(),
        "Steps admitted only to original Space must not leak through another Space"
    );
    let missing = StepId::parse(format!("blake3:{}", "c".repeat(64))).unwrap();
    assert!(!compare(space, &missing, after).status().is_success());
    let anonymous = server
        .http
        .post(format!("{}/v3/spaces/{space}/compare", server.origin))
        .json(&json!({"before":before,"after":after}))
        .send()
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}
