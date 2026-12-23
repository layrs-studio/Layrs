use super::*;
use layrs_core::scm::{Chunk, ChunkingDescriptor, FileManifest, LayerId, TreeId};

fn request(
    base: &SpaceBootstrap,
    step: &StepId,
    root: &TreeId,
    old: &FileId,
    bytes: &[u8],
    key: &str,
    capture: char,
) -> ScopedPathPatchRequest {
    let manifest = FileManifest::from_chunks(
        ChunkingDescriptor::deterministic_fixed(SCOPED_CHUNK_BYTES).unwrap(),
        &[Chunk::new(bytes.to_vec()).unwrap()],
    )
    .unwrap();
    let path = RepoPath::parse("public/allowed.txt").unwrap();
    let mut request = ScopedPathPatchRequest {
        schema_version: ScopedPathPatchSchema::V2,
        intent: ScopedPathPatchIntent::Candidate,
        space_id: base.space_id.clone(),
        client_id: ClientId::parse("client:scoped-stream-test").unwrap(),
        idempotency_key: IdempotencyKey::parse(format!("scoped-stream-{key}")).unwrap(),
        request_digest: base.current_policy_set_id.clone(),
        capture_digest: ObjectId::parse(format!("blake3:{}", capture.to_string().repeat(64)))
            .unwrap(),
        layer_id: base
            .layers
            .iter()
            .find(|layer| layer.head_step_ids.contains(step))
            .unwrap()
            .record
            .id()
            .clone(),
        base_step_id: step.clone(),
        base_root_tree_id: root.clone(),
        expected_repository_view_id: base.current_repository_view.repository_view_id.clone(),
        expected_generation: base.current_repository_view_generation,
        expected_policy_set_id: base.current_policy_set_id.clone(),
        expected_authorization_epoch: base.authorization_epoch,
        changes: vec![PathPatchChange {
            path: path.clone(),
            expected: Nullable::some(PathPatchEntry {
                target: TreeEntryTarget::file(old.clone()),
                executable: false,
            }),
            replacement: Nullable::some(PathPatchEntry {
                target: TreeEntryTarget::file(FileId::from_bytes(bytes)),
                executable: false,
            }),
        }],
        files: vec![ScopedPatchFile { path, manifest }],
    };
    request.request_digest = request.computed_request_digest().unwrap();
    request.validate().unwrap();
    request
}

fn begin(read: &Http, request: &ScopedPathPatchRequest) -> ScopedPatchProgress {
    ok(read.post("path-patches/scoped", request))
}

/// Sends the only chunk of a candidate.
fn put_chunk(read: &Http, progress: &ScopedPatchProgress, bytes: &[u8]) -> Response {
    let route = format!(
        "path-patches/scoped/{}/files/0/chunks/0",
        progress.session_id
    );
    let request = read.server.request("PUT", &read.path(&route));
    request.body(bytes.to_vec()).send().unwrap()
}

fn finalize(read: &Http, progress: &ScopedPatchProgress) -> ScopedPathPatchReceipt {
    ok(read.post(
        &format!("path-patches/scoped/{}/finalize", progress.session_id),
        json!({}),
    ))
}

