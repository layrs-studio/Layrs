//! Actual HTTPS content ACLs, including aliases and no local checkout mutation.
use crate::endpoint::{Endpoint, applied, ok};
use layrs_client_core::native_scm::{
    NativeRemote, NativeRemoteError, NativeTransferControl, NativeWorkspace,
};
use layrs_core::scm::{
    Chunk, FileId, ObjectId, RepoPath, SpaceId, Step, StepId, Timestamp, Tree, TreeEntryTarget,
};
use layrs_sync::v3::*;
use reqwest::blocking::Response;
use serde::Serialize;
use serde_json::{Value, json};
use std::{io::BufReader, path::Path};
#[path = "path_patch_drill.rs"]
mod path_patch_drill;
#[path = "projection_drill.rs"]
mod projection_drill;

/// The routes of one Space.
struct Http {
    server: Endpoint,
    space: SpaceId,
}
impl Http {
    fn path(&self, route: &str) -> String {
        format!("/v3/spaces/{}/{route}", self.space)
    }
    fn get(&self, route: &str) -> Response {
        self.server.get(&self.path(route))
    }
    fn post(&self, route: &str, body: impl Serialize) -> Response {
        self.server.post(&self.path(route), body)
    }
    fn put(&self, route: &str, body: impl Serialize) -> Response {
        self.server.put(&self.path(route), body)
    }
    fn plan(&self, claim: FetchClaim) -> FetchPlanResponse {
        let request = FetchPlanRequest {
            protocol: SyncV3Protocol::V3,
            message_type: FetchPlanRequestType::Request,
            space_id: self.space.clone(),
            client_id: ClientId::parse("client:acl-drill").unwrap(),
            request_id: RequestId::parse(format!("request:{}", uuid::Uuid::new_v4())).unwrap(),
            claims: vec![claim],
            page_cursor: Nullable::null(),
            max_objects: 10000,
        };
        ok(self.post("fetch-plans", request))
    }
    fn ask_closure(&self, epoch: u64, held: &[StepId], received: u64, step: &StepId) -> Response {
        let request = StepClosureRequest {
            protocol: SyncV3Protocol::V3,
            message_type: StepClosureRequestType::Request,
            space_id: self.space.clone(),
            authorization_epoch: epoch,
            wanted_step_ids: vec![step.clone()],
            held_step_ids: held.to_vec(),
            received_objects: received,
        };
        self.post("step-closures", request)
    }
    /// The objects of the answer after the `received` first ones.
    fn closure(
        &self,
        epoch: u64,
        held: &[StepId],
        received: u64,
        step: &StepId,
    ) -> Vec<(ObjectKind, Vec<u8>)> {
        let answer = self.ask_closure(epoch, held, received, step);
        assert_eq!(answer.headers()["content-type"], STEP_CLOSURE_MEDIA_TYPE);
        let records = zstd::stream::read::Decoder::new(answer).unwrap();
        let mut records = ClosureReader::new(BufReader::new(records), received);
        std::iter::from_fn(|| records.object(1024 * 1024).unwrap()).collect()
    }
    fn object(&self, step: &StepId, id: &str, kind: ObjectKind) -> Vec<u8> {
        let plan = self.plan(object_claim(step, id, kind, None));
        assert!(plan.denied_claims.is_empty());
        let response = self.server.download(&plan.download_capabilities[0]);
        assert!(response.status().is_success());
        response.bytes().unwrap().to_vec()
    }
    fn file_id(&self, step: &StepId, path: &str) -> FileId {
        let s: Step =
            serde_json::from_slice(&self.object(step, step.as_str(), ObjectKind::Step)).unwrap();
        let mut tree = s.root_tree_id().clone();
        let parts: Vec<_> = path.split('/').collect();
        for (index, part) in parts.iter().enumerate() {
            let t: Tree =
                serde_json::from_slice(&self.object(step, tree.as_str(), ObjectKind::Tree))
                    .unwrap();
            let entry = t
                .entries()
                .iter()
                .find(|e| e.name().as_str() == *part)
                .unwrap();
            match entry.target() {
                TreeEntryTarget::Tree { tree_id } => tree = tree_id.clone(),
                TreeEntryTarget::File { file_id } if index + 1 == parts.len() => {
                    return file_id.clone();
                }
                _ => panic!("not a file"),
            }
        }
        panic!("missing file")
    }
    fn activate(
        &self,
        base: &SpaceBootstrap,
        principal: &PrincipalId,
        deny_public: bool,
    ) -> (PolicySet, ProductEnvelope, SyncTransactionReceipt) {
        let rules = json!({"schemaVersion":"layrs.space-policy-rules.v2","rules":[],"contentPolicies":[{"principalIds":[principal],"default":"deny","rules":[{"effect":"allow","selector":{"kind":"subtree","path":"public"}},{"effect":"deny","selector":{"kind":if deny_public {"subtree"} else {"exact"},"path":if deny_public {"public"} else {"public/blocked.txt"}}}]}]});
        let bytes = serde_jcs::to_vec(&rules).unwrap();
        let mut hash = blake3::Hasher::new();
        hash.update(b"layrs-evidence-v1\0");
        hash.update(&bytes);
        let evidence = ObjectId::parse(format!("blake3:{}", hash.finalize())).unwrap();
        let client = ClientId::parse("client:acl-admin").unwrap();
        self.server.upload(
            &self.space,
            &client,
            ObjectKind::Evidence,
            evidence.as_str(),
            bytes,
        );
        let suffix = uuid::Uuid::new_v4();
        let policy_id = PolicyId::parse(format!("policy:{suffix}")).unwrap();
        let version = PolicyVersionId::parse(format!("policy-version:{suffix}")).unwrap();
        let mut product = ProductEnvelope::Policy {
            product_id: policy_id.clone(),
            product_object_id: evidence.clone(),
            depends_on_step_ids: vec![],
            depends_on_product_ids: vec![],
            previous_product_object_id: Nullable::null(),
            record: PolicyRecord {
                schema_version: PolicySchemaVersion::V1,
                policy_id: policy_id.clone(),
                version_id: version.clone(),
                space_id: self.space.clone(),
                rules_object_id: evidence.clone(),
                created_at: Timestamp::parse("2026-09-20T00:00:00Z").unwrap(),
            },
        };
        let object = product.computed_object_id().unwrap();
        if let ProductEnvelope::Policy {
            product_object_id, ..
        } = &mut product
        {
            *product_object_id = object.clone();
        }
        let mut set = base.current_policy_set.record.clone();
        set.policy_versions.push(PolicyVersionEntry {
            policy_id,
            policy_version_id: version,
            policy_product_object_id: object,
            dependency_object_ids: vec![evidence],
        });
        set.policy_versions
            .sort_by(|a, b| a.policy_id.cmp(&b.policy_id));
        set.policy_set_id = set.computed_id().unwrap();
        let mut request = SyncTransactionRequest {
            protocol: SyncV3Protocol::V3,
            message_type: TransactionRequestType::Request,
            space_id: self.space.clone(),
            client_id: client,
            idempotency_key: IdempotencyKey::parse(format!("acl-{suffix}")).unwrap(),
            request_digest: set.policy_set_id.clone(),
            known_event_cursor: None,
            steps: vec![],
            observations: vec![],
            products: vec![product.clone()],
            view_mutation: None,
            policy_root_mutation: Some(PolicyRootMutation {
                mutation_id: MutationId::parse(format!("mutation:{suffix}")).unwrap(),
                expected_policy_set_id: base.current_policy_set_id.clone(),
                expected_authorization_epoch: base.authorization_epoch,
                proposed_policy_set: ProposedPolicySet::Inline {
                    policy_set: set.clone(),
                },
            }),
        };
        request.request_digest = request.computed_request_digest().unwrap();
        let receipt: SyncTransactionReceipt = ok(self.post("transactions", request));
        assert_eq!(
            receipt.status,
            ReceiptStatus::Applied,
            "{:?}",
            receipt.rejections
        );
        (set, product, receipt)
    }
}
fn object_claim(step: &StepId, id: &str, kind: ObjectKind, path: Option<&str>) -> FetchClaim {
    FetchClaim::Object {
        object: ObjectReference {
            kind,
            object_id: ObjectId::parse(id).unwrap(),
        },
        root: AuthorizationRoot::Step {
            step_id: step.clone(),
        },
        repo_path: match path {
            Some(p) => Nullable::some(RepoPath::parse(p).unwrap()),
            None => Nullable::null(),
        },
    }
}
fn file_claim(step: &StepId, id: &FileId, path: &str) -> FetchClaim {
    FetchClaim::File {
        file_id: id.clone(),
        preferred_manifest_ids: vec![],
        root: AuthorizationRoot::Step {
            step_id: step.clone(),
        },
        repo_path: RepoPath::parse(path).unwrap(),
    }
}
fn denied(plan: FetchPlanResponse) {
    assert!(plan.download_capabilities.is_empty());
    assert_eq!(plan.denied_claims.len(), 1);
}

