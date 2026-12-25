//! What stays possible in a wide folder.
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
