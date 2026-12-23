use super::*;

fn change(key: &str, version: u32, role: &str, members: Value) -> Value {
    json!({"idempotencyKey":key,"expectedVersion":version,"name":"Engineering","role":role,"memberPrincipalIds":members})
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    server: &Installation,
    base: &str,
    admin: &Api,
    repository: &PgV3Repository,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
    space: &SpaceId,
) -> Account {
    let notice_start: i64 = sqlx::query_scalar(
        "SELECT COALESCE(max(sequence),0) FROM layrs_collaboration.notifications WHERE space_id=$1",
    )
    .bind(space.as_str())
    .fetch_one(repository.pool())
    .await
    .unwrap();
    let eve = server.account(admin, "Eve").await;
    let outsider = server.account(admin, "Outsider").await;
    let path = format!("{base}/teams");
    // Explicit fixture membership only: the production Teams endpoint must never
    // create or reactivate Workspace membership as a side effect.
    sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) SELECT workspace_id,$2,'member','active' FROM spaces WHERE space_id=$1").bind(space.as_str()).bind(eve.principal_id.as_str()).execute(repository.pool()).await.unwrap();
    eve.get(&path).await.expect(StatusCode::FORBIDDEN);
    let eligible = admin.get(&format!("{path}/eligible-members")).await.ok();
    assert!(
        eligible["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["principalId"] == eve.principal_id.as_str())
    );
    assert!(
        !eligible["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["principalId"] == outsider.principal_id.as_str())
    );
    let outside = change(
        "teams-outside-refused-001",
        0,
        "member",
        json!([outsider.principal_id]),
    );
    admin
        .post(&path, outside)
        .await
        .expect(StatusCode::BAD_REQUEST);
    let outside_memberships: i64 =
        sqlx::query_scalar("SELECT count(*) FROM workspace_memberships WHERE principal_id=$1")
            .bind(outsider.principal_id.as_str())
            .fetch_one(repository.pool())
            .await
            .unwrap();
    assert_eq!(outside_memberships, 0);
    sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) SELECT workspace_id,$2,'member','revoked' FROM spaces WHERE space_id=$1").bind(space.as_str()).bind(outsider.principal_id.as_str()).execute(repository.pool()).await.unwrap();
    admin
        .post(
            &path,
            change(
                "teams-revoked-workspace-001",
                0,
                "member",
                json!([outsider.principal_id]),
            ),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let outsider_state: String =
        sqlx::query_scalar("SELECT state FROM workspace_memberships WHERE principal_id=$1")
            .bind(outsider.principal_id.as_str())
            .fetch_one(repository.pool())
            .await
            .unwrap();
    assert_eq!(outsider_state, "revoked");
    let service = admin
        .post("/v3/auth/service-accounts", json!({"displayName":"Teams refusal fixture","label":"team-service-test","expiresIn":3600}))
        .await
        .ok();
    sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) SELECT workspace_id,$2,'member','active' FROM spaces WHERE space_id=$1").bind(space.as_str()).bind(service["principal_id"].as_str().unwrap()).execute(repository.pool()).await.unwrap();
    admin
        .post(
            &path,
            change(
                "teams-service-refused-001",
                0,
                "member",
                json!([service["principal_id"]]),
            ),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    let mut invalid_name = change("teams-long-name-refused-001", 0, "member", json!([]));
    invalid_name["name"] = json!("n".repeat(129));
    admin
        .post(&path, invalid_name)
        .await
        .expect(StatusCode::BAD_REQUEST);
    admin
        .post(
            &path,
            change(
                "teams-admin-role-refused-001",
                0,
                "administrator",
                json!([]),
            ),
        )
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY);
    let create = change(
        "teams-create-engineering-001",
        0,
        "member",
        json!([eve.principal_id]),
    );
    let first = admin.post(&path, create.clone()).await.ok();
    let team = first["team"]["teamId"].as_str().unwrap();
    let item = format!("{path}/{team}");
    assert_eq!(
        admin.post(&path, create.clone()).await.ok(),
        first,
        "retry must retain original event/epoch"
    );
    let mut changed = create;
    changed["name"] = json!("Different payload");
    admin
        .post(&path, changed)
        .await
        .expect(StatusCode::BAD_REQUEST);
    assert_eq!(eve.get(&path).await.ok()["teams"][0]["teamId"], team);
    eve.get(&format!("{path}/eligible-members"))
        .await
        .expect(StatusCode::FORBIDDEN);
    eve.put(
        &item,
        change("teams-member-cannot-admin-001", 1, "auditor", json!([])),
    )
    .await
    .expect(StatusCode::FORBIDDEN);
    let member = facade.authenticate_bearer(eve.token()).await.unwrap();
    let watermark = facade
        .bootstrap(&member, space)
        .await
        .unwrap()
        .watermark_cursor;
    let chunk = Chunk::new(b"team epoch capability".to_vec()).unwrap();
    let plan_request = ObjectPlanRequest {
        protocol: SyncV3Protocol::V3,
        message_type: ObjectPlanRequestType::Request,
        space_id: space.clone(),
        client_id: ClientId::parse("client:team-test").unwrap(),
        request_id: RequestId::parse("request:team-epoch").unwrap(),
        objects: vec![descriptor(
            ObjectKind::Chunk,
            chunk.id().as_str(),
            chunk.bytes(),
        )],
    };
    let old_plan = facade
        .object_plan(&member, plan_request.clone())
        .await
        .unwrap();
    let second = admin
        .put(
            &item,
            change(
                "teams-downgrade-engineering-001",
                1,
                "auditor",
                json!([eve.principal_id]),
            ),
        )
        .await
        .ok();
    assert_eq!(second["team"]["version"], 2);
    assert_ne!(first["policySetId"], second["policySetId"]);
    assert!(
        facade
            .events(
                &member,
                SpaceEventPageRequest {
                    client_id: ClientId::parse("client:team-test").unwrap(),
                    protocol: SyncV3Protocol::V3,
                    message_type: EventPageRequestType::Request,
                    space_id: space.clone(),
                    cursor: watermark,
                    max_events: 10
                }
            )
            .await
            .is_err(),
        "old epoch event cursor must not survive Team mutation"
    );
    assert!(
        facade.object_plan(&member, plan_request).await.is_err(),
        "auditor cannot upload"
    );
    let bytes = chunk.bytes().to_vec();
    assert!(
        facade
            .upload(
                &old_plan.upload_capabilities[0].token,
                bytes.len() as u64,
                Box::pin(stream::once(async move { Ok(Bytes::from(bytes)) }))
            )
            .await
            .is_err(),
        "Team change invalidates previously issued capabilities"
    );
    assert!(eve.get(&path).await.status.is_success());
    let page = admin.get(&format!("{item}/history?limit=1")).await.ok();
    assert_eq!(page["anchorVersion"], 2);
    assert_eq!(page["hasMore"], true);
    let left = change(
        "teams-concurrent-left-001",
        2,
        "member",
        json!([eve.principal_id]),
    );
    let right = change(
        "teams-concurrent-right-001",
        2,
        "release_manager",
        json!([eve.principal_id]),
    );
    let (a, b) = tokio::join!(admin.put(&item, left), admin.put(&item, right));
    assert_ne!(
        a.status.is_success(),
        b.status.is_success(),
        "exactly one CAS update wins"
    );
    assert!(
        [StatusCode::CONFLICT, StatusCode::BAD_REQUEST].contains(&if a.status.is_success() {
            b.status
        } else {
            a.status
        })
    );
    let anchored = admin
        .get(&format!("{item}/history?limit=1&after=1&anchor=2"))
        .await
        .ok();
    assert_eq!(anchored["events"].as_array().unwrap().len(), 1);
    assert_eq!(anchored["events"][0]["record"]["version"], 2);
    assert_eq!(anchored["hasMore"], false);
    let extra = admin
        .post(
            &path,
            change(
                "teams-independent-grant-001",
                0,
                "member",
                json!([eve.principal_id]),
            ),
        )
        .await
        .ok();
    admin
        .put(
            &item,
            change("teams-remove-member-001", 3, "member", json!([])),
        )
        .await
        .ok();
    assert!(
        eve.get(&path).await.status.is_success(),
        "independent Team grant survives removal"
    );
    let archive = format!(
        "{path}/{}/archive",
        extra["team"]["teamId"].as_str().unwrap()
    );
    let archive_request = json!({"idempotencyKey":"teams-archive-extra-001","expectedVersion":1,"reason":"Project completed"});
    let archived = admin.post(&archive, archive_request.clone()).await.ok();
    assert_eq!(archived["team"]["state"], "archived");
    assert_eq!(admin.post(&archive, archive_request).await.ok(), archived);
    eve.get(&path).await.expect(StatusCode::FORBIDDEN);
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":eve.principal_id,"role":"member"}),
        )
        .await
        .ok();
    admin
        .put(
            &item,
            change(
                "teams-readd-member-001",
                4,
                "member",
                json!([eve.principal_id]),
            ),
        )
        .await
        .ok();
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":eve.principal_id,"role":"revoked"}),
        )
        .await
        .ok();
    assert_eq!(
        eve.get(&path).await.status,
        StatusCode::FORBIDDEN,
        "explicit individual deny overrides Team allow"
    );
    admin
        .post(
            &format!("{base}/members"),
            json!({"principalId":eve.principal_id,"role":"member"}),
        )
        .await
        .ok();
    admin.post(&format!("{item}/archive"), json!({"idempotencyKey":"teams-archive-main-001","expectedVersion":5,"reason":"Keep individual grant"})).await.ok();
    assert!(
        eve.get(&path).await.status.is_success(),
        "archiving does not remove individual grants"
    );
    admin
        .put(
            &item,
            change("teams-no-unarchive-001", 6, "member", json!([])),
        )
        .await
        .expect(StatusCode::BAD_REQUEST);
    for (key, members) in [
        (
            "teams-duplicates-refused-001",
            json!([eve.principal_id, eve.principal_id]),
        ),
        (
            "teams-too-many-refused-001",
            json!(vec![&eve.principal_id; 65]),
        ),
    ] {
        admin
            .post(&path, change(key, 0, "member", members))
            .await
            .expect(StatusCode::BAD_REQUEST);
    }
    let other = facade
        .provision_space(
            principal,
            ProvisionSpaceRequest {
                context_id: None,
                workspace_slug: "team".into(),
                space_slug: "teams-isolated".into(),
                name: "Isolated Teams".into(),
                initial_layer: None,
            },
        )
        .await
        .unwrap();
    let other_path = format!("/v3/spaces/{}/teams/{team}/history", other.space_id);
    admin.get(&other_path).await.expect(StatusCode::NOT_FOUND);
    assert!(
        sqlx::query("UPDATE layrs_collaboration.team_versions SET version=version WHERE false")
            .execute(repository.pool())
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM layrs_collaboration.team_versions WHERE false")
            .execute(repository.pool())
            .await
            .is_err()
    );
    limits(base, admin, repository, space, &eve.principal_id).await;
    let history = admin.get(&format!("{item}/history")).await.ok();
    let records = history["events"].as_array().unwrap();
    assert_eq!(records.len(), 6);
    for pair in records.windows(2) {
        assert_eq!(
            pair[1]["record"]["previousEventObjectId"],
            pair[0]["eventObjectId"]
        );
    }
    let notices = admin
        .get(&format!("{base}/notifications?after={notice_start}"))
        .await
        .ok();
    let team_notices: Vec<_> = notices["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"] == "team.changed")
        .collect();
    assert!(!team_notices.is_empty());
    for notice in team_notices {
        assert!(notice["reviewContext"].is_null());
    }
    eprintln!(
        "Teams: exact rights, epoch revocation, idempotence, concurrent CAS, immutable audit and bounds passed"
    );
    eve
}

