//! Authenticated unchanged receive: real TLS requests, immutable witness and races.
use crate::{
    endpoint::{Endpoint, applied, ok},
    gate::Gate,
};
use axum::{
    Router,
    extract::Request,
    middleware::{self, Next},
};
use layrs_client_core::native_scm::{
    NativeClientError, NativeRemote, NativeRemoteError, NativeTransferCancelStatus,
    NativeTransferControl, NativeWorkspace,
};
use layrs_store::scm::{ScmReader, StoreObjectId};
use layrs_store_local::scm_v1::{self, CasLocation, NativeScmReader, cas::NativeCas};
use layrs_sync::v3::*;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

pub struct Probe {
    downloads: AtomicUsize,
    plans: AtomicUsize,
    bootstraps: AtomicUsize,
    hold_at: AtomicUsize,
    gate: Gate,
}
impl Probe {
    fn counts(&self) -> (usize, usize, usize) {
        (
            self.downloads.load(Ordering::Acquire),
            self.plans.load(Ordering::Acquire),
            self.bootstraps.load(Ordering::Acquire),
        )
    }
    /// Holds the response to the bootstrap that comes after `others`.
    fn hold_after(&self, others: usize) {
        self.gate.reset();
        self.hold_at
            .store(self.counts().2 + others + 1, Ordering::Release);
    }
    fn wait(&self) {
        self.gate
            .wait("second authenticated bootstrap never reached");
    }
}
pub fn wrap(app: Router) -> (Router, Arc<Probe>) {
    let probe = Arc::new(Probe {
        downloads: AtomicUsize::new(0),
        plans: AtomicUsize::new(0),
        bootstraps: AtomicUsize::new(0),
        hold_at: AtomicUsize::new(usize::MAX),
        gate: Gate::default(),
    });
    let state = probe.clone();
    (
        app.layer(middleware::from_fn(move |request: Request, next: Next| {
            let state = state.clone();
            async move {
                let path = request.uri().path();
                if path == "/v3/transfers/downloads" {
                    state.downloads.fetch_add(1, Ordering::AcqRel);
                }
                if path.ends_with("/fetch-plans") || path.ends_with("/step-closures") {
                    state.plans.fetch_add(1, Ordering::AcqRel);
                }
                let hold = path.ends_with("/bootstrap")
                    && state.bootstraps.fetch_add(1, Ordering::AcqRel) + 1
                        == state.hold_at.load(Ordering::Acquire);
                let response = next.run(request).await;
                if hold {
                    state.gate.hold().await;
                }
                response
            }
        })),
        probe,
    )
}
/// A complete receive asks for the bootstrap once; one that reuses the witness
/// of an earlier receive asks for it again before it ends.
fn receive_anew(remote: &NativeRemote, clone: &NativeWorkspace, probe: &Probe, why: &str) {
    let (_, _, before) = probe.counts();
    let control = NativeTransferControl::new();
    remote.receive_cancellable(clone, &control).unwrap();
    assert_eq!(probe.counts().2, before + 1, "{why}");
}
pub fn run(
    remote: &NativeRemote,
    root: &Path,
    server: &Endpoint,
    probe: &Probe,
    original: &serde_json::Value,
) {
    let source_root = root.join("unchanged-source");
    let dest = root.join("unchanged-clone");
    std::fs::create_dir_all(&source_root).unwrap();
    std::fs::create_dir(&dest).unwrap();
    std::fs::write(source_root.join("contents.txt"), b"unchanged bytes").unwrap();
    let source = NativeWorkspace::initialize(&source_root, "Unchanged source").unwrap();
    let project = remote
        .provision(&source, "unchanged", "unchanged", None)
        .unwrap();
    applied(remote.publish(&source, LayerMutationMode::Advance));
    // The clone writes its packs as files, so that one can be damaged below.
    scm_v1::set_inline_pack_limit(&dest.join(".layrs"), Some(0));
    let clone = remote
        .clone_into(&dest, &project.space_id, "Unchanged clone")
        .unwrap();
    let operation = clone.state().unwrap().operation.id().clone();
    let binding_path = clone.store_root().join("native-remote.json");
    let binding = std::fs::read(&binding_path).unwrap();
    for controlled in [false, true] {
        let before = probe.counts();
        let report = if controlled {
            remote.receive_cancellable(&clone, &NativeTransferControl::new())
        } else {
            remote.receive(&clone)
        }
        .unwrap();
        assert_eq!(report.operation_id, operation);
        assert!(!report.materialized);
        assert_eq!(
            probe.counts(),
            (before.0, before.1, before.2 + 2),
            "unchanged must authenticate twice and download nothing"
        );
        assert_eq!(std::fs::read(&binding_path).unwrap(), binding);
    }
    let invalid = server.with_token(&"a".repeat(64)).remote();
    assert!(
        invalid
            .receive_cancellable(&clone, &NativeTransferControl::new())
            .is_err()
    );
    assert_eq!(clone.state().unwrap().operation.id(), &operation);

    // A previously received canonical object is rehashed, never trusted by ID.
    let (tree_pack, tree_offset) = {
        let state = clone.state().unwrap();
        let head = state
            .view
            .worktrees()
            .iter()
            .find(|w| w.worktree_id() == clone.worktree_id())
            .unwrap()
            .base_step_id()
            .unwrap();
        let store = scm_v1::open(clone.store_root()).unwrap();
        let step = NativeScmReader::new(&store)
            .unwrap()
            .get_step(head)
            .unwrap()
            .unwrap();
        let location = NativeCas::open(&store)
            .unwrap()
            .locate(&StoreObjectId::Tree(step.root_tree_id().clone()))
            .unwrap();
        let Some(CasLocation::Packed { pack, offset, .. }) = location else {
            panic!("a received Tree is packed");
        };
        (pack, usize::try_from(offset).unwrap())
    };
    let bytes = std::fs::read(&tree_pack).unwrap();
    let mut corrupted = bytes.clone();
    corrupted[tree_offset] ^= 0x5a;
    std::fs::write(&tree_pack, &corrupted).unwrap();
    assert!(
        remote
            .receive_cancellable(&clone, &NativeTransferControl::new())
            .is_err()
    );
    assert_eq!(
        std::fs::read(&tree_pack).unwrap(),
        corrupted,
        "receive must not silently repair corruption"
    );
    assert_eq!(std::fs::read(&binding_path).unwrap(), binding);
    std::fs::write(&tree_pack, bytes).unwrap();

    // Cancellation after the verified local closure still precedes commit.
    probe.hold_after(1);
    let control = NativeTransferControl::new();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| remote.receive_cancellable(&clone, &control));
        probe.wait();
        assert_eq!(
            control.request_cancel(),
            NativeTransferCancelStatus::CancelRequested
        );
        probe.gate.resume();
        assert!(matches!(
            worker.join().unwrap(),
            Err(NativeRemoteError::Cancelled)
        ));
    });
    assert_eq!(clone.state().unwrap().operation.id(), &operation);

    // A mutable binding cannot forge the Operation witness for a new Product.
    let old = remote.bootstrap(&project.space_id).unwrap();
    let template: SyncTransactionRequest = serde_json::from_value(original.clone()).unwrap();
    let mut product = serde_json::to_value(
        template
            .products
            .iter()
            .find(|p| matches!(p, ProductEnvelope::Marker { .. }))
            .unwrap(),
    )
    .unwrap();
    let marker_id = format!("marker:{}", uuid::Uuid::new_v4());
    product["productId"] = marker_id.clone().into();
    product["record"]["markerId"] = marker_id.into();
    product["record"]["spaceId"] = serde_json::to_value(&project.space_id).unwrap();
    let target = &old.graph_root_step_ids[0];
    product["record"]["targetStepId"] = serde_json::to_value(target).unwrap();
    product["dependsOnStepIds"] = serde_json::json!([target]);
    let mut product: ProductEnvelope = serde_json::from_value(product).unwrap();
    let id = product.computed_object_id().unwrap();
    if let ProductEnvelope::Marker {
        product_object_id, ..
    } = &mut product
    {
        *product_object_id = id;
    }
    let mut request = template;
    request.space_id = project.space_id.clone();
    request.idempotency_key =
        IdempotencyKey::parse(format!("idempotency:{}", uuid::Uuid::new_v4())).unwrap();
    request.known_event_cursor = None;
    request.steps.clear();
    request.observations.clear();
    request.products = vec![product];
    request.view_mutation = None;
    request.request_digest = request.computed_request_digest().unwrap();
    let receipt: SyncTransactionReceipt = ok(server.transact(&request));
    assert_eq!(
        receipt.status,
        ReceiptStatus::Applied,
        "{:?}",
        receipt.rejections
    );
    let new = remote.bootstrap(&project.space_id).unwrap();
    assert_ne!(old.product_roots, new.product_roots);
    assert_eq!(old.current_repository_view, new.current_repository_view);
    let mut forged: serde_json::Value = serde_json::from_slice(&binding).unwrap();
    forged["observed"] = serde_json::to_value(new).unwrap();
    std::fs::write(&binding_path, serde_json::to_vec(&forged).unwrap()).unwrap();
    receive_anew(
        remote,
        &clone,
        probe,
        "a forged binding cannot hide a new Product",
    );

    // Obtain a new witnessed receive by publishing an actual change.
    std::fs::write(source_root.join("contents.txt"), b"new remote bytes").unwrap();
    source.capture().unwrap();
    applied(remote.publish(&source, LayerMutationMode::Advance));
    remote.receive(&clone).unwrap();
    probe.hold_after(1);
    std::thread::scope(|scope| {
        let worker =
            scope.spawn(|| remote.receive_cancellable(&clone, &NativeTransferControl::new()));
        probe.wait();
        std::fs::write(dest.join("contents.txt"), b"concurrent local bytes").unwrap();
        clone.capture().unwrap();
        probe.gate.resume();
        assert!(matches!(
            worker.join().unwrap(),
            Err(NativeRemoteError::Local(NativeClientError::StaleCapture))
        ));
    });
    assert_eq!(
        std::fs::read(dest.join("contents.txt")).unwrap(),
        b"concurrent local bytes"
    );
    receive_anew(remote, &clone, probe, "local capture cannot reuse witness");
    // A local rewrite retains different heads even with unchanged remote state.
    let rewrite_root = root.join("unchanged-rewrite");
    std::fs::create_dir(&rewrite_root).unwrap();
    let rewritten = remote
        .clone_into(&rewrite_root, &project.space_id, "Rewrite witness")
        .unwrap();
    std::fs::write(rewrite_root.join("contents.txt"), b"first local rewrite").unwrap();
    rewritten.capture().unwrap();
    let state = rewritten.state().unwrap();
    let first = state
        .view
        .worktrees()
        .iter()
        .find(|w| w.worktree_id() == rewritten.worktree_id())
        .unwrap()
        .base_step_id()
        .unwrap()
        .clone();
    std::fs::write(rewrite_root.join("contents.txt"), b"second local rewrite").unwrap();
    rewritten.capture().unwrap();
    let rewritten_step = rewritten
        .apply_rewrite(&rewritten.prepare_squash(&first).unwrap())
        .unwrap();
    receive_anew(
        remote,
        &rewritten,
        probe,
        "local rewrite cannot reuse witness",
    );
    assert!(
        rewritten
            .state()
            .unwrap()
            .view
            .layer_heads()
            .iter()
            .any(|heads| heads.step_ids().contains(&rewritten_step)),
        "local rewrite must not disappear"
    );

    // Epoch and authenticated principal changes always force revalidation.
    let epoch_root = root.join("unchanged-epoch");
    std::fs::create_dir(&epoch_root).unwrap();
    let epoch_clone = remote
        .clone_into(&epoch_root, &project.space_id, "Epoch witness")
        .unwrap();
    let before_epoch = remote
        .bootstrap(&project.space_id)
        .unwrap()
        .authorization_epoch;
    let password = "unchanged correct horse battery staple";
    let account = server.account("unchanged@example.com", password, "Unchanged member");
    server.grant(&project.space_id, &account, "member");
    assert!(
        remote
            .bootstrap(&project.space_id)
            .unwrap()
            .authorization_epoch
            > before_epoch
    );
    receive_anew(
        remote,
        &epoch_clone,
        probe,
        "epoch change cannot reuse witness",
    );
    let session = server.login("unchanged@example.com", password);
    let member = session.remote();
    let principal_root = root.join("unchanged-principal");
    std::fs::create_dir(&principal_root).unwrap();
    let principal_clone = remote
        .clone_into(&principal_root, &project.space_id, "Principal witness")
        .unwrap();
    receive_anew(
        &member,
        &principal_clone,
        probe,
        "principal change cannot reuse witness",
    );
    let revoked_root = root.join("unchanged-revoked");
    std::fs::create_dir(&revoked_root).unwrap();
    let revoked = member
        .clone_into(&revoked_root, &project.space_id, "Revoked witness")
        .unwrap();
    let before_operation = revoked.state().unwrap().operation.id().clone();
    let before_binding = std::fs::read(revoked.store_root().join("native-remote.json")).unwrap();
    // Hold the first authenticated response; revoke before local verification
    // and the second bootstrap, which must independently reject this session.
    probe.hold_after(0);
    std::thread::scope(|scope| {
        let worker =
            scope.spawn(|| member.receive_cancellable(&revoked, &NativeTransferControl::new()));
        probe.wait();
        let response = session.request("POST", "/v3/auth/logout").send().unwrap();
        assert!(response.status().is_success());
        probe.gate.resume();
        let result = worker.join().unwrap();
        assert!(
            matches!(
                result,
                Err(NativeRemoteError::Http(401) | NativeRemoteError::Service { status: 401, .. })
            ),
            "revoked second authentication must fail"
        );
    });
    assert_eq!(revoked.state().unwrap().operation.id(), &before_operation);
    assert_eq!(
        std::fs::read(revoked.store_root().join("native-remote.json")).unwrap(),
        before_binding
    );
    eprintln!(
        "unchanged receive: zero downloads, corruption, cancellation, rewrite, capture, Product-only forged witness, epoch/principal and revoked second authentication PASS"
    );
}
