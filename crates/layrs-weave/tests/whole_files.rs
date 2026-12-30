#![cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
//! Files that no Lens can merge, in one merge with one that merges.
use layrs_core::scm::*;
use layrs_lens_sdk::{LensManifest, sha256_digest};
use layrs_sync::v3::ResolutionFailureAction;
use layrs_weave::{
    graph_merge::*,
    reconciliation::FileMergePolicy,
    wasm_host::{SandboxLimits, WasmHost},
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// A Lens with the right exports whose `layrs_reconcile` is `unreachable`.
fn trapping_module() -> Vec<u8> {
    [
        &b"\0asm\x01\0\0\0"[..],
        b"\x01\x0c\x02\x60\x01\x7f\x01\x7f\x60\x02\x7f\x7f\x01\x7e",
        b"\x03\x03\x02\x00\x01",
        b"\x05\x03\x01\x00\x01",
        b"\x07\x2d\x03\x06memory\x02\x00",
        b"\x0elayrs_allocate\x00\x00\x0flayrs_reconcile\x00\x01",
        b"\x0a\x0a\x02\x04\x00\x41\x10\x0b\x03\x00\x00\x0b",
    ]
    .concat()
}

/// The host of a project whose code Lens always traps.
fn host() -> WasmHost {
    let packets: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../../../deploy/lenses/builtin-packets.json")).unwrap();
    let code = packets
        .iter()
        .find(|packet| packet["manifest"]["id"] == "layrs.code")
        .unwrap();
    let mut manifest: LensManifest = serde_json::from_value(code["manifest"].clone()).unwrap();
    let module = trapping_module();
    let bundle = manifest.bundle.as_mut().unwrap();
    bundle.entrypoints.reconcile.as_mut().unwrap().digest = sha256_digest(&module);
    bundle.signature = None;
    manifest.digest = None;
    manifest.digest = Some(sha256_digest(&canonical_json(&manifest).unwrap()));

    let executable = Path::new(env!("CARGO_BIN_EXE_layrs-lens-worker"));
    let digest = sha256_digest(&std::fs::read(executable).unwrap());
    WasmHost::open(executable, &digest, SandboxLimits::default())
        .unwrap()
        .with_package(manifest, module)
        .unwrap()
}

fn step(objects: &mut MergeObjects, files: &[(&str, String)], parents: &[StepId]) -> StepId {
    let entries = files.iter().map(|(name, content)| {
        let id = FileId::from_bytes(content.as_bytes());
        objects
            .files
            .insert(id.clone(), content.clone().into_bytes());
        TreeEntry::new(
            RepoPathComponent::parse(*name).unwrap(),
            TreeEntryTarget::file(id),
            false,
        )
    });
    let tree = Tree::new(entries.collect()).unwrap();
    let step = Step::new(parents.to_vec(), tree.id().clone()).unwrap();
    objects.trees.insert(tree.id().clone(), tree);
    let id = step.id().clone();
    objects.steps.insert(id.clone(), step);
    id
}

#[test]
fn a_file_that_its_lens_cannot_merge_is_one_conflict_beside_the_merged_files() {
    let changed = |text: &str| [text.into(), format!("A{text}"), format!("{text}Z")];
    let line = "q".repeat(16 * 1024);
    let versions = [
        ("fuel.txt", changed(&format!("{line}\nmiddle\n{line}"))),
        ("large.txt", changed(&"one more line\n".repeat(400_000))),
        ("many.txt", changed(&"line\n".repeat(2_000))),
        ("small.txt", changed("a\nb\nc\n")),
        ("trap.ts", changed("a\nb\nc\n")),
    ];
    let side = |index: usize| {
        versions
            .each_ref()
            .map(|(name, v)| (*name, v[index].clone()))
    };
    let mut objects = MergeObjects::default();
    let base = step(&mut objects, &side(0), &[]);
    let ours = step(&mut objects, &side(1), std::slice::from_ref(&base));
    let theirs = step(&mut objects, &side(2), std::slice::from_ref(&base));

    let limits = GraphMergeLimits::default();
    let plan = plan_graph_merge(
        &objects,
        None,
        std::slice::from_ref(&theirs),
        std::slice::from_ref(&ours),
        FileMergePolicy::default(),
        limits,
        MergeMode::Sandboxed(&host()),
    )
    .unwrap();

    let result = plan.installation_bundle().unwrap();
    let root = result
        .trees
        .iter()
        .find(|tree| tree.id() == plan.step().root_tree_id())
        .unwrap();
    let merged = root.entry_named("small.txt").unwrap().target();
    assert_eq!(
        merged.file_id().unwrap(),
        &FileId::from_bytes(b"Aa\nb\nc\nZ")
    );
    let conflicts: BTreeMap<_, _> = root
        .entries()
        .iter()
        .filter_map(|entry| Some((entry.name().as_str(), entry.target().conflict_id()?)))
        .collect();
    let whole = ["fuel.txt", "large.txt", "many.txt", "trap.ts"];
    assert!(conflicts.keys().eq(&whole));
    for (name, contents) in &versions {
        let Some(id) = conflicts.get(name) else {
            continue;
        };
        let document = plan.conflicts()[*id].document();
        assert!(document["blocks"].as_array().unwrap().is_empty(), "{name}");
        let terms = ["bases", "sides"].map(|role| document[role].as_array().unwrap());
        let kept: BTreeSet<_> = terms
            .into_iter()
            .flatten()
            .map(|term| term["values"][0]["value"]["objectId"].as_str().unwrap())
            .collect();
        let expected = contents
            .each_ref()
            .map(|c| FileId::from_bytes(c.as_bytes()));
        assert_eq!(
            kept,
            expected.iter().map(FileId::as_str).collect(),
            "{name}"
        );
    }

    let receipt = plan
        .accepted_receipt(ReceiptContext {
            space_id: SpaceId::parse("space:test").unwrap(),
            operation_id: OperationId::parse("operation:test").unwrap(),
            created_at: Timestamp::parse("2026-09-20T00:00:00Z").unwrap(),
            gate_snapshot_id: None,
        })
        .unwrap();
    let policy = &receipt.determinism_profile.resolution_policy;
    let fallback = ResolutionFailureAction::StructuralFallback;
    assert_eq!(policy.on_quota_exceeded, fallback);
    assert_eq!(policy.on_trap, fallback);
    assert_eq!(policy.on_invalid_output, fallback);
    // What depends on the machine still ends the merge.
    assert_eq!(policy.on_timeout, ResolutionFailureAction::Reject);
    // No Lens was asked to read the large file.
    let mut executed: Vec<_> = receipt
        .lens_executions
        .iter()
        .map(|e| e.path.as_str())
        .collect();
    executed.sort();
    assert_eq!(executed, ["fuel.txt", "many.txt", "small.txt", "trap.ts"]);

    // Every conflict closes on one of its own versions.
    objects
        .steps
        .insert(plan.step().id().clone(), plan.step().clone());
    for tree in &result.trees {
        objects.trees.insert(tree.id().clone(), tree.clone());
    }
    for chunk in &result.chunks {
        let bytes = chunk.bytes().to_vec();
        objects.files.insert(FileId::from_bytes(&bytes), bytes);
    }
    objects.conflicts.extend(plan.conflicts().clone());
    let choices = conflicts
        .values()
        .map(|id| {
            let term = &plan.conflicts()[*id].document()["sides"][0]["termId"];
            (
                (*id).clone(),
                ObjectId::parse(term.as_str().unwrap()).unwrap(),
            )
        })
        .collect();
    let resolved = resolve_conflicts(
        &objects,
        None,
        plan.step().id(),
        ConflictChoices::Terms(&choices),
        limits,
    )
    .unwrap();
    assert!(resolved.conflicts.is_empty());
}