async fn limits(
    base: &str,
    admin: &Api,
    repository: &PgV3Repository,
    space: &SpaceId,
    member: &PrincipalId,
) {
    let path = format!("{base}/teams");
    let mut added = Vec::new();
    let mut rejected = false;
    for index in 0..32 {
        let before: (String, i64) = sqlx::query_as(
            "SELECT current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1",
        )
        .bind(space.as_str())
        .fetch_one(repository.pool())
        .await
        .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM canonical_objects")
            .fetch_one(repository.pool())
            .await
            .unwrap();
        let reply = admin
            .post(
                &path,
                change(
                    &format!("teams-policy-capacity-{index:03}"),
                    0,
                    "member",
                    json!([member]),
                ),
            )
            .await;
        if reply.status.is_success() {
            added.push(reply.body);
        } else {
            assert_eq!(reply.status, StatusCode::BAD_REQUEST);
            assert_eq!(reply.body["error"]["code"], "invalid_descriptor");
            let policies:i64=sqlx::query_scalar("SELECT count(*) FROM policy_set_entries e JOIN spaces s ON s.space_id=e.space_id AND s.current_policy_set_id=e.policy_set_id WHERE s.space_id=$1").bind(space.as_str()).fetch_one(repository.pool()).await.unwrap();
            assert_eq!(policies, 32);
            let after: (String, i64) = sqlx::query_as(
                "SELECT current_policy_set_id,authorization_epoch FROM spaces WHERE space_id=$1",
            )
            .bind(space.as_str())
            .fetch_one(repository.pool())
            .await
            .unwrap();
            assert_eq!(after, before);
            let after_count: i64 = sqlx::query_scalar("SELECT count(*) FROM canonical_objects")
                .fetch_one(repository.pool())
                .await
                .unwrap();
            assert_eq!(after_count, count, "failed grant rolls back SQL admission");
            rejected = true;
            break;
        }
    }
    assert!(rejected);
    for (index, team) in added.iter().enumerate() {
        admin.post(&format!("{path}/{}/archive",team["team"]["teamId"].as_str().unwrap()), json!({"idempotencyKey":format!("teams-capacity-archive-{index:03}"),"expectedVersion":1,"reason":"Release policy capacity"})).await.ok();
    }
    let count = admin.get(&path).await.ok()["teams"]
        .as_array()
        .unwrap()
        .len();
    for index in count..32 {
        admin
            .post(
                &path,
                change(
                    &format!("teams-empty-capacity-{index:03}"),
                    0,
                    "auditor",
                    json!([]),
                ),
            )
            .await
            .ok();
    }
    let overflow = admin
        .post(
            &path,
            change("teams-thirty-third-refused", 0, "member", json!([])),
        )
        .await;
    assert_eq!(overflow.status, StatusCode::BAD_REQUEST);
    assert_eq!(overflow.body["error"]["code"], "invalid_descriptor");
    assert_eq!(
        admin.get(&path).await.ok()["teams"]
            .as_array()
            .unwrap()
            .len(),
        32
    );
    // Leave a real active grant for the restoration drill, not only archives.
    let teams = admin.get(&path).await.ok();
    let active = teams["teams"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["state"] == "active")
        .unwrap();
    let item = format!("{path}/{}", active["teamId"].as_str().unwrap());
    let active = admin
        .put(
            &item,
            change(
                "teams-retained-active-grant-001",
                active["version"].as_u64().unwrap() as u32,
                "member",
                json!([member]),
            ),
        )
        .await
        .ok();
    let before = admin.get(&path).await.ok();
    let id = active["team"]["teamId"].as_str().unwrap();
    // Rebuild a deliberately stale projection from the immutable ordered ledger.
    sqlx::query("UPDATE layrs_collaboration.space_teams SET current_version=1 WHERE team_id=$1")
        .bind(id)
        .execute(repository.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM layrs_collaboration.team_members WHERE team_id=$1")
        .bind(id)
        .execute(repository.pool())
        .await
        .unwrap();
    let rows:Vec<(i32,String)>=sqlx::query_as("SELECT version,canonical_document_jcs FROM layrs_collaboration.team_versions WHERE team_id=$1 ORDER BY version").bind(id).fetch_all(repository.pool()).await.unwrap();
    let (version, raw) = rows.last().unwrap();
    let record: Value = serde_json::from_str(raw).unwrap();
    let mut tx = repository.pool().begin().await.unwrap();
    sqlx::query("UPDATE layrs_collaboration.space_teams SET current_version=$2 WHERE team_id=$1")
        .bind(id)
        .bind(version)
        .execute(&mut *tx)
        .await
        .unwrap();
    for principal in record["memberPrincipalIds"].as_array().unwrap() {
        sqlx::query("INSERT INTO layrs_collaboration.team_members(team_id,space_id,principal_id) VALUES($1,$2,$3)").bind(id).bind(space.as_str()).bind(principal.as_str().unwrap()).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        admin.get(&path).await.ok(),
        before,
        "reconstructible display projection; current PolicySet remains authority"
    );
}