pub(super) fn run(
    reader: &NativeRemote,
    read: &Http,
    base: &SpaceBootstrap,
    step: &StepId,
    old: &FileId,
) {
    let canonical: Step =
        serde_json::from_slice(&read.object(step, step.as_str(), ObjectKind::Step)).unwrap();
    let bytes = b"candidate streamed bytes prove per-session possession";
    let first = request(
        base,
        step,
        canonical.root_tree_id(),
        old,
        bytes,
        "candidate-0001",
        'b',
    );
    let progress = begin(read, &first);
    assert_eq!(progress.missing.len(), 1);
    assert_eq!(progress.missing[0].file_index, 0);
    assert_eq!(progress.missing[0].ordinal, 0);
    assert_eq!(begin(read, &first), progress);
    let wrong = put_chunk(read, &progress, &vec![b'x'; bytes.len()]);
    assert!(
        !wrong.status().is_success(),
        "wrong body must fail before CAS admission"
    );
    assert!(put_chunk(read, &progress, bytes).status().is_success());
    let complete = begin(read, &first);
    assert!(complete.missing.is_empty());
    let receipt = finalize(read, &complete);
    assert_eq!(
        receipt.receipt.status,
        ReceiptStatus::Applied,
        "{:?}",
        receipt.receipt.rejections
    );
    assert_eq!(receipt.receipt.view_result, Nullable::null());
    assert_eq!(receipt.request_digest, first.request_digest);
    assert_eq!(receipt.idempotency_key, first.idempotency_key);
    assert_eq!(finalize(read, &complete), receipt);
    assert_eq!(
        reader
            .bootstrap(&read.space)
            .unwrap()
            .current_repository_view,
        base.current_repository_view
    );

    // The same canonical Step may be admitted by another source capture. The
    // second session must supply its own bytes even when the chunk exists.
    let second = request(
        base,
        step,
        canonical.root_tree_id(),
        old,
        bytes,
        "candidate-0002",
        'c',
    );
    let second_progress = begin(read, &second);
    assert_eq!(second_progress.missing.len(), 1);
    let wrong = put_chunk(read, &second_progress, &vec![b'x'; bytes.len()]);
    assert!(
        !wrong.status().is_success(),
        "known ChunkId is not possession proof"
    );
    assert!(
        put_chunk(read, &second_progress, bytes)
            .status()
            .is_success()
    );
    let second_receipt = finalize(read, &second_progress);
    assert_eq!(
        second_receipt.receipt.status,
        ReceiptStatus::Applied,
        "{:?}",
        second_receipt.receipt.rejections
    );
    assert_ne!(receipt.candidate_id, second_receipt.candidate_id);
    assert_eq!(receipt.receipt.accepted_step_ids.len(), 1);
    assert!(
        second_receipt.receipt.accepted_step_ids.is_empty(),
        "existing Step has a separate candidate provenance"
    );
}