/// The answer goes on after what was received, and leaves out what the client
/// holds. `step` is a merge.
fn closures_carry_what_is_not_held(read: &Http, epoch: u64, step: &StepId, objects: &Path) {
    let whole = read.closure(epoch, &[], 0, step);
    let merge: Step = serde_json::from_slice(&whole[0].1).unwrap();
    assert_eq!(merge.id(), step);
    for received in [1, whole.len() - 1, whole.len()] {
        assert_eq!(
            read.closure(epoch, &[], received as u64, step),
            whole[received..]
        );
    }
    // Nothing is read again but the Trees, which name what comes next.
    let chunk = whole.iter().find(|(kind, _)| *kind == ObjectKind::Chunk);
    let chunk = Chunk::new(chunk.unwrap().1.clone()).unwrap();
    let hex = &chunk.id().as_str()["blake3:".len()..];
    let stored = objects.join("chunk").join(&hex[..2]).join(hex);
    let away = stored.with_extension("away");
    std::fs::rename(&stored, &away).unwrap();
    assert!(
        read.closure(epoch, &[], whole.len() as u64, step)
            .is_empty()
    );
    std::fs::rename(&away, &stored).unwrap();
    let new = read.closure(epoch, merge.parent_step_ids(), 0, step);
    let steps = |objects: &[(ObjectKind, Vec<u8>)]| {
        let steps = objects.iter().filter(|(kind, _)| *kind == ObjectKind::Step);
        steps.count()
    };
    assert_eq!((steps(&whole), steps(&new)), (4, 1));
    // The merged file alone differs: two Trees lead to its Conflict, which
    // names the three versions that were merged.
    let kinds: Vec<_> = new.iter().map(|(kind, _)| *kind).collect();
    let mut expected = vec![
        ObjectKind::Step,
        ObjectKind::Tree,
        ObjectKind::Tree,
        ObjectKind::Conflict,
    ];
    expected.extend([ObjectKind::FileManifest, ObjectKind::Chunk].repeat(3));
    assert_eq!(kinds, expected);
    assert!(read.closure(epoch, &[step.clone()], 0, step).is_empty());
}

