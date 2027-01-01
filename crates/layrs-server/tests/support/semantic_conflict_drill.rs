#[path = "semantic_conflict_adversarial.rs"]
mod adversarial;
#[path = "../../../layrs-weave/tests/support/project_lens.rs"]
#[allow(dead_code)]
mod project_lens;
#[path = "semantic_review_drill.rs"]
mod review;
// Real pinned WASM -> TLS -> independent Store -> partial/final resolution.
use crate::endpoint::{Endpoint, applied, ok};
use base64::Engine;
use layrs_client_core::native_scm::{NativeRemote, NativeWorkspace};
use layrs_core::scm::{ConflictId, ObjectId, SpaceId, StepId};
use layrs_sync::v3::LayerMutationMode;
use layrs_weave::graph_merge::ConflictBlockResolution;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

fn choices(
    doc: &serde_json::Value,
    index: usize,
) -> BTreeMap<ConflictId, BTreeMap<ObjectId, ConflictBlockResolution>> {
    let block = &doc["blocks"][index];
    BTreeMap::from([(
        ConflictId::parse(doc["conflictId"].as_str().unwrap()).unwrap(),
        BTreeMap::from([(
            ObjectId::parse(block["blockId"].as_str().unwrap()).unwrap(),
            ConflictBlockResolution::SelectTerm(
                ObjectId::parse(block["baseValues"][0]["termId"].as_str().unwrap()).unwrap(),
            ),
        )]),
    )])
}

fn head(workspace: &NativeWorkspace) -> StepId {
    let state = workspace.state().unwrap();
    let mut worktrees = state.view.worktrees().iter();
    let worktree = worktrees.find(|w| w.worktree_id() == workspace.worktree_id());
    worktree.unwrap().base_step_id().unwrap().clone()
}

/// Installs the Lens on the server, for the `.ts` files of this Space.
fn install(server: &Endpoint, space: &SpaceId, module: &[u8]) {
    let bytes = base64::engine::general_purpose::STANDARD.encode(module);
    let file = json!({"path":"reconcile.wasm", "bytesBase64":bytes});
    let manifest = project_lens::manifest(module);
    let packet = json!({"manifest":manifest, "files":[file], "approveUnsigned":true});
    let installed: Value = ok(server.post("/v3/lenses", packet));
    let association = json!({"extension":".ts", "lensId":manifest.id});
    let pins =
        json!({"expectedRevision":0, "pins":[installed["pin"]], "associations":[association]});
    ok::<Value>(server.put(&format!("/v3/spaces/{space}/lenses"), pins));
}

pub fn run(
    remote: &NativeRemote,
    root: &Path,
    server: &Endpoint,
    lose_response: &std::sync::atomic::AtomicBool,
) {
    let aroot = root.join("blocks-author");
    let broot = root.join("blocks-reader");
    std::fs::create_dir(&aroot).unwrap();
    std::fs::create_dir(&broot).unwrap();
    let original = b"zero\r\nsame\r\nzero\r\n";
    std::fs::write(aroot.join("code.ts"), original).unwrap();
    let a = NativeWorkspace::initialize(&aroot, "Shared blocks").unwrap();
    a.create_layer("review-target").unwrap();
    let review_layer = a
        .state()
        .unwrap()
        .layers
        .iter()
        .find(|l| l.name() == "review-target")
        .unwrap()
        .id()
        .clone();
    a.create_layer("topic").unwrap();
    a.switch_layer("topic").unwrap();
    std::fs::write(aroot.join("code.ts"), "\u{e9}\r\nsame\r\n\u{e9}\r\n").unwrap();
    a.capture().unwrap();
    let source = head(&a);
    a.switch_layer("main").unwrap();
    std::fs::write(aroot.join("code.ts"), b"B\r\nsame\r\nB\r\n").unwrap();
    a.capture().unwrap();
    let main = head(&a);
    let layer = a
        .state()
        .unwrap()
        .layers
        .iter()
        .find(|l| l.name() == "main")
        .unwrap()
        .id()
        .clone();
    // The order in which the Lens gets the sides.
    let mut sides = [(&source, "\u{e9}\r\n"), (&main, "B\r\n")];
    sides.sort();
    let block = ["zero\r\n", sides[0].1, sides[1].1];
    let answer = project_lens::conflict(&[&block, &["same\r\n"], &block]);
    let module = project_lens::answering(answer);
    let host = project_lens::host(&module, Default::default());
    let preview = a
        .preview_sandboxed_merge(
            std::slice::from_ref(&source),
            &layer,
            project_lens::policy(),
            Default::default(),
            &host,
        )
        .unwrap();
    let initial = preview
        .plan()
        .conflicts()
        .values()
        .next()
        .unwrap()
        .document()
        .clone();
    assert_eq!(initial["blocks"].as_array().unwrap().len(), 2);
    let accepted = a.accept_merge(&preview).unwrap();
    assert!(!accepted.materialized);
    let provision = remote
        .provision(&a, "semantic-sync", "blocks", None)
        .unwrap();
    install(server, &provision.space_id, &module);
    lose_response.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        remote.publish(&a, LayerMutationMode::Advance),
        Err(layrs_client_core::native_scm::NativeRemoteError::Http(502))
    ));
    let binding: serde_json::Value =
        serde_json::from_slice(&std::fs::read(a.store_root().join("native-remote.json")).unwrap())
            .unwrap();
    let seed = serde_json::from_value(binding["pending"].clone()).unwrap();
    applied(remote.publish(&a, LayerMutationMode::Advance));
    adversarial::run(remote, server, &seed, &initial);
    let mut review = review::Review::start(remote, server, &seed, review_layer, &accepted.step_id);
    let b = remote
        .clone_into(&broot, &provision.space_id, "Blocks clone")
        .unwrap();
    let doc = b.layer_conflicts(&layer).unwrap()[0]["document"].clone();
    assert_eq!(doc, initial);
    let preview = b
        .preview_conflict_blocks(&layer, &choices(&doc, 0), Default::default())
        .unwrap();
    let partial_result = b.accept_conflict_resolution(&preview).unwrap();
    assert!(!partial_result.materialized);
    applied(remote.publish(&b, LayerMutationMode::Advance));
    adversarial::reject_rollback(remote, server, &seed, partial_result.step_id.clone());
    review.partial(remote, &partial_result.step_id);
    drop(b);
    let b = NativeWorkspace::open(&broot).unwrap();
    let partial = b.layer_conflicts(&layer).unwrap()[0]["document"].clone();
    assert_eq!(partial["resolutionState"], "partial");
    assert_eq!(partial["bases"], initial["bases"]);
    assert_eq!(partial["sides"], initial["sides"]);
    assert!(!remote.receive(&a).unwrap().materialized);
    assert_eq!(a.layer_conflicts(&layer).unwrap()[0]["document"], partial);
    let preview = b
        .preview_conflict_blocks(&layer, &choices(&partial, 1), Default::default())
        .unwrap();
    let final_result = b.accept_conflict_resolution(&preview).unwrap();
    assert!(final_result.materialized);
    assert_eq!(std::fs::read(broot.join("code.ts")).unwrap(), original);
    applied(remote.publish(&b, LayerMutationMode::Advance));
    assert!(remote.receive(&a).unwrap().materialized);
    assert_eq!(std::fs::read(aroot.join("code.ts")).unwrap(), original);
    assert!(a.layer_conflicts(&layer).unwrap().is_empty());
    review.finish(remote, &final_result.step_id);
}
