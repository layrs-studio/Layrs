use crate::endpoint::{Endpoint, ok};
use layrs_core::scm::{LayerId, SpaceId, StepId};
use layrs_runner::{Job, Recipe};
use serde_json::{Value, json};
use std::path::Path;
#[path = "exact_result_runner.rs"]
pub(crate) mod exact_result_runner;
pub fn run(server: &Endpoint, space: &SpaceId, layer: &LayerId, step: &StepId, root: &Path) {
    let base = format!("/v3/spaces/{space}");
    let service: Value = ok(server.post(
        "/v3/auth/service-accounts",
        json!({"displayName":"Exact Step CI","label":"runner drill","expiresIn":3600}),
    ));
    ok::<Value>(server.post(
        &format!("{base}/members"),
        json!({"principalId":service["principal_id"],"role":"automation"}),
    ));
    let recipe=Recipe{image:std::env::var("LAYRS_TEST_RUNNER_IMAGE").unwrap(),command:vec!["/bin/sh".into(),"-c".into(),"test \"$(cat docs/readme.txt)\" = 'initial contents' && test -z \"$LAYRS_RUNNER_TOKEN_FILE\" && printf 'exact historical Step tested'".into()],timeout_seconds:15,maximum_log_bytes:4096};
    ok::<Value>(server.put(
        &format!("{base}/layers/{layer}/protection"),
        json!({"minimumApprovals":0,"allowSelfApproval":false,"rejectConflicts":true,"recipe":recipe,"trustedRunnerPrincipalIds":[service["principal_id"]],"maximumProofAgeSeconds":3600}),
    ));
    let token = service["access_token"].as_str().unwrap();
    let result = layrs_runner::run(
        Job {
            origin: server.origin.clone(),
            space: space.clone(),
            step: step.clone(),
            layer: layer.clone(),
            recipe,
            directory: root.join("ci-run"),
            ca_pem: Some(server.ca.as_bytes().to_vec()),
        },
        token,
    )
    .unwrap();
    assert_eq!(result.outcome, "passed", "{}", result.log);
    assert!(result.log.contains("exact historical Step tested"));
    assert!(!result.log.contains(token));
    layrs_runner::submit(&result, token, Some(server.ca.as_bytes())).unwrap();
    let evaluate = format!("{base}/layers/{layer}/gates/evaluate");
    let evaluation: Value = ok(server.post(&evaluate, json!({"stepId":step})));
    assert_eq!(evaluation["outcome"], "passed");
    let bootstrap: Value = ok(server.get(&format!("{base}/bootstrap")));
    let latest: StepId = bootstrap["layers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|layer| layer["headStepIds"].as_array().unwrap())
        .filter_map(|value| serde_json::from_value::<StepId>(value.clone()).ok())
        .find(|id| id != step)
        .expect("fixture has a newer Step");
    assert_ne!(
        &latest, step,
        "fixture must move branch while testing historical Step"
    );
    let evaluation: Value = ok(server.post(&evaluate, json!({"stepId":latest})));
    assert_eq!(
        evaluation["outcome"], "failed",
        "proof for historical N must not cover N+1"
    );
    if std::env::var_os("LAYRS_TEST_EMPTY_TREE_EXPORT_ONLY").is_some() {
        exact_result_runner::empty_tree_export(server);
    } else {
        exact_result_runner::combined(server, root);
    }
}
