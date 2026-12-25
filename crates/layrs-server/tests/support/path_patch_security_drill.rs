//! Real HTTPS adversarial patches; no production bypass or simulated receipt.
use super::*;
use layrs_core::scm::LayerId;

fn head(base: &SpaceBootstrap, layer: &LayerId) -> StepId {
    let heads = &base
        .layers
        .iter()
        .find(|p| p.record.id() == layer)
        .unwrap()
        .head_step_ids;
    assert_eq!(heads.len(), 1);
    heads[0].clone()
}
fn unchanged(before: &SpaceBootstrap, after: &SpaceBootstrap) {
    assert_eq!(
        after.current_repository_view,
        before.current_repository_view
    );
    assert_eq!(
        after.current_repository_view_generation,
        before.current_repository_view_generation
    );
    assert_eq!(after.watermark_sequence, before.watermark_sequence);
}

fn verify_access(read: &Http, base: &SpaceBootstrap, step: &StepId) -> ProjectionAccessRequest {
    let request = ProjectionAccessRequest {
        step_id: step.clone(),
        expected_policy_set_id: base.current_policy_set_id.clone(),
        expected_authorization_epoch: base.authorization_epoch,
        paths: [
            "private.txt",
            "private/new.txt",
            "public/allowed.txt",
            "public/blocked.txt",
            "public/new-parent/new.txt",
        ]
        .into_iter()
        .map(|p| RepoPath::parse(p).unwrap())
        .collect(),
    };
    let access: ProjectionAccess = ok(read.post("projection/access", &request));
    assert_eq!(access.principal_id, base.principal_id);
    assert_eq!(access.space_id, base.space_id);
    assert_eq!(access.step_id, *step);
    assert_eq!(access.policy_set_id, base.current_policy_set_id);
    assert_eq!(access.authorization_epoch, base.authorization_epoch);
    assert_eq!(
        access
            .entries
            .iter()
            .map(|e| e.path.clone())
            .collect::<Vec<_>>(),
        request.paths
    );
    assert!(access.entries[0].target.as_ref().is_some());
    assert!(!access.entries[0].content_readable && !access.entries[0].writable);
    assert!(access.entries[1].target.as_ref().is_none());
    assert!(!access.entries[1].content_readable && !access.entries[1].writable);
    assert!(access.entries[2].content_readable && access.entries[2].writable);
    assert!(!access.entries[3].content_readable && !access.entries[3].writable);
    assert!(access.entries[4].target.as_ref().is_none());
    assert!(access.entries[4].content_readable && access.entries[4].writable);
    let mut bad = request.clone();
    bad.paths = vec![RepoPath::parse("private.txt/child").unwrap()];
    assert!(
        read.post("projection/access", &bad)
            .status()
            .is_client_error()
    );
    bad = request.clone();
    bad.paths.push(bad.paths[0].clone());
    assert_eq!(
        read.post("projection/access", &bad).status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    bad.paths = (0..201)
        .map(|n| RepoPath::parse(format!("public/{n:03}")).unwrap())
        .collect();
    assert_eq!(
        read.post("projection/access", &bad).status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    let unauthenticated = read
        .server
        .http
        .post(format!(
            "{}{}",
            read.server.origin,
            read.path("projection/access")
        ))
        .json(&request)
        .send()
        .unwrap();
    assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);
    request
}

pub(super) fn run(
    admin: &NativeRemote,
    workspace: &NativeWorkspace,
    reader: &NativeRemote,
    read: &Http,
    layer: &LayerId,
    admin_http: &Http,
    lose_response: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let base = reader.bootstrap(&read.space).unwrap();
    let step = head(&base, layer);
    let access_request = verify_access(read, &base, &step);
    let private = read.file_id(&step, "private.txt");
    // One denied leaf rejects the complete batch, including the allowed edit.
    let mut mixed = Patch::new(
        read,
        &base,
        &step,
        "public/atomic.txt",
        None,
        b"must not appear",
        "security-mixed-batch",
    );
    let denied = Patch::new(
        read,
        &base,
        &step,
        "private.txt",
        Some(private.clone()),
        b"must not overwrite",
        "security-unused",
    );
    mixed.request.changes.extend(denied.request.changes);
    mixed.files.extend(denied.files);
    mixed.seal();
    assert!(mixed.publish(read).is_err());
    unchanged(&base, &reader.bootstrap(&read.space).unwrap());

    // Distinct simultaneous requests have one exact View CAS winner. No implicit merge.
    let a = Patch::new(
        read,
        &base,
        &step,
        "public/concurrent-a.txt",
        None,
        b"winner a",
        "security-concurrent-a",
    );
    let b = Patch::new(
        read,
        &base,
        &step,
        "public/concurrent-b.txt",
        None,
        b"winner b",
        "security-concurrent-b",
    );
    let sessions = [a.upload(read).unwrap(), b.upload(read).unwrap()];
    let barrier = std::sync::Barrier::new(2);
    let (ra, rb) = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            barrier.wait();
            finalize(read, &sessions[0]).unwrap()
        });
        let two = scope.spawn(|| {
            barrier.wait();
            finalize(read, &sessions[1]).unwrap()
        });
        (one.join().unwrap(), two.join().unwrap())
    });
    assert_eq!(
        [&ra, &rb]
            .iter()
            .filter(|r| r.receipt.status == ReceiptStatus::Applied)
            .count(),
        1
    );
    assert_eq!(
        [&ra, &rb]
            .iter()
            .filter(|r| r.receipt.status == ReceiptStatus::Rejected)
            .count(),
        1
    );
    assert_eq!(a.publish(read).unwrap(), ra);
    assert_eq!(b.publish(read).unwrap(), rb);
    let after = reader.bootstrap(&read.space).unwrap();
    assert_eq!(
        after.current_repository_view_generation,
        base.current_repository_view_generation + 1
    );
    let latest = head(&after, layer);
    assert_eq!(read.file_id(&latest, "private.txt"), private);
    let page = reader
        .projection_page(
            &read.space,
            &ProjectionPageRequest {
                step_id: latest.clone(),
                expected_policy_set_id: after.current_policy_set_id.clone(),
                expected_authorization_epoch: after.authorization_epoch,
                cursor: None,
                limit: 200,
            },
        )
        .unwrap();
    assert!(page.next_cursor.is_none());
    let winner = if ra.receipt.status == ReceiptStatus::Applied {
        "public/concurrent-a.txt"
    } else {
        "public/concurrent-b.txt"
    };
    let loser = if ra.receipt.status == ReceiptStatus::Applied {
        "public/concurrent-b.txt"
    } else {
        "public/concurrent-a.txt"
    };
    assert!(page.entries.iter().any(|e| e.path.as_str() == winner));
    assert!(!page.entries.iter().any(|e| e.path.as_str() == loser));

    // An authorized rename is an atomic delete/create pair, not a directory move.
    let renamed_bytes = b"new allowed file";
    assert_eq!(
        read.file_id(&latest, "public/new.txt"),
        FileId::from_bytes(renamed_bytes)
    );
    let mut rename = Patch::new(
        read,
        &after,
        &latest,
        "public/renamed.txt",
        None,
        renamed_bytes,
        "security-atomic-rename",
    );
    rename.request.changes.push(PathPatchChange {
        path: RepoPath::parse("public/new.txt").unwrap(),
        expected: Nullable::some(PathPatchEntry {
            target: TreeEntryTarget::file(FileId::from_bytes(renamed_bytes)),
            executable: false,
        }),
        replacement: Nullable::null(),
    });
    rename.seal();
    let renamed = rename.publish(read).unwrap();
    assert_eq!(renamed.receipt.status, ReceiptStatus::Applied);
    assert_eq!(rename.publish(read).unwrap(), renamed);
    let after = reader.bootstrap(&read.space).unwrap();
    let latest = head(&after, layer);
    assert_eq!(
        read.file_id(&latest, "public/renamed.txt"),
        FileId::from_bytes(renamed_bytes)
    );
    let page = reader
        .projection_page(
            &read.space,
            &ProjectionPageRequest {
                step_id: latest.clone(),
                expected_policy_set_id: after.current_policy_set_id.clone(),
                expected_authorization_epoch: after.authorization_epoch,
                cursor: None,
                limit: 200,
            },
        )
        .unwrap();
    assert!(page.next_cursor.is_none());
    assert!(
        !page
            .entries
            .iter()
            .any(|e| e.path.as_str() == "public/new.txt")
    );

    // Read/write rights removed after preview invalidate the old exact request.
    let prepared = Patch::new(
        read,
        &after,
        &latest,
        "public/revoked.txt",
        None,
        b"must remain local",
        "security-revoked-preview",
    );
    let session = prepared.upload(read).unwrap();
    let active_policy = after.current_policy_set_id.clone();
    let rules = json!({"schemaVersion":"layrs.space-policy-rules.v3","rules":[],"pathPolicies":[{
        "principalIds":[after.principal_id],"read":{"default":"deny","rules":[]},"write":{"default":"deny","rules":[]}}]});
    let revoke = admin
        .preview_policy_rules(workspace, &serde_json::to_vec(&rules).unwrap())
        .unwrap();
    applied(admin.apply_policy_preview(workspace, &revoke));
    let revoked = reader.bootstrap(&read.space).unwrap();
    assert!(revoked.authorization_epoch > after.authorization_epoch);
    let access_response = read.post("projection/access", &access_request);
    assert_eq!(access_response.status(), reqwest::StatusCode::CONFLICT);
    // Without the right to read its paths, a member gets neither the receipt of
    // an applied patch nor the outcome of one whose bytes are all there.
    assert!(rename.publish(read).is_err());
    assert!(finalize(read, &session).is_err());
    unchanged(&revoked, &reader.bootstrap(&read.space).unwrap());
    let restore = admin
        .preview_stored_policy(workspace, &active_policy)
        .unwrap();
    applied(admin.apply_policy_preview(workspace, &restore));
    // Regrant gives the receipt back, but it does not turn a request made under
    // the earlier rights into a new publication.
    assert_eq!(rename.publish(read).unwrap(), renamed);
    let rejected = finalize(read, &session).unwrap();
    assert_eq!(rejected.receipt.status, ReceiptStatus::Rejected);
    assert!(rejected.receipt.accepted_step_ids.is_empty());
    assert_eq!(prepared.publish(read).unwrap(), rejected);
    let restored = reader.bootstrap(&read.space).unwrap();
    assert_eq!(head(&restored, layer), latest);
    assert_eq!(read.file_id(&latest, "private.txt"), private);

    // Middleware drops only the HTTP response, after the transaction committed.
    let before_loss = reader.bootstrap(&read.space).unwrap();
    let lost = Patch::new(
        read,
        &before_loss,
        &head(&before_loss, layer),
        "public/response-lost.txt",
        None,
        b"exact committed bytes",
        "security-response-lost",
    );
    let session = lost.upload(read).unwrap();
    lose_response.store(true, std::sync::atomic::Ordering::SeqCst);
    let response = finalize_response(read, &session);
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    assert!(!lose_response.load(std::sync::atomic::Ordering::SeqCst));
    let committed = reader.bootstrap(&read.space).unwrap();
    assert_eq!(
        committed.current_repository_view_generation,
        before_loss.current_repository_view_generation + 1
    );
    let replayed = lost.publish(read).unwrap();
    assert_eq!(replayed.receipt.status, ReceiptStatus::Applied);
    assert_eq!(finalize(read, &session).unwrap(), replayed);
    unchanged(&committed, &reader.bootstrap(&read.space).unwrap());
    let final_step = head(&committed, layer);
    assert_eq!(
        read.file_id(&final_step, "public/response-lost.txt"),
        FileId::from_bytes(b"exact committed bytes")
    );
    assert_eq!(read.file_id(&final_step, "private.txt"), private);
    // The restricted path endpoint must obey the same Layer protection gate.
    let protection_path = format!("layers/{layer}/protection");
    assert!(ok::<Value>(admin_http.get(&protection_path)).is_null());
    let mut protection = json!({"minimumApprovals":1,"allowSelfApproval":false,
        "rejectConflicts":true,"recipe":null,"trustedRunnerPrincipalIds":[],
        "maximumProofAgeSeconds":3600});
    ok::<Value>(admin_http.put(&protection_path, protection.clone()));
    let gated_base = reader.bootstrap(&read.space).unwrap();
    let gated = Patch::new(
        read,
        &gated_base,
        &head(&gated_base, layer),
        "public/gated.txt",
        None,
        b"requires review",
        "security-protected-layer",
    );
    let blocked = gated.publish(read).unwrap();
    assert_eq!(blocked.receipt.status, ReceiptStatus::Rejected);
    assert!(blocked.receipt.accepted_step_ids.is_empty());
    unchanged(&gated_base, &reader.bootstrap(&read.space).unwrap());
    assert_eq!(gated.publish(read).unwrap(), blocked);
    protection["minimumApprovals"] = json!(0);
    ok::<Value>(admin_http.put(&protection_path, protection));

    eprintln!(
        "HTTPS scoped patch security: atomic batch/rename, concurrent CAS, revocation/regrant, protected Layer and lost-response exact replay PASS"
    );
}
