//! A reader never waits for a publication, however long it is to write.
use super::{built_project::Project, *};
use serde_json::{Value, json};
use std::time::Duration;

pub async fn run(
    server: &Installation,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
    api: &Api,
) {
    let mut project = Project::new(facade, principal, "readers").await;
    let start = project.bootstrap().await;
    let file = project.file(b"text", 4096).await;
    let first = project.step(&[], &[("file", &file)]).await;
    let steps = vec![first.clone()];
    project
        .publish(&start, steps, vec![], "first", LayerMutationMode::Advance)
        .await;
    let space = format!("/v3/spaces/{}", project.space);
    let lenses = format!("{space}/lenses");
    let pin = api.get(&lenses).await.ok()["availableCatalog"][0]["pin"].clone();
    let pinned = json!({"expectedRevision":0,"pins":[pin],"associations":[]});
    api.put(&lenses, pinned).await.ok();
    let start = project.bootstrap().await;
    let link = project.link().await;
    let second = project
        .step(&[&first], &[("file", &file), ("link", &link)])
        .await;

    // The publication stops before its receipt, with its Space locked.
    let mut held = server.maintenance.begin().await.unwrap();
    sqlx::query("LOCK TABLE sync_transactions IN EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let steps = vec![second];
    let publication = project.publish(&start, steps, vec![], "second", LayerMutationMode::Advance);
    let reads = async {
        let waiting = "SELECT EXISTS(SELECT 1 FROM pg_locks \
            WHERE relation='sync_transactions'::regclass AND NOT granted)";
        while !sqlx::query_scalar::<_, bool>(waiting)
            .fetch_one(&server.maintenance)
            .await
            .unwrap()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let late = late(api, &space, requests(&start, &first, &file, &pin)).await;
        held.commit().await.unwrap();
        assert!(late.is_empty(), "these wait for a publication: {late:?}");
    };
    tokio::join!(publication, reads);
}

/// The path and the body of each read; a null body for a `GET`.
fn requests(
    start: &SpaceBootstrap,
    step: &Step,
    file: &TreeEntryTarget,
    pin: &Value,
) -> Vec<(String, Value)> {
    let TreeEntryTarget::File { file_id } = file else {
        unreachable!()
    };
    let (step, policy, epoch) = (
        step.id(),
        &start.current_policy_set_id,
        start.authorization_epoch,
    );
    let fetch = FetchPlanRequest {
        protocol: SyncV3Protocol::V3,
        message_type: FetchPlanRequestType::Request,
        space_id: start.space_id.clone(),
        client_id: ClientId::parse("client:reader").unwrap(),
        request_id: RequestId::parse("request:reader").unwrap(),
        claims: vec![FetchClaim::File {
            file_id: file_id.clone(),
            preferred_manifest_ids: vec![],
            root: AuthorizationRoot::Step {
                step_id: step.clone(),
            },
            repo_path: RepoPath::parse("file").unwrap(),
        }],
        page_cursor: Nullable::null(),
        max_objects: 10,
    };
    let lens = |field: &str| pin[field].as_str().unwrap();
    let artifact = format!(
        "lenses/{}/{}/{}",
        lens("lensId"),
        lens("version"),
        lens("digest")
    );
    let protection = format!("layers/{}/protection", start.layers[0].record.id());
    let get = [
        "bootstrap",
        "capabilities",
        "lenses",
        &artifact,
        "policy-management",
        "teams",
        "teams/eligible-members",
        "organisation-teams",
        "invitations",
        "releases",
        "reviews",
        "scoped-reviews",
        &protection,
        "runs",
        "notifications",
    ];
    let post = [
        ("fetch-plans", serde_json::to_value(fetch).unwrap()),
        ("compare", json!({"before":step,"after":step})),
        ("history", json!({"anchor":step,"limit":10})),
        (
            "preview",
            json!({"stepId":step,"path":"file","expectedPolicySetId":policy,"expectedAuthorizationEpoch":epoch}),
        ),
    ];
    let get = get.into_iter().map(|path| (path.into(), Value::Null));
    let post = post.into_iter().map(|(path, body)| (path.into(), body));
    get.chain(post).collect()
}

/// The reads without an answer after a few seconds.
async fn late(api: &Api, space: &str, requests: Vec<(String, Value)>) -> Vec<String> {
    let reads = requests.into_iter().map(|(path, body)| async move {
        let url = format!("{space}/{path}");
        let read = async {
            match body {
                Value::Null => api.get(&url).await.ok(),
                body => api.post(&url, body).await.ok(),
            }
        };
        let answered = tokio::time::timeout(Duration::from_secs(5), read).await;
        answered.is_err().then_some(path)
    });
    let late = futures_util::future::join_all(reads).await;
    late.into_iter().flatten().collect()
}
