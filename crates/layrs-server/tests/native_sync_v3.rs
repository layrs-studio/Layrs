//! Real PostgreSQL + filesystem CAS + password identity + policy + V3 facade.
#[path = "support/backup_drill.rs"]
mod backup_drill;
#[path = "support/built_project.rs"]
mod built_project;
#[path = "support/client_observations.rs"]
mod client_observations;
#[path = "support/collaboration_drill.rs"]
mod collaboration_drill;
#[path = "support/history_pages.rs"]
mod history_pages;
#[path = "support/installation.rs"]
mod installation;
#[path = "support/large_merge_drill.rs"]
mod large_merge_drill;
#[path = "support/published_observations.rs"]
mod published_observations;
#[path = "support/readers_drill.rs"]
mod readers_drill;
#[path = "support/step_closure_drill.rs"]
mod step_closure_drill;
#[path = "support/webhook_drill.rs"]
mod webhook_drill;
#[path = "support/wide_drill.rs"]
mod wide_drill;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use installation::{Account, Installation, api::Api, new_space, rows_read};
use layrs_core::scm::*;
use layrs_server::v3::*;
use layrs_store_server::v3::{
    CreateOrganisationRequest, OrganisationModeSettings, PgV3Repository,
    UpdateOrganisationModeRequest,
};
use layrs_sync::v3::*;
use std::sync::Arc;