/// Downloads one file, and gives its identity and its bytes.
pub fn remote_file(
    remote: &NativeRemote,
    workspace: &NativeWorkspace,
    step: &StepId,
    path: &RepoPath,
) -> Result<(FileId, Vec<u8>), NativeRemoteError> {
    let output = std::env::temp_dir().join(format!("layrs-remote-file-{}", uuid::Uuid::new_v4()));
    let (file, length) = remote.download_remote_file(workspace, step, path, &output)?;
    let bytes = std::fs::read(&output).unwrap();
    std::fs::remove_file(&output).unwrap();
    assert_eq!(length, bytes.len() as u64);
    Ok((file, bytes))
}

pub fn run(
    remote: &NativeRemote,
    root: &Path,
    server: &Endpoint,
    lose_response: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let aroot = root.join("content-acl-author");
    std::fs::create_dir_all(aroot.join("public")).unwrap();
    for path in ["public/allowed.txt", "private.txt", "public/blocked.txt"] {
        std::fs::write(
            aroot.join(path),
            b"same bytes with three distinct access paths",
        )
        .unwrap();
    }
    std::fs::write(aroot.join("secret.txt"), b"private unique payload").unwrap();
    std::fs::write(aroot.join("public/conflict.bin"), [0, 255, 0]).unwrap();
    let a = NativeWorkspace::initialize(&aroot, "Content ACL fixture").unwrap();
    let provision = remote.provision(&a, "content-acl", "acl", None).unwrap();
    applied(remote.publish(&a, LayerMutationMode::Advance));
    let admin = Http {
        server: server.clone(),
        space: provision.space_id.clone(),
    };
    let password = "content reader long test password phrase";
    let account = server.account("content-reader@example.com", password, "Content Reader");
    let principal: PrincipalId = serde_json::from_value(account["principalId"].clone()).unwrap();
    server.grant(&provision.space_id, &account, "member");
    let read = Http {
        server: server.login("content-reader@example.com", password),
        space: provision.space_id.clone(),
    };
    let reader = read.server.remote();
    let broot = root.join("content-acl-reader");
    std::fs::create_dir(&broot).unwrap();
    let b = reader
        .clone_into(&broot, &provision.space_id, "Cached complete checkout")
        .unwrap();
    let before = b.state().unwrap();
    let journal = std::fs::read(b.store_root().join("native-remote.json")).unwrap();
    remote.receive(&a).unwrap(); // Observe the membership grant's new epoch before a new publication.
    // A real admitted structural Conflict under an otherwise allowed subtree.
    a.create_layer("acl-topic").unwrap();
    a.switch_layer("acl-topic").unwrap();
    std::fs::write(aroot.join("public/conflict.bin"), [0, 255, 1]).unwrap();
    a.capture().unwrap();
    let source = a
        .state()
        .unwrap()
        .view
        .worktrees()
        .iter()
        .find(|w| w.worktree_id() == a.worktree_id())
        .unwrap()
        .base_step_id()
        .unwrap()
        .clone();
    a.switch_layer("main").unwrap();
    std::fs::write(aroot.join("public/conflict.bin"), [0, 255, 2]).unwrap();
    a.capture().unwrap();
    let preview = a
        .preview_structural_merge(
            &[source],
            &provision.layer_id,
            layrs_weave::reconciliation::FileMergePolicy {
                unsupported: layrs_weave::reconciliation::FailureAction::StructuralFallback,
                quota: layrs_weave::reconciliation::FailureAction::Reject,
                limits: Default::default(),
            },
            Default::default(),
        )
        .unwrap();
    let merge = a.accept_merge(&preview).unwrap();
    assert_eq!(merge.conflict_ids.len(), 1);
    applied(remote.publish(&a, LayerMutationMode::Advance));
    let bootstrap = remote.bootstrap(&provision.space_id).unwrap();
    assert!(
        serde_json::to_value(&bootstrap)
            .unwrap()
            .get("contentAccess")
            .is_none()
    );
    let step = merge.step_id.clone();
    let file = read.file_id(&step, "public/allowed.txt");
    assert_eq!(file, read.file_id(&step, "private.txt"));
    let old = read.plan(file_claim(&step, &file, "private.txt"));
    assert!(old.denied_claims.is_empty());
    let epoch = bootstrap.authorization_epoch;
    let objects = root.with_extension("").join("objects");
    closures_carry_what_is_not_held(&read, epoch, &step, &objects);
    let (set, product, receipt) = admin.activate(&bootstrap, &principal, false);
    let restricted = reader.bootstrap(&provision.space_id).unwrap();
    assert!(restricted.content_access.is_some());
    let projection_cursor = projection_drill::verify(&read, &reader, &restricted, &step);
    assert!(
        remote
            .bootstrap(&provision.space_id)
            .unwrap()
            .content_access
            .is_none()
    );
    let stale = admin.ask_closure(epoch, &[], 0, &step);
    assert_eq!(stale.status().as_u16(), 409);
    let closed = read.ask_closure(restricted.authorization_epoch, &[], 0, &step);
    assert_eq!(closed.status().as_u16(), 403);
    // Old capabilities, including Range, cannot survive the changed epoch.
    assert!(
        !read
            .server
            .download(&old.download_capabilities[0])
            .status()
            .is_success()
    );
    assert!(
        !read
            .server
            .http
            .get(&old.download_capabilities[0].download_url)
            .bearer_auth(&old.download_capabilities[0].token)
            .header("Range", "bytes=0-1")
            .send()
            .unwrap()
            .status()
            .is_success()
    );
    let allowed = read.plan(file_claim(&step, &file, "public/allowed.txt"));
    assert!(allowed.denied_claims.is_empty());
    assert!(!allowed.download_capabilities.is_empty());
    for cap in &allowed.download_capabilities {
        assert!(read.server.download(cap).status().is_success());
    }
    let read_file = |path| remote_file(&reader, &b, &step, &RepoPath::parse(path).unwrap());
    let (read_id, read_bytes) = read_file("public/allowed.txt").unwrap();
    assert_eq!(read_id, file);
    assert_eq!(read_bytes, b"same bytes with three distinct access paths");
    assert!(read_file("private.txt").is_err());
    let conflict = merge.conflict_ids.first().unwrap();
    let conflict_claim = object_claim(
        &step,
        conflict.as_str(),
        ObjectKind::Conflict,
        Some("public/conflict.bin"),
    );
    assert!(admin.plan(conflict_claim.clone()).denied_claims.is_empty());
    denied(read.plan(conflict_claim));
    for path in [
        "private.txt",
        "public/blocked.txt",
        "publicity/allowed.txt",
        "public/missing.txt",
    ] {
        denied(read.plan(file_claim(&step, &file, path)));
    }
    let secret = admin.file_id(&step, "secret.txt");
    denied(read.plan(file_claim(&step, &secret, "public/allowed.txt")));
    let secret_plan = admin.plan(file_claim(&step, &secret, "secret.txt"));
    for cap in &secret_plan.download_capabilities {
        denied(read.plan(object_claim(
            &step,
            cap.descriptor.object_id.as_str(),
            cap.descriptor.kind,
            Some("public/allowed.txt"),
        )));
    }
    // Product roots do not turn opaque dependencies into readable content.
    let root_product = ProductRoot::Policy {
        logical_id: match &product {
            ProductEnvelope::Policy { product_id, .. } => product_id.clone(),
            _ => unreachable!(),
        },
        object_id: product.object_id().clone(),
    };
    for (kind, id) in [
        (ObjectKind::Product, product.object_id().clone()),
        (
            ObjectKind::Evidence,
            match &product {
                ProductEnvelope::Policy { record, .. } => record.rules_object_id.clone(),
                _ => unreachable!(),
            },
        ),
    ] {
        denied(read.plan(FetchClaim::Object {
            object: ObjectReference {
                kind,
                object_id: id,
            },
            root: AuthorizationRoot::Product {
                product: root_product.clone(),
            },
            repo_path: Nullable::null(),
        }));
    }
    denied(read.plan(FetchClaim::AuthorizationSnapshot {
        authorization_snapshot_id: receipt.authorization_snapshot_id.clone(),
        purpose: AuthorizationSnapshotPurpose::Audit,
    }));
    let mut through_view = file_claim(&step, &file, "public/allowed.txt");
    if let FetchClaim::File { root, .. } = &mut through_view {
        *root = AuthorizationRoot::RepositoryView {
            repository_view_id: bootstrap.current_repository_view.repository_view_id.clone(),
        };
    }
    denied(read.plan(through_view));
    // Full APIs fail before any implicit capture, shortcut or new checkout metadata.
    assert_eq!(
        reader.receive(&b).unwrap_err().code(),
        "content_access_restricted"
    );
    assert_eq!(
        reader
            .receive_cancellable(&b, &NativeTransferControl::new())
            .unwrap_err()
            .code(),
        "content_access_restricted"
    );
    std::fs::write(
        broot.join("local-unsaved.txt"),
        b"must not be implicitly captured",
    )
    .unwrap();
    assert_eq!(
        reader.receive(&b).unwrap_err().code(),
        "content_access_restricted"
    );
    assert_eq!(b.state().unwrap().operation.id(), before.operation.id());
    assert_eq!(b.state().unwrap().view, before.view);
    assert_eq!(
        std::fs::read(b.store_root().join("native-remote.json")).unwrap(),
        journal
    );
    assert_eq!(
        std::fs::read(broot.join("private.txt")).unwrap(),
        b"same bytes with three distinct access paths"
    );
    let dest = root.join("content-acl-denied-clone");
    std::fs::create_dir(&dest).unwrap();
    assert_eq!(
        reader
            .clone_into(&dest, &provision.space_id, "Denied")
            .err()
            .unwrap()
            .code(),
        "content_access_restricted"
    );
    assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
    assert_eq!(
        reader
            .fetch_step_files(&provision.space_id, &step)
            .unwrap_err()
            .code(),
        "content_access_restricted"
    );
    for path in [
        "reviews",
        "runs",
        "runs/run:not-present",
        "teams",
        "policy-management",
    ] {
        assert_eq!(read.get(path).status().as_u16(), 403);
    }
    assert_eq!(
        read.post("compare", json!({"before":step,"after":step}))
            .status()
            .as_u16(),
        403
    );
    // Structural history is visible and canonical despite byte restrictions.
    assert!(
        read.post("history", json!({"anchor":step,"limit":10,"cursor":null}))
            .status()
            .is_success()
    );
    let mut write = SyncTransactionRequest {
        protocol: SyncV3Protocol::V3,
        message_type: TransactionRequestType::Request,
        space_id: provision.space_id.clone(),
        client_id: ClientId::parse("client:acl-reader").unwrap(),
        idempotency_key: IdempotencyKey::parse("acl-reader-policy-attempt").unwrap(),
        request_digest: set.policy_set_id.clone(),
        known_event_cursor: None,
        steps: vec![],
        observations: vec![],
        products: vec![],
        view_mutation: None,
        policy_root_mutation: Some(PolicyRootMutation {
            mutation_id: MutationId::parse("mutation:acl-reader-policy").unwrap(),
            expected_policy_set_id: set.policy_set_id.clone(),
            expected_authorization_epoch: restricted.authorization_epoch,
            proposed_policy_set: ProposedPolicySet::Stored {
                policy_set_id: bootstrap.current_policy_set_id.clone(),
            },
        }),
    };
    write.request_digest = write.computed_request_digest().unwrap();
    let refusal: SyncTransactionReceipt = ok(read.post("transactions", &write));
    assert_eq!(refusal.status, ReceiptStatus::Rejected);
    let replay: SyncTransactionReceipt = ok(read.post("transactions", &write));
    assert_eq!(refusal, replay);
    // Ordinary candidate admission was granted to this member under v1; content
    // restriction must close it even without an administrative mutation.
    let original: Step =
        serde_json::from_slice(&admin.object(&step, step.as_str(), ObjectKind::Step)).unwrap();
    let candidate = Step::new(vec![step.clone()], original.root_tree_id().clone()).unwrap();
    write.steps = vec![candidate.clone()];
    write.policy_root_mutation = None;
    write.idempotency_key = IdempotencyKey::parse("acl-reader-candidate-attempt").unwrap();
    write.request_digest = write.computed_request_digest().unwrap();
    let candidate_refusal: SyncTransactionReceipt = ok(read.post("transactions", &write));
    assert_eq!(candidate_refusal.status, ReceiptStatus::Rejected);
    assert!(candidate_refusal.accepted_step_ids.is_empty());
    denied(admin.plan(object_claim(
        candidate.id(),
        candidate.id().as_str(),
        ObjectKind::Step,
        None,
    )));
    assert_eq!(
        remote
            .bootstrap(&provision.space_id)
            .unwrap()
            .current_policy_set_id,
        set.policy_set_id
    );
    let now = remote.bootstrap(&provision.space_id).unwrap();
    admin.activate(&now, &principal, true);
    projection_drill::stale(&read, projection_cursor);
    assert!(
        !read
            .server
            .download(&allowed.download_capabilities[0])
            .status()
            .is_success()
    );
    denied(read.plan(file_claim(&step, &file, "public/allowed.txt")));
    path_patch_drill::run(
        remote,
        &a,
        &reader,
        &read,
        &bootstrap,
        &step,
        &principal,
        &admin,
        lose_response,
    );
    let layer = bootstrap
        .layers
        .iter()
        .find(|l| l.head_step_ids.contains(&step))
        .unwrap()
        .record
        .id();
    projection_drill::selected_publication(remote, &admin, layer);
    eprintln!(
        "HTTPS ACL v2: exact/subtree deny, alias FileId, foreign content/root and opaque refusal, Range revocation, writes replay, full clone/receive/cache preserve local files and Operations PASS"
    );
}
