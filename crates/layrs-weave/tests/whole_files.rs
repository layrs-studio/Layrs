#![cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
//! Files that no Lens can merge are merged by their lines.
#[path = "support/project_lens.rs"]
#[allow(dead_code)]
mod project_lens;
use layrs_core::scm::*;
use layrs_sync::v3::ResolutionFailureAction;
use layrs_weave::{
    graph_merge::*,
    reconciliation::{FailureAction, FileMergePolicy},
};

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
fn a_file_that_its_lens_cannot_merge_is_merged_by_its_lines() {
    let changed = |text: &str| [text.into(), format!("A{text}"), format!("{text}Z")];
    let versions = [
        ("large.ts", changed(&"one more line\n".repeat(400_000))),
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

    let host = project_lens::host(&project_lens::trapping(), Default::default());
    let merged = |policy| {
        let [theirs, ours] = [&theirs, &ours].map(std::slice::from_ref);
        let mode = MergeMode::Sandboxed(&host);
        plan_graph_merge(
            &objects,
            None,
            theirs,
            ours,
            policy,
            Default::default(),
            mode,
        )
    };
    // The Lens is called, and has no answer.
    let strict = FileMergePolicy {
        unsupported: FailureAction::Reject,
        ..FileMergePolicy::default()
    };
    assert!(merged(strict).is_err());
    let plan = merged(FileMergePolicy::default()).unwrap();

    let result = plan.installation_bundle().unwrap();
    let root = result
        .trees
        .iter()
        .find(|tree| tree.id() == plan.step().root_tree_id())
        .unwrap();
    for (name, [base, ..]) in &versions {
        let merged = root.entry_named(name).unwrap().target();
        let expected = format!("A{base}Z");
        let expected = FileId::from_bytes(expected.as_bytes());
        assert_eq!(merged.file_id(), Some(&expected), "{name}");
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
    // No answer of a Lens is in the result.
    assert!(receipt.lens_executions.is_empty());
}