fn object_id(value: &str) -> ObjectId {
    ObjectId::parse(value).unwrap()
}
fn mode_update(
    settings: &OrganisationModeSettings,
    multi: bool,
    primary: &str,
) -> UpdateOrganisationModeRequest {
    UpdateOrganisationModeRequest {
        expected_revision: settings.revision,
        expected_state_token: settings.state_token.clone(),
        multi_organisation_enabled: multi,
        primary_organisation_id: primary.into(),
        confirm_danger: !multi,
    }
}
fn descriptor(kind: ObjectKind, id: &str, bytes: &[u8]) -> ObjectDescriptor {
    ObjectDescriptor {
        kind,
        object_id: object_id(id),
        canonical_byte_len: bytes.len() as u64,
        encoded_byte_len: bytes.len() as u64,
        compression: Compression::Identity,
    }
}
async fn upload(
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
    space: &SpaceId,
    kind: ObjectKind,
    id: &str,
    bytes: Vec<u8>,
    label: &str,
) {
    let plan = facade
        .object_plan(
            principal,
            ObjectPlanRequest {
                protocol: SyncV3Protocol::V3,
                message_type: ObjectPlanRequestType::Request,
                space_id: space.clone(),
                client_id: ClientId::parse("client:desktop-a").unwrap(),
                request_id: RequestId::parse(format!("request:{label}")).unwrap(),
                objects: vec![descriptor(kind, id, &bytes)],
            },
        )
        .await
        .unwrap();
    assert_eq!(plan.missing_objects.len(), 1);
    let capability = &plan.upload_capabilities[0];
    let length = bytes.len() as u64;
    facade
        .upload(
            &capability.token,
            length,
            Box::pin(stream::once(async move { Ok(Bytes::from(bytes)) })),
        )
        .await
        .unwrap();
}
fn request(
    bootstrap: &SpaceBootstrap,
    step: &Step,
    key: &str,
    mode: LayerMutationMode,
) -> SyncTransactionRequest {
    let layer = bootstrap.layers[0].record.id().clone();
    let view = RepositoryView::new(
        bootstrap.space_id.clone(),
        vec![LayerHeadSet::new(layer.clone(), vec![step.id().clone()]).unwrap()],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let mut request = SyncTransactionRequest {
        protocol: SyncV3Protocol::V3,
        message_type: TransactionRequestType::Request,
        space_id: bootstrap.space_id.clone(),
        client_id: ClientId::parse("client:desktop-a").unwrap(),
        idempotency_key: IdempotencyKey::parse(format!("idempotency-{key}-00000000")).unwrap(),
        request_digest: object_id(&format!("blake3:{}", "0".repeat(64))),
        known_event_cursor: Some(bootstrap.watermark_cursor.clone()),
        steps: vec![step.clone()],
        observations: vec![],
        products: vec![],
        view_mutation: Some(RepositoryViewMutation {
            mutation_id: MutationId::parse(format!("mutation:{key}")).unwrap(),
            expected_current_view_id: bootstrap.current_repository_view.repository_view_id.clone(),
            expected_generation: bootstrap.current_repository_view_generation,
            proposed_view: ProposedRepositoryView::Inline { view },
            layer_mutations: vec![LayerMutationIntent {
                layer_id: layer,
                mode,
                decision_product_object_id: None,
            }],
            expected_policy_version_object_ids: captured_policy_version_object_ids(
                &bootstrap.current_policy_set.record,
            )
            .unwrap(),
        }),
        policy_root_mutation: None,
    };
    request.request_digest = request.computed_request_digest().unwrap();
    request
}

#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL disposable PostgreSQL administrator endpoint"]
async fn real_service_provision_upload_advance_replay_concurrency_fetch_and_revoke() {
    let server = Installation::new("sync", &[]).await;
    let (pool, maintenance) = (&server.pool, &server.maintenance);
    let repository = server.repository().await;
    let facade = server.facade(&repository);
    let alice = Account::new(&server.router(&repository), server.bootstrap().await);
    let principal = facade.authenticate_bearer(alice.token()).await.unwrap();
    let create = || new_space("team", "project", "Project");
    let provisioned = facade.provision_space(&principal, create()).await.unwrap();
    assert_eq!(
        facade
            .provision_space(&principal, create())
            .await
            .unwrap()
            .space_id,
        provisioned.space_id
    );
    let initial = facade
        .bootstrap(&principal, &provisioned.space_id)
        .await
        .unwrap();
    initial.validate_v3().unwrap();
    let chunk = Chunk::new(b"first project file".to_vec()).unwrap();
    let manifest =
        FileManifest::from_chunks(ChunkingDescriptor::single(), std::slice::from_ref(&chunk))
            .unwrap();
    let subtree = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("readme.txt").unwrap(),
        TreeEntryTarget::file(manifest.file_id().clone()),
        false,
    )])
    .unwrap();
    let tree = Tree::new(vec![TreeEntry::new(
        RepoPathComponent::parse("docs").unwrap(),
        TreeEntryTarget::tree(subtree.id().clone()),
        false,
    )])
    .unwrap();
    upload(
        &facade,
        &principal,
        &initial.space_id,
        ObjectKind::Chunk,
        chunk.id().as_str(),
        chunk.bytes().to_vec(),
        "chunk",
    )
    .await;
    upload(
        &facade,
        &principal,
        &initial.space_id,
        ObjectKind::FileManifest,
        manifest.id().as_str(),
        serde_jcs::to_vec(&manifest).unwrap(),
        "manifest",
    )
    .await;
    upload(
        &facade,
        &principal,
        &initial.space_id,
        ObjectKind::Tree,
        subtree.id().as_str(),
        serde_jcs::to_vec(&subtree).unwrap(),
        "subtree",
    )
    .await;
    upload(
        &facade,
        &principal,
        &initial.space_id,
        ObjectKind::Tree,
        tree.id().as_str(),
        serde_jcs::to_vec(&tree).unwrap(),
        "tree",
    )
    .await;
    let first = Step::new(vec![], tree.id().clone()).unwrap();
    let first_request = request(&initial, &first, "first", LayerMutationMode::Advance);
    let first_receipt = facade
        .transact(&principal, first_request.clone())
        .await
        .unwrap();
    assert_eq!(first_receipt.receipt().status, ReceiptStatus::Applied);
    let bytes = first_receipt.into_canonical_jcs();
    assert_eq!(
        facade
            .transact(&principal, first_request.clone())
            .await
            .unwrap()
            .into_canonical_jcs(),
        bytes
    );
    let mut different = first_request.clone();
    different.known_event_cursor = None;
    different.request_digest = different.computed_request_digest().unwrap();
    assert!(matches!(
        facade.transact(&principal, different).await,
        Err(V3ServiceError::IdempotencyDigestMismatch)
    ));
    // A cursor of another server is refused for good: only a receipt lets the
    // client leave its request.
    let mut foreign = request(&initial, &first, "foreign", LayerMutationMode::Advance);
    foreign.known_event_cursor = Some(Cursor::parse("foreign.cursor").unwrap());
    foreign.request_digest = foreign.computed_request_digest().unwrap();
    // However many members the organisation has.
    for statement in [
        "INSERT INTO principals(principal_id,actor_id,deployment_id,principal_kind,subject_digest,display_name) SELECT 'principal:crowd-'||n,'actor:crowd-'||n,deployment_id,'account','crowd-'||n,'Crowd' FROM deployments,generate_series(1,300) n",
        "INSERT INTO workspace_memberships(workspace_id,principal_id,role) SELECT workspace_id,principal_id,'member' FROM spaces,principals WHERE principal_id LIKE 'principal:crowd-%'",
    ] {
        sqlx::query(statement).execute(maintenance).await.unwrap();
    }
    let refused = facade.transact(&principal, foreign).await.unwrap();
    for table in ["workspace_memberships", "principals"] {
        let crowd = format!("DELETE FROM {table} WHERE principal_id LIKE 'principal:crowd-%'");
        sqlx::query(&crowd).execute(maintenance).await.unwrap();
    }
    assert_eq!(refused.receipt().status, ReceiptStatus::Rejected);
    assert_eq!(
        refused.receipt().rejections[0].code,
        RejectionCode::AuthorizationEpochChanged
    );
    let base = facade
        .bootstrap(&principal, &initial.space_id)
        .await
        .unwrap();
    let mut branches = vec![];
    for label in ["left", "right"] {
        let symlink = Symlink::new(format!("{label}.txt")).unwrap();
        let tree = Tree::new(vec![TreeEntry::new(
            RepoPathComponent::parse("link").unwrap(),
            TreeEntryTarget::symlink(symlink.id().clone()),
            false,
        )])
        .unwrap();
        upload(
            &facade,
            &principal,
            &initial.space_id,
            ObjectKind::Symlink,
            symlink.id().as_str(),
            serde_jcs::to_vec(&symlink).unwrap(),
            &format!("{label}-symlink"),
        )
        .await;
        upload(
            &facade,
            &principal,
            &initial.space_id,
            ObjectKind::Tree,
            tree.id().as_str(),
            serde_jcs::to_vec(&tree).unwrap(),
            label,
        )
        .await;
        branches.push(Step::new(vec![first.id().clone()], tree.id().clone()).unwrap());
    }
    let left = request(&base, &branches[0], "left", LayerMutationMode::Advance);
    let right = request(&base, &branches[1], "right", LayerMutationMode::Advance);
    let (a, b) = tokio::join!(
        facade.transact(&principal, left.clone()),
        facade.transact(&principal, right.clone())
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_ne!(a.receipt().status, b.receipt().status);
    let loser = if a.receipt().status == ReceiptStatus::Rejected {
        &branches[0]
    } else {
        &branches[1]
    };
    let winner = if a.receipt().status == ReceiptStatus::Applied {
        &branches[0]
    } else {
        &branches[1]
    };
    let history_page =
        history_pages::page(&facade, &principal, &initial.space_id, winner.id(), None, 1).await;
    assert_eq!(history_page.steps[0].id(), winner.id());
    let history_cursor = history_page.next.unwrap();
    let merged = facade
        .transact(
            &principal,
            request(&base, loser, "integrate", LayerMutationMode::Integrate),
        )
        .await
        .unwrap();
    assert_eq!(merged.receipt().status, ReceiptStatus::Applied);
    let final_state = facade
        .bootstrap(&principal, &initial.space_id)
        .await
        .unwrap();
    assert_eq!(final_state.layers[0].head_step_ids.len(), 2);
    assert_eq!(final_state.current_repository_view_generation, 3);
    history_pages::verify(
        &facade,
        &principal,
        &initial.space_id,
        winner.id(),
        first.id(),
        history_cursor,
    )
    .await;
    let fetch = facade
        .fetch_plan(
            &principal,
            FetchPlanRequest {
                protocol: SyncV3Protocol::V3,
                message_type: FetchPlanRequestType::Request,
                space_id: initial.space_id.clone(),
                client_id: ClientId::parse("client:desktop-b").unwrap(),
                request_id: RequestId::parse("request:file-fetch").unwrap(),
                claims: vec![FetchClaim::File {
                    file_id: manifest.file_id().clone(),
                    preferred_manifest_ids: vec![],
                    root: AuthorizationRoot::Step {
                        step_id: first.id().clone(),
                    },
                    repo_path: RepoPath::parse("docs/readme.txt").unwrap(),
                }],
                page_cursor: Nullable::null(),
                max_objects: 10,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        fetch.download_capabilities.len(),
        2,
        "{:?}",
        fetch.denied_claims
    );
    assert!(fetch.denied_claims.is_empty());
    for cap in &fetch.download_capabilities {
        let mut response = facade.download(&cap.token, None).await.unwrap();
        let mut received = vec![];
        while let Some(bytes) = response.body.next().await {
            received.extend_from_slice(&bytes.unwrap());
        }
        assert_eq!(received.len() as u64, cap.descriptor.encoded_byte_len);
    }
    // A previously issued download grant and a persisted transaction receipt
    // must stop working while their organisation is hidden, then resume when
    // the original mode is restored. The receipt is never rewritten.
    let admin_context = server.principal(&principal.principal_id).await;
    let settings = repository
        .organisation_mode_settings(&admin_context)
        .await
        .unwrap();
    let enabled = repository
        .update_organisation_mode(
            &admin_context,
            &mode_update(&settings, true, &provisioned.workspace_id),
        )
        .await
        .unwrap();
    assert!(enabled.multi_organisation_enabled);
    let secondary = repository
        .create_organisation(
            &admin_context,
            &CreateOrganisationRequest {
                slug: "temporary".into(),
                name: "Temporary".into(),
            },
        )
        .await
        .unwrap();
    let settings = repository
        .organisation_mode_settings(&admin_context)
        .await
        .unwrap();
    repository
        .update_organisation_mode(
            &admin_context,
            &mode_update(&settings, false, &secondary.id),
        )
        .await
        .unwrap();
    assert!(
        facade
            .bootstrap(&principal, &initial.space_id)
            .await
            .is_err()
    );
    assert!(
        facade
            .download(&fetch.download_capabilities[0].token, None)
            .await
            .is_err()
    );
    assert!(
        facade
            .transact(&principal, first_request.clone())
            .await
            .is_err()
    );
    let settings = repository
        .organisation_mode_settings(&admin_context)
        .await
        .unwrap();
    repository
        .update_organisation_mode(
            &admin_context,
            &mode_update(&settings, true, &provisioned.workspace_id),
        )
        .await
        .unwrap();
    assert!(
        facade
            .bootstrap(&principal, &initial.space_id)
            .await
            .is_ok()
    );
    assert!(
        facade
            .download(&fetch.download_capabilities[0].token, None)
            .await
            .is_ok()
    );
    assert_eq!(
        facade
            .transact(&principal, first_request.clone())
            .await
            .unwrap()
            .into_canonical_jcs(),
        bytes
    );
    let settings = repository
        .organisation_mode_settings(&admin_context)
        .await
        .unwrap();
    repository
        .update_organisation_mode(
            &admin_context,
            &mode_update(&settings, false, &provisioned.workspace_id),
        )
        .await
        .unwrap();
    let events = async |max_events| {
        let page = SpaceEventPageRequest {
            client_id: ClientId::parse("client:desktop-b").unwrap(),
            protocol: SyncV3Protocol::V3,
            message_type: EventPageRequestType::Request,
            space_id: initial.space_id.clone(),
            cursor: initial.watermark_cursor.clone(),
            max_events,
        };
        let read = rows_read(pool, &["policy_set_entries"]).await;
        let page = facade.events(&principal, page).await.unwrap();
        let read = rows_read(pool, &["policy_set_entries"]).await - read;
        (page.events.len(), read)
    };
    // The Policy is read once for a page, however many events it has.
    let (one, read) = events(1).await;
    assert_eq!(one, 1);
    assert_eq!(events(100).await, (6, read));
    published_observations::verify(
        &facade,
        &principal,
        &initial.space_id,
        winner.id(),
        first.id(),
        maintenance,
    )
    .await;
    client_observations::verify(&facade, &principal, &initial.space_id, winner, maintenance).await;
    collaboration_drill::run(&server, &repository, &alice, &facade, &principal, &first).await;
    webhook_drill::run(
        &server,
        repository,
        &alice,
        &provisioned.space_id,
        &provisioned.layer_id,
        &first,
    )
    .await;
    backup_drill::run(&server).await;
    client_observations::epoch_race(&facade, &principal, &initial.space_id, winner, maintenance)
        .await;
    sqlx::query("UPDATE workspace_memberships SET state='revoked' WHERE workspace_id=$1")
        .bind(&provisioned.workspace_id)
        .execute(pool)
        .await
        .unwrap();
    assert!(facade.transact(&principal, first_request).await.is_err());
    assert!(
        facade
            .step_history(
                &principal,
                &provisioned.space_id,
                layrs_store_server::v3::StepHistoryRequest {
                    filter: Default::default(),
                    path: None,
                    anchor: first.id().clone(),
                    cursor: None,
                    limit: 30
                }
            )
            .await
            .is_err()
    );
    assert!(
        facade
            .download(&fetch.download_capabilities[0].token, None)
            .await
            .is_err()
    );
    server.close().await;
}

/// The look-ahead of a path history never spends what its page may read.
#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL disposable PostgreSQL administrator endpoint"]
async fn a_short_path_history_page_over_large_trees_stays_within_its_limit() {
    let server = Installation::new("history", &[]).await;
    let repository = server.repository().await;
    let facade = server.facade(&repository);
    let alice = Account::new(&server.router(&repository), server.bootstrap().await);
    let principal = facade.authenticate_bearer(alice.token()).await.unwrap();
    let space = facade
        .provision_space(&principal, new_space("team", "project", "Project"))
        .await
        .unwrap()
        .space_id;
    let bootstrap = facade.bootstrap(&principal, &space).await.unwrap();
    let mut objects = vec![];
    let links = ["one", "two"].map(|target| Symlink::new(target.to_owned()).unwrap());
    for link in &links {
        let bytes = serde_jcs::to_vec(link).unwrap();
        objects.push((ObjectKind::Symlink, link.id().to_string(), bytes));
    }
    // 600 KiB, different in each Step.
    let mut tree = |step: usize, name: &str, target: TreeEntryTarget| {
        let entry = |name: String, target| {
            TreeEntry::new(RepoPathComponent::parse(name).unwrap(), target, false)
        };
        let filler = |n| {
            let name = format!("{step:03}-{n:04}-{}", "x".repeat(200));
            entry(name, TreeEntryTarget::symlink(links[0].id().clone()))
        };
        let mut entries: Vec<_> = (0..1_800).map(filler).collect();
        entries.push(entry(name.to_owned(), target));
        let tree = Tree::new(entries).unwrap();
        let bytes = serde_jcs::to_vec(&tree).unwrap();
        assert!((600 * 1024..1024 * 1024).contains(&bytes.len()));
        objects.push((ObjectKind::Tree, tree.id().to_string(), bytes));
        tree.id().clone()
    };
    let mut steps: Vec<Step> = vec![];
    for step in 0..64 {
        let link = TreeEntryTarget::symlink(links[step % 2].id().clone());
        let child = tree(step, "link", link);
        let root = tree(step, "docs", TreeEntryTarget::tree(child));
        let parents = steps.last().map(|parent| parent.id().clone());
        steps.push(Step::new(parents.into_iter().collect(), root).unwrap());
    }
    stream::iter(objects.into_iter().enumerate())
        .for_each_concurrent(8, |(n, (kind, id, bytes))| {
            let (facade, principal, space) = (&facade, &principal, &space);
            async move {
                let label = format!("large-{n}");
                upload(facade, principal, space, kind, &id, bytes, &label).await
            }
        })
        .await;
    let head = steps.last().unwrap().clone();
    let mut publication = request(&bootstrap, &head, "large", LayerMutationMode::Advance);
    publication.steps = steps.clone();
    publication.request_digest = publication.computed_request_digest().unwrap();
    let published = facade.transact(&principal, publication).await.unwrap();
    assert_eq!(published.receipt().status, ReceiptStatus::Applied);
    let mut cursor = None;
    for step in steps.iter().rev().take(3) {
        let page = facade
            .step_history(
                &principal,
                &space,
                layrs_store_server::v3::StepHistoryRequest {
                    filter: Default::default(),
                    path: Some(RepoPath::parse("docs/link").unwrap()),
                    anchor: head.id().clone(),
                    cursor,
                    limit: 1,
                },
            )
            .await
            .unwrap();
        assert_eq!(page.steps, [step.clone()]);
        cursor = page.next;
    }
    server.close().await;
}

/// Listing goes on where the last page stopped, without the folders before it.
#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL disposable PostgreSQL administrator endpoint"]
async fn a_projection_page_reads_only_the_folders_it_lists_however_wide() {
    let server = Installation::new("pages", &[]).await;
    let repository = server.repository().await;
    let facade = server.facade(&repository);
    let alice = Account::new(&server.router(&repository), server.bootstrap().await);
    let principal = facade.authenticate_bearer(alice.token()).await.unwrap();
    let space = facade
        .provision_space(&principal, new_space("team", "project", "Project"))
        .await
        .unwrap()
        .space_id;
    let bootstrap = facade.bootstrap(&principal, &space).await.unwrap();
    let link = Symlink::new("target").unwrap();
    let bytes = serde_jcs::to_vec(&link).unwrap();
    let mut objects = vec![(ObjectKind::Symlink, link.id().to_string(), bytes)];
    let mut tree = |entries: Vec<(String, TreeEntryTarget)>| {
        let entries = entries.into_iter().map(|(name, target)| {
            TreeEntry::new(RepoPathComponent::parse(name).unwrap(), target, false)
        });
        let tree = Tree::new(entries.collect()).unwrap();
        let bytes = serde_jcs::to_vec(&tree).unwrap();
        let length = bytes.len();
        objects.push((ObjectKind::Tree, tree.id().to_string(), bytes));
        (TreeEntryTarget::tree(tree.id().clone()), length)
    };
    let mut folders = vec![];
    let mut paths = vec![];
    for folder in ["first", "second", "third"] {
        let name = |n| format!("{folder}-{n:04}-{}", "x".repeat(200));
        let link = |n| (name(n), TreeEntryTarget::symlink(link.id().clone()));
        let (target, length) = tree((0..3_400).map(link).collect());
        assert!(length > 1024 * 1024);
        folders.push((folder.to_owned(), target));
        paths.push(folder.to_owned());
        paths.extend((0..3_400).map(|n| format!("{folder}/{}", name(n))));
    }
    let (root, _) = tree(folders);
    for (n, (kind, id, bytes)) in objects.into_iter().enumerate() {
        let label = format!("page-{n}");
        upload(&facade, &principal, &space, kind, &id, bytes, &label).await;
    }
    let head = Step::new(vec![], root.tree_id().unwrap().clone()).unwrap();
    let publication = request(&bootstrap, &head, "pages", LayerMutationMode::Advance);
    let published = facade.transact(&principal, publication).await.unwrap();
    assert_eq!(published.receipt().status, ReceiptStatus::Applied);

    let mut request = ProjectionPageRequest {
        step_id: head.id().clone(),
        expected_policy_set_id: bootstrap.current_policy_set_id.clone(),
        expected_authorization_epoch: bootstrap.authorization_epoch,
        cursor: None,
        limit: 200,
    };
    let mut listed = vec![];
    let mut read = vec![];
    loop {
        let before = rows_read(&server.pool, &["canonical_objects"]).await;
        let page = facade.projection_page(&principal, &space, request.clone());
        let page = page.await.unwrap();
        read.push(rows_read(&server.pool, &["canonical_objects"]).await - before);
        listed.extend(page.entries.iter().map(|entry| entry.path.to_string()));
        request.cursor = page.next_cursor;
        if request.cursor.is_none() {
            break;
        }
    }
    assert!(listed == paths, "{} entries listed", listed.len());
    // The first page is in the first folder, the last one in the last folder.
    assert_eq!(read.first(), read.last(), "{read:?}");
    server.close().await;
}

/// The two sides hold the same limits, and what one has is not sent again.
#[tokio::test]
#[ignore = "requires LAYRS_TEST_DATABASE_URL disposable PostgreSQL administrator endpoint"]
async fn a_built_project_moves_between_its_clients_and_the_server() {
    let server = Installation::new("merges", &[]).await;
    let repository = server.repository().await;
    let facade = server.facade(&repository);
    let alice = Account::new(&server.router(&repository), server.bootstrap().await);
    let principal = facade.authenticate_bearer(alice.token()).await.unwrap();
    step_closure_drill::run(&server.pool, &facade, &principal).await;
    readers_drill::run(&server, &facade, &principal, &alice).await;
    large_merge_drill::many_merges(&server.pool, &facade, &principal).await;
    large_merge_drill::many_branches(&facade, &principal).await;
    large_merge_drill::rename_conflict(&facade, &principal).await;
    wide_drill::comment_in_a_wide_folder(&server, &repository, &facade, &principal).await;
    wide_drill::patch_of_many_paths(&server.pool, &facade, &principal).await;
    server.close().await;
}
