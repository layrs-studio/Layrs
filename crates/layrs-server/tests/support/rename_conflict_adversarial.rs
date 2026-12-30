use crate::endpoint::Endpoint;
use layrs_client_core::native_scm::NativeRemote;
use layrs_core::scm::{
    ConflictId, FileId, RepoPathComponent, Step, StepId, Tree, TreeEntry, TreeEntryTarget,
};
use layrs_sync::v3::*;
use serde_json::Value;

fn rehash(value: &mut Value, field: &str, domain: &str) {
    value.as_object_mut().unwrap().remove(field);
    let mut hash = blake3::Hasher::new();
    hash.update(domain.as_bytes());
    hash.update(&[0]);
    hash.update(&serde_jcs::to_vec(value).unwrap());
    value[field] = format!("blake3:{}", hash.finalize()).into();
}
pub fn run(
    remote: &NativeRemote,
    server: &Endpoint,
    seed: &SyncTransactionRequest,
    document: &Value,
) {
    let before = remote.bootstrap(&seed.space_id).unwrap();
    let parent = seed
        .products
        .iter()
        .find_map(|p| match p {
            ProductEnvelope::Weave { record, .. } => Some(record.result_step_id.clone()),
            _ => None,
        })
        .unwrap();
    for case in 0..4 {
        let mut document = document.clone();
        if case == 2 {
            // Keep every intrinsic hash valid while lying about a base File.
            let value = document["bases"][0]["values"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|v| v["value"]["kind"] == "file")
                .unwrap();
            value["value"]["objectId"] = FileId::from_bytes(b"changed").as_str().into();
            rehash(
                &mut document["bases"][0],
                "termId",
                "layrs-conflict-term-v1",
            );
            rehash(&mut document, "conflictId", "layrs-conflict-v1");
        }
        let parsed = layrs_weave::graph_merge::PlannedConflict::from_canonical_bytes(
            &serde_jcs::to_vec(&document).unwrap(),
        )
        .unwrap();
        let conflict = ConflictId::parse(document["conflictId"].as_str().unwrap()).unwrap();
        if case == 2 {
            assert!(server.upload(
                &seed.space_id,
                &seed.client_id,
                ObjectKind::Conflict,
                conflict.as_str(),
                serde_jcs::to_vec(&document).unwrap(),
            ));
        }
        let mut paths = parsed
            .anchor_paths()
            .unwrap()
            .into_iter()
            .map(|p| p.as_str().to_owned())
            .collect::<Vec<_>>();
        if case == 0 {
            paths.pop();
        } // A single surviving anchor may not stand for all placements.
        if case == 1 {
            paths[0] = "wrong".into();
        }
        let upload = |entries| {
            let tree = Tree::new(entries).unwrap();
            let (space, client) = (&seed.space_id, &seed.client_id);
            let (id, bytes) = (tree.id().as_str(), serde_jcs::to_vec(&tree).unwrap());
            server.upload(space, client, ObjectKind::Tree, id, bytes);
            tree.id().clone()
        };
        let entry = |name: &str, target| {
            TreeEntry::new(RepoPathComponent::parse(name).unwrap(), target, false)
        };
        let anchor = |name: &str| entry(name, TreeEntryTarget::conflict(conflict.clone()));
        let anchors = paths.iter().map(|path| match path.split_once('/') {
            Some((folder, name)) => {
                entry(folder, TreeEntryTarget::tree(upload(vec![anchor(name)])))
            }
            None => anchor(path),
        });
        let tree = upload(anchors.collect());
        let parent = if case == 3 {
            StepId::parse(
                document["bases"][0]["provenance"]["stepId"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap()
        } else {
            parent.clone()
        };
        let mut request = seed.clone();
        request.idempotency_key = IdempotencyKey::parse(uuid::Uuid::new_v4().to_string()).unwrap();
        request.steps = vec![Step::new(vec![parent], tree).unwrap()];
        request.products.clear();
        request.view_mutation = None;
        request.known_event_cursor = None;
        server.refused(&mut request, &format!("case {case}"));
    }
    let after = remote.bootstrap(&seed.space_id).unwrap();
    assert_eq!(
        before.current_repository_view,
        after.current_repository_view
    );
    assert_eq!(before.graph_root_step_ids, after.graph_root_step_ids);
    assert_eq!(before.product_roots, after.product_roots);
}
