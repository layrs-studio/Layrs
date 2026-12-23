//! Real PostgreSQL/runtime-role/CAS coverage of the UI navigation contracts:
//! authorized Space catalog, capability hints and `whoami` administration flag.
#[path = "support/installation.rs"]
mod installation;
use axum::http::StatusCode;
use installation::{Account, Installation, api::Api};
use layrs_core::scm::SpaceId;
use layrs_server::identity::random_secret;
use layrs_store_server::v3::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

/// Follows every cursor and returns the visible Space names in server order.
async fn catalog_names(api: &Api, limit: u16) -> Vec<String> {
    let mut names = vec![];
    let mut cursor: Option<String> = None;
    for _ in 0..32 {
        let path = match &cursor {
            Some(cursor) => format!("/v3/spaces?limit={limit}&cursor={cursor}"),
            None => format!("/v3/spaces?limit={limit}"),
        };
        let page = api.get(&path).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(page.headers["cache-control"], "no-store");
        // No totals or hidden counts: exactly these members.
        let mut keys: Vec<_> = page.body.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["hasMore", "nextCursor", "schemaVersion", "spaces"]);
        assert_eq!(page.body["schemaVersion"], "layrs.space-catalog.v1");
        let spaces = page.body["spaces"].as_array().unwrap();
        assert!(spaces.len() <= usize::from(limit));
        names.extend(
            spaces
                .iter()
                .map(|space| space["name"].as_str().unwrap().to_owned()),
        );
        if page.body["hasMore"] == json!(false) {
            assert_eq!(page.body["nextCursor"], Value::Null);
            return names;
        }
        cursor = Some(page.body["nextCursor"].as_str().unwrap().to_owned());
    }
    panic!("catalog pagination did not terminate");
}

/// Test double for a content-restricted principal: keeps the real policy
/// decision (allowed or not) and only marks it restricted, so the catalog and
/// capability mapping of `limited` access is observed without a policy root.
struct Restricting {
    inner: PgPolicyAuthorizer,
    principal: layrs_sync::v3::PrincipalId,
}
#[async_trait::async_trait]
impl PolicyAuthorizer for Restricting {
    async fn authorize(&self, check: &AuthorizationCheck) -> V3StoreResult<AuthorizationDecision> {
        let mut decision = self.inner.authorize(check).await?;
        if check.principal.principal_id == self.principal {
            decision.content_restricted = true;
        }
        Ok(decision)
    }
}

fn flags(capabilities: &Value) -> BTreeMap<String, bool> {
    capabilities["capabilities"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.as_bool().unwrap()))
        .collect()
}

