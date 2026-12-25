//! What stays possible, and what it costs, in a wide folder and for many paths.
use super::{built_project::Project, *};
use layrs_store_server::v3::{
    DiffAnchor, PgCollaborationStore, ReviewActionKind, ReviewActionRequest, ReviewProposalRequest,
};

/// A folder of this many entries is a Tree over 4 MiB.
const ENTRIES: usize = 13_000;

pub async fn comment_in_a_wide_folder(
    server: &Installation,
    repository: &PgV3Repository,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
) {
    let mut project = Project::new(facade, principal, "wide-folder").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let name = |n| format!("{n:05}-{}", "x".repeat(200));
    let wide = (0..ENTRIES).map(|n| (name(n), link.clone())).collect();
    let wide = project.tree(wide).await;
    let step = project.step(&[], &[("wide", &wide)]).await;
    let advance = LayerMutationMode::Advance;
    project
        .publish(&start, vec![step.clone()], vec![], "wide", advance)
        .await;
    let store = PgCollaborationStore::new(repository.clone());
    let principal = server.principal(&principal.principal_id).await;
    let proposal = ReviewProposalRequest {
        idempotency_key: "wide-folder-review-01".into(),
        layer_id: start.layers[0].record.id().clone(),
        proposed_step_id: step.id().clone(),
        title: "A wide folder".into(),
        participants: vec![],
        expected_version: 0,
    };
    let review = store.propose_review(&principal, &project.space, None, proposal);
    let review = review.await.unwrap();
    let comment = ReviewActionRequest {
        idempotency_key: "wide-folder-comment-1".into(),
        version: 1,
        action: ReviewActionKind::Comment,
        body: "Here".into(),
        anchor: Some(DiffAnchor {
            path: RepoPath::parse(format!("wide/{}", name(ENTRIES - 1))).unwrap(),
            start_line: 1,
            end_line: 1,
        }),
        reply_to: None,
    };
    let refused = store
        .review_action(&principal, &project.space, &review.review_id, comment)
        .await
        .unwrap_err();
    // The folder was read: what is refused is a line in a symbolic link.
    assert!(
        refused.to_string().contains("anchor_requires_text_file"),
        "{refused}"
    );
}

pub async fn patch_of_many_paths(
    pool: &sqlx::PgPool,
    facade: &ProductionV3Facade,
    principal: &AuthenticatedPrincipal,
) {
    let mut project = Project::new(facade, principal, "many-paths").await;
    let start = project.bootstrap().await;
    let link = project.link().await;
    let step = project.step(&[], &[("link", &link)]).await;
    let advance = LayerMutationMode::Advance;
    project
        .publish(&start, vec![step.clone()], vec![], "paths", advance)
        .await;
    let base = project.bootstrap().await;
    let fixed = ChunkingDescriptor::deterministic_fixed(SCOPED_CHUNK_BYTES).unwrap();
    let chunk = Chunk::new(b"new".to_vec()).unwrap();
    let manifest = FileManifest::from_chunks(fixed, &[chunk]).unwrap();
    let begin = async |count: usize| {
        let paths = (0..count).map(|n| RepoPath::parse(format!("new-{n:04}")).unwrap());
        let paths: Vec<_> = paths.collect();
        let added = PathPatchEntry {
            target: TreeEntryTarget::file(manifest.file_id().clone()),
            executable: false,
        };
        let changes = paths.iter().map(|path| PathPatchChange {
            path: path.clone(),
            expected: Nullable::null(),
            replacement: Nullable::some(added.clone()),
        });
        let files = paths.iter().map(|path| ScopedPatchFile {
            path: path.clone(),
            manifest: manifest.clone(),
        });
        let mut patch = ScopedPathPatchRequest {
            schema_version: ScopedPathPatchSchema::V2,
            intent: ScopedPathPatchIntent::Advance,
            space_id: base.space_id.clone(),
            client_id: ClientId::parse("client:desktop-a").unwrap(),
            idempotency_key: IdempotencyKey::parse(format!("many-paths-{count:08}")).unwrap(),
            request_digest: base.current_policy_set_id.clone(),
            capture_digest: base.current_policy_set_id.clone(),
            layer_id: base.layers[0].record.id().clone(),
            base_step_id: step.id().clone(),
            base_root_tree_id: step.root_tree_id().clone(),
            expected_repository_view_id: base.current_repository_view.repository_view_id.clone(),
            expected_generation: base.current_repository_view_generation,
            expected_policy_set_id: base.current_policy_set_id.clone(),
            expected_authorization_epoch: base.authorization_epoch,
            changes: changes.collect(),
            files: files.collect(),
        };
        patch.request_digest = patch.computed_request_digest().unwrap();
        let read = rows_read(pool, &["policy_set_entries"]).await;
        let progress = facade.begin_scoped_patch(principal, patch).await.unwrap();
        assert_eq!(progress.missing.len(), count);
        rows_read(pool, &["policy_set_entries"]).await - read
    };
    // The Policy is read as often for many paths as for one.
    let one = begin(1).await;
    assert_eq!(begin(200).await, one);
}