pub(super) fn review_integration(
    reader: &NativeRemote,
    read: &Http,
    admin: &Http,
    layer: &LayerId,
) {
    let base = reader.bootstrap(&read.space).unwrap();
    let step = base
        .layers
        .iter()
        .find(|entry| entry.record.id() == layer)
        .unwrap()
        .head_step_ids[0]
        .clone();
    let canonical: Step =
        serde_json::from_slice(&read.object(&step, step.as_str(), ObjectKind::Step)).unwrap();
    let old = read.file_id(&step, "public/allowed.txt");
    let bytes = b"reviewed candidate with scoped approval";
    let source = request(
        &base,
        &step,
        canonical.root_tree_id(),
        &old,
        bytes,
        "reviewed-0001",
        'd',
    );
    let progress = begin(read, &source);
    assert_eq!(progress.missing.len(), 1);
    assert!(put_chunk(read, &progress, bytes).status().is_success());
    let candidate = finalize(read, &progress);
    assert_eq!(
        candidate.receipt.status,
        ReceiptStatus::Applied,
        "{:?}",
        candidate.receipt.rejections
    );
    assert!(candidate.receipt.view_result.0.is_none());
    assert_eq!(
        reader
            .bootstrap(&read.space)
            .unwrap()
            .current_repository_view,
        base.current_repository_view
    );
    let stale_bytes = b"candidate uploaded before a competing View advance";
    let stale_source = request(
        &base,
        &step,
        canonical.root_tree_id(),
        &old,
        stale_bytes,
        "stale-candidate-0001",
        'e',
    );
    let stale_progress = begin(read, &stale_source);
    assert!(
        put_chunk(read, &stale_progress, stale_bytes)
            .status()
            .is_success()
    );
    let never_uploaded = request(
        &base,
        &step,
        canonical.root_tree_id(),
        &old,
        b"stale metadata without an uploaded Chunk",
        "stale-candidate-0002",
        'f',
    );
    let review: ScopedReview = ok(read.post(
        "scoped-reviews",
        ScopedReviewProposalRequest {
            candidate_id: candidate.candidate_id.clone().unwrap(),
            idempotency_key: "reviewed-candidate-proposal-0001".into(),
            title: "Scoped candidate review".into(),
        },
    ));
    let actions = format!("scoped-reviews/{}/actions", review.review_id);
    let comment: ScopedReviewAction = ok(admin.post(
        &actions,
        ScopedReviewActionRequest {
            idempotency_key: "scoped-admin-comment-0001".into(),
            action: ScopedReviewActionKind::Comment,
            body: "full-reader-only review detail".into(),
            anchor_path: None,
            reply_to: None,
        },
    ));
    let detail: ScopedReviewDetail = ok(read.get(&format!("scoped-reviews/{}", review.review_id)));
    let visible = detail
        .actions
        .iter()
        .find(|action| action.action_id == comment.action_id)
        .unwrap();
    assert!(
        visible.body_redacted && visible.body.is_none(),
        "restricted reader must not see full review comment"
    );
    let _: ScopedReviewAction = ok(admin.post(
        &actions,
        ScopedReviewActionRequest {
            idempotency_key: "scoped-admin-approve-0001".into(),
            action: ScopedReviewActionKind::Approve,
            body: "approved exact candidate".into(),
            anchor_path: None,
            reply_to: None,
        },
    ));
    let path = format!("scoped-reviews/{}/integrate", review.review_id);
    let body = ScopedReviewIntegrationRequest {
        idempotency_key: IdempotencyKey::parse("scoped-integration-0001").unwrap(),
    };
    let conflicted: SyncTransactionReceipt = ok(read.post(&path, &body));
    assert_eq!(conflicted.status, ReceiptStatus::Rejected);
    assert_eq!(conflicted.rejections[0].code, RejectionCode::GateRejected);
    assert_eq!(
        ok::<SyncTransactionReceipt>(read.post(&path, &body)),
        conflicted
    );
    assert_eq!(
        reader
            .bootstrap(&read.space)
            .unwrap()
            .current_repository_view,
        base.current_repository_view
    );
    // The protected Step inherited an unresolved conflict outside the edited
    // path. Disabling only that whole-Step rule permits this approved review.
    let protection_path = format!("layers/{layer}/protection");
    ok::<Value>(admin.put(
        &protection_path,
        json!({
            "minimumApprovals":0,"allowSelfApproval":false,"rejectConflicts":false,
            "recipe":null,"trustedRunnerPrincipalIds":[],"maximumProofAgeSeconds":3600
        }),
    ));
    let body = ScopedReviewIntegrationRequest {
        idempotency_key: IdempotencyKey::parse("scoped-integration-0002").unwrap(),
    };
    let integrated: SyncTransactionReceipt = ok(read.post(&path, &body));
    assert_eq!(
        integrated.status,
        ReceiptStatus::Applied,
        "{:?}",
        integrated.rejections
    );
    assert!(integrated.view_result.0.is_some());
    assert_eq!(
        ok::<SyncTransactionReceipt>(read.post(&path, &body)),
        integrated
    );
    assert_ne!(
        reader
            .bootstrap(&read.space)
            .unwrap()
            .current_repository_view,
        base.current_repository_view
    );
    assert!(begin(read, &stale_source).missing.is_empty());
    let stale_receipt = finalize(read, &stale_progress);
    assert_eq!(stale_receipt.receipt.status, ReceiptStatus::Rejected);
    assert_eq!(
        stale_receipt.receipt.rejections[0].code,
        RejectionCode::ViewGenerationConflict
    );
    assert_eq!(finalize(read, &stale_progress), stale_receipt);
    let no_chunk_progress = begin(read, &never_uploaded);
    assert!(no_chunk_progress.missing.is_empty());
    let no_chunk_receipt = finalize(read, &no_chunk_progress);
    assert_eq!(no_chunk_receipt.receipt.status, ReceiptStatus::Rejected);
    assert_eq!(finalize(read, &no_chunk_progress), no_chunk_receipt);
    eprintln!(
        "HTTPS scoped review: candidate, redaction, integration and stale terminal replay PASS"
    );
    crate::runner_drill::exact_result_runner::scoped_recipe(&admin.server, &read.server);
}