#[tokio::test]
#[ignore = "requires explicit isolated LAYRS_TEST_DATABASE_URL"]
async fn catalog_lists_only_openable_spaces_and_capabilities_follow_handler_checks() {
    let server = Installation::new("catalog", &[]).await;
    let (pool, maintenance) = (&server.pool, &server.maintenance);
    let repo = server.repository().await;
    let router = server.router(&repo);
    let alice = Account::new(&router, server.bootstrap().await);
    let bob = server.account(&alice, "Bob").await;
    let carol = server.account(&alice, "Carol").await;
    let dave = server.account(&alice, "Dave").await;

    // whoami: display name, kind and the shared instance-administrator rule.
    let me = alice.get("/v3/auth/whoami").await.ok();
    assert_eq!(me["display_name"], "Alice");
    assert_eq!(me["kind"], "bootstrap_admin");
    assert_eq!(me["instance_administrator"], true);
    let me = bob.get("/v3/auth/whoami").await.ok();
    assert_eq!(me["kind"], "account");
    assert_eq!(me["instance_administrator"], false);

    let provision = |context: PrincipalContext, workspace: &str, slug: &str, name: &str| {
        let repo = repo.clone();
        let request = ProvisionSpaceRequest {
            context_id: None,
            workspace_slug: workspace.into(),
            space_slug: slug.into(),
            name: name.into(),
            initial_layer: None,
        };
        async move {
            repo.provision_space(&context, &request)
                .await
                .unwrap()
                .space_id
        }
    };
    let alice_context = server.principal(&alice.principal_id).await;
    let bob_context = server.principal(&bob.principal_id).await;
    let zeta = provision(alice_context.clone(), "acme", "zeta", "Zeta site").await;
    let alpha = provision(alice_context.clone(), "acme", "alpha", "Alpha app").await;
    let beta = provision(alice_context.clone(), "acme", "beta", "beta docs").await;
    let hidden = provision(alice_context.clone(), "acme", "hidden", "Hidden lab").await;
    let homonym = provision(alice_context.clone(), "acme", "alpha-2", "alpha app").await;
    let notes = provision(bob_context, "bob-notes", "notes", "Bob notes").await;

    // Direct grant: Bob becomes a member of Alpha only (and thus of the acme
    // Workspace, which must not reveal its other Spaces).
    alice
        .post(
            &format!("/v3/spaces/{alpha}/members"),
            json!({"principalId":bob.principal_id,"role":"member"}),
        )
        .await
        .ok();
    // Team grant: Carol holds a plain Workspace membership (explicit fixture,
    // as Teams never create one) and reaches beta docs through a Team only.
    sqlx::query("INSERT INTO workspace_memberships(workspace_id,principal_id,role,state) SELECT workspace_id,$2,'member','active' FROM spaces WHERE space_id=$1")
        .bind(beta.as_str())
        .bind(carol.principal_id.as_str())
        .execute(maintenance)
        .await
        .unwrap();
    assert!(catalog_names(&carol, 10).await.is_empty());
    let team = alice
        .post(&format!("/v3/spaces/{beta}/teams"), json!({"idempotencyKey":"catalog-team-create-0001","expectedVersion":0,"name":"Docs","role":"member","memberPrincipalIds":[carol.principal_id]}))
        .await
        .ok();
    let team_id = team["team"]["teamId"].as_str().unwrap().to_owned();

    // Owner: every acme Space, sorted by case-folded name then id, never the
    // Workspace of another owner, whatever the page size.
    let mut expected = vec!["Alpha app", "alpha app"];
    let ids = [alpha.as_str(), homonym.as_str()];
    if ids[0] > ids[1] {
        expected.swap(0, 1);
    }
    expected.extend(["beta docs", "Hidden lab", "Zeta site"]);
    for limit in [1, 2, 5, 100] {
        assert_eq!(
            catalog_names(&alice, limit).await,
            expected,
            "limit {limit}"
        );
    }
    let first = alice.get("/v3/spaces?limit=2").await.ok();
    let entry = &first["spaces"][0];
    assert!(
        entry["workspace"]["slug"]
            .as_str()
            .unwrap()
            .starts_with("company-")
    );
    assert_eq!(entry["workspaceRole"], "owner");
    assert_eq!(entry["access"], "full");
    assert_eq!(
        entry["lastActivityAt"],
        Value::Null,
        "no event was accepted yet"
    );
    let default_page = alice.get("/v3/spaces").await.ok();
    assert_eq!(default_page["spaces"].as_array().unwrap().len(), 5);
    assert_eq!(default_page["hasMore"], false);

    // Direct access, access through a Team, no access.
    assert_eq!(catalog_names(&bob, 1).await, ["Alpha app", "Bob notes"]);
    let bob_page = bob.get("/v3/spaces").await.ok();
    let roles: Vec<_> = bob_page["spaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|space| (space["spaceId"].clone(), space["workspaceRole"].clone()))
        .collect();
    assert_eq!(
        roles,
        [
            (json!(alpha), json!("member")),
            (json!(notes), json!("member"))
        ]
    );
    assert_eq!(catalog_names(&carol, 1).await, ["beta docs"]);
    let carol_page = carol.get("/v3/spaces?limit=1").await.ok();
    assert_eq!(
        carol_page["hasMore"], false,
        "hidden acme Spaces are not hinted"
    );
    assert!(catalog_names(&dave, 3).await.is_empty());

    // Cursors: opaque, bound to their principal and listing, bounded limits.
    let cursor = first["nextCursor"].as_str().unwrap();
    assert!(!cursor.contains("beta"));
    let reused = bob
        .get(&format!("/v3/spaces?limit=2&cursor={cursor}"))
        .await;
    assert_eq!(reused.status, StatusCode::BAD_REQUEST);
    assert_eq!(reused.body["error"]["code"], "invalid_cursor");
    let mut tampered = cursor.to_owned();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    for path in [
        format!("/v3/spaces?cursor={tampered}"),
        "/v3/spaces?cursor=".to_owned(),
        format!(
            "/v3/spaces?cursor={}",
            "A".repeat(SEALED_CURSOR_MAX_CHARS + 4)
        ),
    ] {
        let refused = alice.get(&path).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(refused.body["error"]["code"], "invalid_cursor", "{path}");
    }
    for (path, code) in [
        ("/v3/spaces?limit=0", "limit_exceeded"),
        ("/v3/spaces?limit=101", "limit_exceeded"),
        ("/v3/spaces?limit=many", "invalid_descriptor"),
        ("/v3/spaces?offset=2", "invalid_descriptor"),
    ] {
        let refused = alice.get(path).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(refused.body["error"]["code"], code, "{path}");
    }
    assert_eq!(
        Api::anonymous(&router).get("/v3/spaces").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        alice
            .with_token(&random_secret())
            .get("/v3/spaces")
            .await
            .status,
        StatusCode::FORBIDDEN
    );

    // Capabilities: owner, direct member, Team member, outsider.
    let owner = alice
        .get(&format!("/v3/spaces/{alpha}/capabilities"))
        .await
        .ok();
    assert_eq!(owner["schemaVersion"], "layrs.space-capabilities.v1");
    assert_eq!(owner["spaceId"], json!(alpha));
    assert_eq!(owner["access"], "full");
    assert!(owner["authorizationEpoch"].as_u64().unwrap() >= 1);
    let owner_flags = flags(&owner);
    assert_eq!(owner_flags.len(), 22);
    for (name, value) in &owner_flags {
        assert_eq!(*value, name != "runProofs", "owner {name}");
    }
    let member_expected = |name: &str| {
        !matches!(
            name,
            "manageMembers"
                | "manageTeams"
                | "manageInvitations"
                | "managePolicy"
                | "manageWebhooks"
                | "configureProtection"
                | "publishReleases"
                | "revokeReleases"
                | "runProofs"
        )
    };
    for (api, space) in [(&bob, &alpha), (&carol, &beta)] {
        let response = api.get(&format!("/v3/spaces/{space}/capabilities")).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.body);
        assert_eq!(response.headers["cache-control"], "no-store");
        assert_eq!(flags(&response.body).len(), owner_flags.len());
        for (name, value) in flags(&response.body) {
            assert_eq!(value, member_expected(&name), "member {name}");
        }
    }
    // Hints never exceed the guarded endpoints: a member is refused team
    // management, exactly as `manageTeams=false` announced.
    bob.get(&format!("/v3/spaces/{alpha}/teams/eligible-members"))
        .await
        .expect(StatusCode::FORBIDDEN);
    let missing = SpaceId::parse(format!("space:{}", "0".repeat(64))).unwrap();
    let absent = dave
        .get(&format!("/v3/spaces/{missing}/capabilities"))
        .await;
    assert_eq!(absent.status, StatusCode::NOT_FOUND);
    for (api, space) in [
        (&dave, &alpha),
        (&bob, &hidden),
        (&carol, &zeta),
        (&alice, &notes),
    ] {
        let refused = api.get(&format!("/v3/spaces/{space}/capabilities")).await;
        assert_eq!(refused.status, absent.status, "{space}");
        assert_eq!(refused.body, absent.body, "no existence oracle for {space}");
    }

    // Limited (content-restricted) access: listed as limited without activity
    // time; whole-Space collaboration flags drop, path-scoped ones remain.
    let restricted_repo = PgV3Repository::new(
        pool.clone(),
        repo.cas().clone(),
        CapabilityCodec::new(&server.config.signing_key).unwrap(),
        Arc::new(Restricting {
            inner: PgPolicyAuthorizer::new(pool.clone(), repo.cas().clone()),
            principal: bob.principal_id.clone(),
        }),
    );
    let restricted = server.collaboration(&restricted_repo);
    let limited = bob.on(&restricted).get("/v3/spaces").await.ok();
    assert_eq!(limited["spaces"][0]["spaceId"], json!(alpha));
    assert_eq!(limited["spaces"][0]["access"], "limited");
    assert_eq!(limited["spaces"][0]["lastActivityAt"], Value::Null);
    let limited = bob
        .on(&restricted)
        .get(&format!("/v3/spaces/{alpha}/capabilities"))
        .await
        .ok();
    assert_eq!(limited["access"], "limited");
    assert_eq!(flags(&limited).len(), owner_flags.len());
    for (name, value) in flags(&limited) {
        let scoped = matches!(
            name.as_str(),
            "open"
                | "browseFiles"
                | "readScopedReviews"
                | "proposeScopedReviews"
                | "decideScopedReviews"
                | "integrateScopedReviews"
        );
        assert_eq!(value, scoped, "limited {name}");
    }
    assert_eq!(
        alice.on(&restricted).get("/v3/spaces").await.ok()["spaces"][0]["access"],
        "full"
    );

    // Revocation between list and open: the listed Space no longer opens,
    // disappears from the next page and loses its capability summary at once.
    let listed = bob.get("/v3/spaces?limit=1").await.ok();
    assert_eq!(listed["spaces"][0]["spaceId"], json!(alpha));
    let bootstrap = format!("/v3/spaces/{alpha}/bootstrap");
    bob.get(&bootstrap).await.expect(StatusCode::OK);
    alice
        .post(
            &format!("/v3/spaces/{alpha}/members"),
            json!({"principalId":bob.principal_id,"role":"revoked"}),
        )
        .await
        .ok();
    assert_ne!(bob.get(&bootstrap).await.status, StatusCode::OK);
    bob.get(&format!("/v3/spaces/{alpha}/capabilities"))
        .await
        .expect(StatusCode::NOT_FOUND);
    let resumed = bob
        .get(&format!(
            "/v3/spaces?limit=1&cursor={}",
            listed["nextCursor"].as_str().unwrap()
        ))
        .await
        .ok();
    assert_eq!(resumed["spaces"][0]["name"], "Bob notes");
    assert_eq!(catalog_names(&bob, 5).await, ["Bob notes"]);

    // Removing the only Team grant hides the Space the same way.
    alice
        .put(&format!("/v3/spaces/{beta}/teams/{team_id}"), json!({"idempotencyKey":"catalog-team-empty-0001","expectedVersion":1,"name":"Docs","role":"member","memberPrincipalIds":[]}))
        .await
        .ok();
    assert!(catalog_names(&carol, 10).await.is_empty());
    carol
        .get(&format!("/v3/spaces/{beta}/capabilities"))
        .await
        .expect(StatusCode::NOT_FOUND);

    // Bounded scan: a hidden stretch longer than one request's evaluation
    // budget yields an empty page with a sealed cursor that still progresses.
    let erin = server.account(&alice, "Erin").await;
    for index in 0..260 {
        provision(
            alice_context.clone(),
            "bulk",
            &format!("bulk-{index:03}"),
            &format!("Bulk {index:03}"),
        )
        .await;
    }
    let visible = provision(alice_context.clone(), "bulk", "visible", "Zz visible").await;
    alice
        .post(
            &format!("/v3/spaces/{visible}/members"),
            json!({"principalId":erin.principal_id,"role":"member"}),
        )
        .await
        .ok();
    let scanned = erin.get("/v3/spaces?limit=5").await.ok();
    assert_eq!(scanned["spaces"], json!([]));
    assert_eq!(scanned["hasMore"], true);
    let cursor = scanned["nextCursor"].as_str().unwrap();
    assert!(!cursor.to_ascii_lowercase().contains("bulk"));
    let found = erin
        .get(&format!("/v3/spaces?limit=5&cursor={cursor}"))
        .await
        .ok();
    assert_eq!(found["spaces"][0]["name"], "Zz visible");
    assert_eq!(found["hasMore"], false);

    // A suspended Workspace membership hides every Space of that Workspace
    // even though policy grants remain.
    sqlx::query("UPDATE workspace_memberships SET state='suspended' WHERE principal_id=$1 AND workspace_id=(SELECT workspace_id FROM spaces WHERE space_id=$2)")
        .bind(alice.principal_id.as_str())
        .bind(alpha.as_str())
        .execute(maintenance)
        .await
        .unwrap();
    assert_eq!(
        alice.get("/v3/spaces").await.status,
        StatusCode::FORBIDDEN,
        "a suspended sole company membership hides its catalog"
    );

    // Company members may create their own projects, while auditors cannot.
    // Retrying the same request returns the same ready project.
    let bob_workspaces = bob.get("/v3/workspaces").await.ok();
    assert_eq!(bob_workspaces["canCreateOrganisation"], false);
    assert!(
        bob_workspaces["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["slug"]
                .as_str()
                .is_some_and(|slug| slug.starts_with("company-"))
                && item["role"] == "member")
    );
    let acme_id: String = sqlx::query_scalar("SELECT workspace_id FROM spaces WHERE space_id=$1")
        .bind(alpha.as_str())
        .fetch_one(maintenance)
        .await
        .unwrap();
    let existing_request =
        json!({"workspaceId":acme_id,"spaceSlug":"web-created","name":"Web created"});
    sqlx::query(
        "UPDATE workspace_memberships SET role='auditor' WHERE workspace_id=$1 AND principal_id=$2",
    )
    .bind(&acme_id)
    .bind(bob.principal_id.as_str())
    .execute(maintenance)
    .await
    .unwrap();
    bob.post("/v3/projects", existing_request.clone())
        .await
        .expect(StatusCode::FORBIDDEN);
    sqlx::query(
        "UPDATE workspace_memberships SET role='member' WHERE workspace_id=$1 AND principal_id=$2",
    )
    .bind(&acme_id)
    .bind(bob.principal_id.as_str())
    .execute(maintenance)
    .await
    .unwrap();
    let listed = bob.get("/v3/workspaces").await.ok();
    assert!(
        listed["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["workspaceId"] == acme_id && item["role"] == "member")
    );
    let created = bob
        .post("/v3/projects", existing_request.clone())
        .await
        .ok();
    assert_eq!(
        bob.post("/v3/projects", existing_request).await.ok(),
        created
    );
    assert_eq!(
        bob.get(&format!(
            "/v3/spaces/{}/bootstrap",
            created["spaceId"].as_str().unwrap()
        ))
        .await
        .ok()["spaceId"],
        created["spaceId"]
    );
    bob.post(
        "/v3/projects",
        json!({"workspaceId":acme_id,"spaceSlug":"web-created","name":"Different"}),
    )
    .await
    .expect(StatusCode::BAD_REQUEST);
    sqlx::query("UPDATE workspace_memberships SET state='suspended' WHERE workspace_id=$1 AND principal_id=$2")
        .bind(&acme_id).bind(bob.principal_id.as_str()).execute(maintenance).await.unwrap();
    bob.post(
        "/v3/projects",
        json!({"workspaceId":acme_id,"spaceSlug":"blocked","name":"Blocked"}),
    )
    .await
    .expect(StatusCode::FORBIDDEN);
    let new_organisation = json!({"workspaceSlug":"erin-web","workspaceName":"Erin Web","spaceSlug":"first","name":"First project"});
    assert_eq!(
        erin.post("/v3/projects", new_organisation).await.status,
        StatusCode::BAD_REQUEST,
        "inline organisation creation is disabled"
    );
    let first_request = json!({"spaceSlug":"first","name":"First project"});
    let first = erin.post("/v3/projects", first_request.clone()).await.ok();
    assert_eq!(erin.post("/v3/projects", first_request).await.ok(), first);
    erin.post("/v3/projects", json!({"workspaceSlug":"erin-web","workspaceName":"Other name","spaceSlug":"second","name":"Second project"})).await.expect(StatusCode::BAD_REQUEST);
    assert_eq!(
        erin.get(&format!(
            "/v3/spaces/{}/bootstrap",
            first["spaceId"].as_str().unwrap()
        ))
        .await
        .ok()["spaceId"],
        first["spaceId"]
    );

    let lens_catalog = erin.get("/v3/lenses/catalog").await.ok();
    let items = lens_catalog
        .as_array()
        .or_else(|| lens_catalog["items"].as_array())
        .unwrap();
    let text_lens = items
        .iter()
        .find(|item| {
            item["manifest"]["analyzer"]["fileExtensions"]
                .as_array()
                .is_some_and(|extensions| extensions.iter().any(|extension| extension == "txt"))
        })
        .expect("installed text Lens");
    let lens_id = text_lens["pin"]["lensId"].as_str().unwrap();
    let configured_request = json!({
        "workspaceId": first["workspaceId"], "spaceSlug":"with-text", "name":"With Text",
        "lensConfiguration":{"pins":[text_lens["pin"].clone()],"associations":[{"extension":".txt","lensId":lens_id}]}
    });
    let configured = erin
        .post("/v3/projects", configured_request.clone())
        .await
        .ok();
    assert_eq!(
        erin.post("/v3/projects", configured_request.clone())
            .await
            .ok(),
        configured
    );
    let pinned = erin
        .get(&format!(
            "/v3/spaces/{}/lenses",
            configured["spaceId"].as_str().unwrap()
        ))
        .await
        .ok();
    assert_eq!(pinned["revision"], 1);
    assert_eq!(pinned["pins"], json!([text_lens["pin"].clone()]));
    assert_eq!(
        pinned["associations"],
        configured_request["lensConfiguration"]["associations"]
    );
    let different_config = json!({
        "workspaceId": first["workspaceId"], "spaceSlug":"with-text", "name":"With Text",
        "lensConfiguration":{"pins":[],"associations":[]}
    });
    erin.post("/v3/projects", different_config)
        .await
        .expect(StatusCode::BAD_REQUEST);

    let project = configured["spaceId"].as_str().unwrap();
    let text_pin = text_lens["pin"].clone();
    let artifact = format!(
        "/v3/spaces/{project}/lenses/{}/{}/{}",
        text_pin["lensId"].as_str().unwrap(),
        text_pin["version"].as_str().unwrap(),
        text_pin["digest"].as_str().unwrap()
    );
    let typed_text_pin: layrs_lens_sdk::LensPin = serde_json::from_value(text_pin.clone()).unwrap();
    let erin_context = server.principal(&erin.principal_id).await;
    let direct_packet = PgCollaborationStore::new(repo.clone())
        .fetch_lens_packet(
            &erin_context,
            &SpaceId::parse(project.to_owned()).unwrap(),
            &typed_text_pin,
        )
        .await;
    assert!(
        direct_packet.is_ok(),
        "direct Lens packet fetch: {:?}",
        direct_packet.err()
    );
    assert_eq!(
        erin.get(&artifact).await.ok()["manifest"]["id"],
        text_pin["lensId"]
    );
    bob.get(&artifact).await.expect(StatusCode::NOT_FOUND);
    erin.get("/v3/lenses").await.expect(StatusCode::FORBIDDEN);
    assert!(
        text_lens.get("usageCount").is_none(),
        "public catalog must not reveal other projects' usage"
    );
    let admin_lenses = alice.get("/v3/lenses").await.ok();
    assert_eq!(admin_lenses["errors"], json!([]));
    assert!(
        admin_lenses["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["pin"] == text_pin && item["usageCount"] == 1)
    );

    let mut example: Value = serde_json::from_str(include_str!(
        "../../../deploy/lenses/example-markdown.layrslens.json"
    ))
    .unwrap();
    example["approveUnsigned"] = json!(false);
    alice
        .post("/v3/lenses", example.clone())
        .await
        .expect(StatusCode::BAD_REQUEST);
    example["approveUnsigned"] = json!(true);
    let installed = alice.post("/v3/lenses", example).await.ok();
    assert_eq!(installed["state"], "active");
    assert_eq!(installed["source"], "installed");

    let config_path = format!("/v3/spaces/{project}/lenses");
    let updated = erin
        .put(
            &config_path,
            json!({
                "expectedRevision":1,"pins":[text_pin.clone(),installed["pin"].clone()],
                "associations":[{"extension":".txt","lensId":lens_id}]
            }),
        )
        .await
        .ok();
    assert_eq!(updated["revision"], 2);
    erin.put(
        &config_path,
        json!({
            "expectedRevision":1,"pins":[],"associations":[]
        }),
    )
    .await
    .expect(StatusCode::CONFLICT);
    bob.put(
        &config_path,
        json!({
            "expectedRevision":2,"pins":[],"associations":[]
        }),
    )
    .await
    .expect(StatusCode::FORBIDDEN);

    let state_path = format!(
        "/v3/lenses/{}/{}/{}",
        text_pin["lensId"].as_str().unwrap(),
        text_pin["version"].as_str().unwrap(),
        text_pin["digest"].as_str().unwrap()
    );
    let retired = alice
        .post(&format!("{state_path}/retire"), Value::Null)
        .await
        .ok();
    assert_eq!(retired["state"], "retired");
    assert_eq!(
        erin.get(&artifact).await.ok()["manifest"]["id"],
        text_pin["lensId"]
    );
    assert!(
        erin.get(&config_path).await.ok()["availableCatalog"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["pin"] == text_pin && item["available"] == true)
    );
    let revoked = alice
        .post(&format!("{state_path}/revoke"), Value::Null)
        .await
        .ok();
    assert_eq!(revoked["state"], "revoked");
    erin.get(&artifact).await.expect(StatusCode::NOT_FOUND);
    assert!(
        erin.get(&config_path).await.ok()["availableCatalog"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["pin"] == text_pin && item["available"] == false)
    );
    let unpinned = erin
        .put(
            &config_path,
            json!({
                "expectedRevision":2,"pins":[installed["pin"].clone()],"associations":[]
            }),
        )
        .await
        .ok();
    assert_eq!(unpinned["revision"], 3);
    let historical: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM layrs_collaboration.space_lens_history WHERE space_id=$1 AND lens_id=$2 AND version=$3 AND digest=$4)")
        .bind(project).bind(text_pin["lensId"].as_str().unwrap()).bind(text_pin["version"].as_str().unwrap()).bind(text_pin["digest"].as_str().unwrap())
        .fetch_one(pool).await.unwrap();
    assert!(historical, "removed pin keeps its authorization history");
    erin.put(
        &config_path,
        json!({
            "expectedRevision":3,"pins":[text_pin],"associations":[]
        }),
    )
    .await
    .expect(StatusCode::BAD_REQUEST);

    // A pre-catalogue client may only submit its old built-in execution pin
    // while this project has no explicit configuration. An empty configuration
    // is a decision to disable lenses, not an invitation to use legacy pins.
    let legacy_space = SpaceId::parse(first["spaceId"].as_str().unwrap()).unwrap();
    let configured_space = SpaceId::parse(configured["spaceId"].as_str().unwrap()).unwrap();
    assert!(repo.validate_legacy_execution(&legacy_space).await.is_ok());
    assert!(
        repo.validate_legacy_execution(&configured_space)
            .await
            .is_err()
    );
    let empty = erin
        .put(
            &format!("/v3/spaces/{legacy_space}/lenses"),
            json!({"expectedRevision":0,"pins":[],"associations":[]}),
        )
        .await
        .ok();
    assert_eq!(empty["pins"], json!([]));
    assert!(repo.validate_legacy_execution(&legacy_space).await.is_err());
    // The prepare observation above was valid. Commit must observe the new
    // explicit configuration under the same Space lock used by configuration.
    let mut admission = pool.begin().await.unwrap();
    sqlx::query("SELECT space_id FROM spaces WHERE space_id=$1 FOR UPDATE")
        .bind(legacy_space.as_str())
        .fetch_one(&mut *admission)
        .await
        .unwrap();
    assert!(
        repo.validate_legacy_execution_in(&mut admission, &legacy_space)
            .await
            .is_err()
    );
    admission.rollback().await.unwrap();

    server.close().await;
}
