#[cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
#[path = "../../layrs-weave/tests/support/project_lens.rs"]
#[allow(dead_code)]
mod project_lens;
mod temp_dir;

use layrs_client_core::native_scm::*;
use layrs_core::scm::*;
use layrs_lens_sdk::{sha256_digest, LensReconcileContent, LensReconcileResult};
use layrs_store::scm::*;
use layrs_store_local::scm_v1::{self, materialize::*, NativeScmReader};
use layrs_sync::v3::ProductEnvelope;
use layrs_weave::{graph_merge::GraphMergeLimits, reconciliation::*};
use std::fs;
use temp_dir::TempDir;

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        let p = TempDir::best_effort("accept");
        fs::write(p.join("code.ts"), b"a\nb\nc\n").unwrap();
        fs::write(p.join("b"), b"old\n").unwrap();
        Self(p)
    }
    fn workspace(&self) -> NativeWorkspace {
        NativeWorkspace::initialize(&self.0, "merge accept").unwrap()
    }
    fn write(&self, path: &str, bytes: &[u8]) {
        fs::write(self.0.join(path), bytes).unwrap();
    }
}
fn head(w: &NativeWorkspace) -> StepId {
    w.state()
        .unwrap()
        .view
        .worktrees()
        .iter()
        .find(|s| s.worktree_id() == w.worktree_id())
        .unwrap()
        .base_step_id()
        .unwrap()
        .clone()
}
fn layer(w: &NativeWorkspace) -> LayerId {
    w.state()
        .unwrap()
        .layers
        .iter()
        .find(|l| l.name() == "main")
        .unwrap()
        .id()
        .clone()
}
fn policy() -> FileMergePolicy {
    FileMergePolicy {
        unsupported: FailureAction::StructuralFallback,
        quota: FailureAction::Reject,
        limits: FileMergeLimits::default(),
    }
}

#[test]
fn variant_comparison_preserves_absence_empty_binary_newlines_and_read_only_history() {
    for (left, right, available) in [
        (Some(b"".as_slice()), Some("é\r\nfin".as_bytes()), true),
        (
            Some(b"\0\xff".as_slice()),
            Some(b"text\n".as_slice()),
            false,
        ),
        (None, Some(b"changed\n".as_slice()), true),
    ] {
        let f = Fixture::new();
        let w = f.workspace();
        w.create_layer("topic").unwrap();
        w.switch_layer("topic").unwrap();
        match left {
            Some(bytes) => f.write("code.ts", bytes),
            None => fs::remove_file(f.0.join("code.ts")).unwrap(),
        }
        w.capture().unwrap();
        let source = head(&w);
        w.switch_layer("main").unwrap();
        f.write("code.ts", right.unwrap());
        w.capture().unwrap();
        let preview = w
            .preview_structural_merge(
                std::slice::from_ref(&source),
                &layer(&w),
                policy(),
                GraphMergeLimits::default(),
            )
            .unwrap();
        w.accept_merge(&preview).unwrap();
        let documents = w.layer_conflicts(&layer(&w)).unwrap();
        let conflict = &documents[0];
        let id = ConflictId::parse(conflict["conflictId"].as_str().unwrap()).unwrap();
        let sides = conflict["document"]["sides"].as_array().unwrap();
        let before = ObjectId::parse(
            sides
                .iter()
                .find(|side| side["provenance"]["stepId"] == source.as_str())
                .unwrap()["termId"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let after = ObjectId::parse(
            sides
                .iter()
                .find(|side| side["termId"] != before.as_str())
                .unwrap()["termId"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let operation = w.state().unwrap().operation.id().clone();
        let compared = w
            .compare_conflict_variants(&layer(&w), &id, &before, &after)
            .unwrap();
        assert_eq!(compared["available"], available);
        assert_eq!(compared["beforeTerm"], before.as_str());
        assert_eq!(compared["afterTerm"], after.as_str());
        if available {
            assert_eq!(
                compared["changes"][0]["beforeBytes"],
                left.map(|bytes| bytes.len())
                    .map_or(serde_json::Value::Null, |length| serde_json::json!(length))
            );
            assert_eq!(compared["changes"][0]["afterBytes"], right.unwrap().len());
            assert!(compared["changes"][0]["textDiff"]
                .as_array()
                .unwrap()
                .iter()
                .any(|line| line["op"] == "insert"));
        } else {
            assert!(compared["changes"].is_null());
            assert_eq!(compared["before"]["byteLength"], 2);
        }
        assert_eq!(w.state().unwrap().operation.id(), &operation);
        assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), right.unwrap());
        let unknown = ObjectId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
        assert!(w
            .compare_conflict_variants(&layer(&w), &id, &unknown, &after)
            .is_err());
    }
}
fn branch(f: &Fixture, w: &NativeWorkspace) -> StepId {
    w.create_layer("topic").unwrap();
    w.switch_layer("topic").unwrap();
    f.write("code.ts", b"A\nb\nc\n");
    w.capture().unwrap();
    let source = head(w);
    w.switch_layer("main").unwrap();
    source
}
fn clean(f: &Fixture, w: &NativeWorkspace) -> NativeMergePreview {
    let source = branch(f, w);
    f.write("b", b"new\n");
    w.capture().unwrap();
    w.preview_structural_merge(&[source], &layer(w), policy(), GraphMergeLimits::default())
        .unwrap()
}

#[cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn wasm_semantic_acceptance_persists_exact_module_and_enforced_budgets() {
    use layrs_weave::wasm_host::{self, SandboxLimits};
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"a\nb\nC\n");
    w.capture().unwrap();
    let answer = LensReconcileContent::present("the Lens\n");
    let module = project_lens::answering(LensReconcileResult::auto_resolved("", answer));
    let host = project_lens::host(&module, SandboxLimits::default());
    let preview = w
        .preview_sandboxed_merge(
            &[source],
            &layer(&w),
            policy(),
            GraphMergeLimits::default(),
            &host,
        )
        .unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert!(accepted.materialized);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"the Lens\n");
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let product = reader
        .get_product(&accepted.product_object_id)
        .unwrap()
        .unwrap();
    let ProductEnvelope::Weave { record, .. } = product.envelope() else {
        panic!("Weave expected")
    };
    wasm_host::validate_receipt_host(record).unwrap();
    assert_eq!(record.lens_executions.len(), 1);
    assert_eq!(
        record.lens_executions[0].implementation_digest.as_str(),
        sha256_digest(&module)
    );
    assert_eq!(
        record.determinism_profile.limits.max_memory_bytes,
        SandboxLimits::default().process.memory_bytes as u64
    );
    assert_eq!(
        record.determinism_profile.limits.max_fuel.as_ref(),
        Some(&SandboxLimits::default().fuel)
    );
    assert!(w.accept_merge(&preview).unwrap().already_accepted);
}

#[cfg(any(windows, all(target_os = "linux", target_arch = "x86_64")))]
#[test]
fn wasm_conflict_receipt_preserves_projection_and_failed_budget_changes_nothing() {
    use layrs_weave::wasm_host::SandboxLimits;
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"OTHER\nb\nc\n");
    w.capture().unwrap();
    let before = w.state().unwrap();
    let module = project_lens::answering(project_lens::conflict(&[
        &["a\n", "OTHER\n", "A\n"],
        &["b\nc\n"],
    ]));
    let fuel = 1;
    let low = SandboxLimits {
        fuel,
        ..Default::default()
    };
    let low = project_lens::host(&module, low);
    assert!(w
        .preview_sandboxed_merge(
            std::slice::from_ref(&source),
            &layer(&w),
            policy(),
            GraphMergeLimits::default(),
            &low
        )
        .is_err());
    assert_eq!(w.state().unwrap().operation.id(), before.operation.id());
    let host = project_lens::host(&module, SandboxLimits::default());
    let preview = w
        .preview_sandboxed_merge(
            &[source],
            &layer(&w),
            policy(),
            GraphMergeLimits::default(),
            &host,
        )
        .unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert!(!accepted.materialized);
    assert_eq!(accepted.conflict_ids.len(), 1);
    let document = &w.layer_conflicts(&layer(&w)).unwrap()[0]["document"];
    assert_eq!(document["lensPin"]["lensId"], "acme.code");
    assert_eq!(document["blocks"].as_array().unwrap().len(), 1);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"OTHER\nb\nc\n");
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let product = reader
        .get_product(&accepted.product_object_id)
        .unwrap()
        .unwrap();
    let ProductEnvelope::Weave { record, .. } = product.envelope() else {
        panic!("Weave expected")
    };
    assert_eq!(
        record.lens_executions[0].conflict_id.as_ref(),
        Some(&accepted.conflict_ids[0])
    );
}

#[test]
fn clean_acceptance_materializes_and_persists_canonical_receipt_with_replay() {
    let f = Fixture::new();
    let w = f.workspace();
    let preview = clean(&f, &w);
    let accepted = w.accept_merge(&preview).unwrap();
    assert!(accepted.materialized);
    assert!(!accepted.already_accepted);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"A\nb\nc\n");
    assert_eq!(fs::read(f.0.join("b")).unwrap(), b"new\n");
    let state = w.state().unwrap();
    assert_eq!(state.operation.kind(), OperationKind::Weave);
    assert_eq!(head(&w), accepted.step_id);
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader.products_in_space(state.space.id()).unwrap(),
        std::slice::from_ref(&accepted.product_object_id)
    );
    let product = reader
        .get_product(&accepted.product_object_id)
        .unwrap()
        .unwrap();
    let ProductEnvelope::Weave { record, .. } = product.envelope() else {
        panic!("Weave expected")
    };
    assert_eq!(record.result_step_id, accepted.step_id);
    assert_eq!(record.operation_id, accepted.operation_id);
    assert!(record.lens_executions.is_empty());
    assert_eq!(
        record.determinism_profile.host_policy.id,
        "layrs.no-lens-execution"
    );
    let mut forged = product.envelope().clone();
    if let ProductEnvelope::Weave { record, .. } = &mut forged {
        record.weave_id = ObjectId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
    }
    let forged_id = forged.computed_object_id().unwrap();
    if let ProductEnvelope::Weave {
        product_object_id, ..
    } = &mut forged
    {
        *product_object_id = forged_id;
    }
    assert!(CanonicalProduct::from_envelope(forged).is_err());
    let retry = w.accept_merge(&preview).unwrap();
    assert!(retry.already_accepted);
    assert_eq!(retry.operation_id, accepted.operation_id);
}

/// A conflicting merge into a folder with an unrelated working change is
/// refused before anything is written: resolving or undoing a Conflicted
/// Worktree needs the folder equal to its base.
#[test]
fn conflicting_merge_refuses_a_folder_with_working_changes() {
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"OTHER\nb\nc\n");
    w.capture().unwrap();
    let old = w.state().unwrap().operation.id().clone();
    let preview = w
        .preview_structural_merge(
            &[source.clone()],
            &layer(&w),
            policy(),
            GraphMergeLimits::default(),
        )
        .unwrap();
    f.write("unrelated.txt", b"uncommitted\n");
    assert!(w.accept_merge(&preview).is_err());
    assert_eq!(w.state().unwrap().operation.id(), &old);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"OTHER\nb\nc\n");
    assert_eq!(
        fs::read(f.0.join("unrelated.txt")).unwrap(),
        b"uncommitted\n"
    );
    // Once the change is captured, the same merge is accepted, Conflicted.
    w.capture().unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    assert_eq!(w.accept_merge(&preview).unwrap().conflict_ids.len(), 1);
}

#[test]
fn structural_conflict_keeps_honest_old_projection_and_persists_variants() {
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"OTHER\nb\nc\n");
    w.capture().unwrap();
    let before = w.state().unwrap();
    let old = before
        .view
        .worktrees()
        .iter()
        .find(|s| s.worktree_id() == w.worktree_id())
        .unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert!(!accepted.materialized);
    assert_eq!(accepted.conflict_ids.len(), 1);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"OTHER\nb\nc\n");
    let state = w.state().unwrap();
    let current = state
        .view
        .worktrees()
        .iter()
        .find(|s| s.worktree_id() == w.worktree_id())
        .unwrap();
    assert_eq!(current.status(), WorktreeStatus::Conflicted);
    assert_eq!(current.base_step_id(), old.base_step_id());
    assert_eq!(current.materialized_tree_id(), old.materialized_tree_id());
    assert_eq!(
        state
            .view
            .layer_heads()
            .iter()
            .find(|h| h.layer_id() == &layer(&w))
            .unwrap()
            .step_ids(),
        [accepted.step_id]
    );
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert!(reader
        .get_conflict(&accepted.conflict_ids[0])
        .unwrap()
        .is_some());
    assert!(reader
        .get_product(&accepted.product_object_id)
        .unwrap()
        .is_some());
}

#[test]
fn a_merge_into_a_file_with_working_changes_is_not_accepted() {
    let f = Fixture::new();
    let w = f.workspace();
    let preview = clean(&f, &w);
    let old = w.state().unwrap().operation.id().clone();
    f.write("code.ts", b"uncommitted\n");
    assert!(w.accept_merge(&preview).is_err());
    assert_eq!(w.state().unwrap().operation.id(), &old);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"uncommitted\n");
}

/// A graph-only join writes no file: a working change is carried as git's
/// merge carries it, neither refused nor recorded.
#[test]
fn graph_only_join_carries_dirty_files_unrecorded() {
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"intermediate\n");
    w.capture().unwrap();
    f.write("code.ts", b"A\nb\nc\n");
    w.capture().unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let old = w.state().unwrap().operation.id().clone();
    f.write("code.ts", b"uncommitted\n");
    w.accept_merge(&preview).unwrap();
    assert_ne!(w.state().unwrap().operation.id(), &old);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"uncommitted\n");
    assert!(w.is_dirty().unwrap());
}

struct Fail(MaterializationPoint);
impl MaterializationFaults for Fail {
    fn check(&self, p: MaterializationPoint) -> std::io::Result<()> {
        if p == self.0 {
            Err(std::io::Error::other("injected crash"))
        } else {
            Ok(())
        }
    }
}
#[test]
fn crash_around_atomic_metadata_recovers_and_retries_once() {
    for point in [
        MaterializationPoint::BeforeMetadata,
        MaterializationPoint::AfterMetadata,
    ] {
        let f = Fixture::new();
        let w = f.workspace();
        let preview = clean(&f, &w);
        let old = w.state().unwrap().operation.id().clone();
        assert!(w.accept_merge_with_faults(&preview, &Fail(point)).is_err());
        w.recover().unwrap();
        if point == MaterializationPoint::BeforeMetadata {
            assert_eq!(w.state().unwrap().operation.id(), &old);
        }
        let accepted = w.accept_merge(&preview).unwrap();
        assert_eq!(
            accepted.already_accepted,
            point == MaterializationPoint::AfterMetadata
        );
        assert_eq!(head(&w), accepted.step_id);
        assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"A\nb\nc\n");
    }
}

#[test]
fn partial_then_complete_resolution_preserves_ancestry_and_old_conflict() {
    let f = Fixture::new();
    let w = f.workspace();
    w.create_layer("topic").unwrap();
    w.switch_layer("topic").unwrap();
    f.write("code.ts", b"source a\n");
    f.write("b", b"source b\n");
    w.capture().unwrap();
    let source = head(&w);
    w.switch_layer("main").unwrap();
    f.write("code.ts", b"target a\n");
    f.write("b", b"target b\n");
    w.capture().unwrap();
    let old = head(&w);
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let choices = preview
        .plan()
        .conflicts()
        .iter()
        .map(|(id, c)| {
            (
                id.clone(),
                ObjectId::parse(c.document()["bases"][0]["termId"].as_str().unwrap()).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(choices.len(), 2);
    let accepted = w.accept_merge(&preview).unwrap();
    let first = w
        .preview_conflict_resolution(
            &layer(&w),
            &[choices[0].clone()].into_iter().collect(),
            GraphMergeLimits::default(),
        )
        .unwrap();
    let partial = w.accept_conflict_resolution(&first).unwrap();
    assert_eq!(partial.conflict_ids.len(), 1);
    assert!(!partial.materialized);
    assert_eq!(head(&w), old);
    let stale = w
        .preview_conflict_resolution(
            &layer(&w),
            &[choices[1].clone()].into_iter().collect(),
            GraphMergeLimits::default(),
        )
        .unwrap();
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"target a\n");
    assert_eq!(fs::read(f.0.join("b")).unwrap(), b"target b\n");
    let second = w
        .preview_conflict_resolution(
            &layer(&w),
            &[choices[1].clone()].into_iter().collect(),
            GraphMergeLimits::default(),
        )
        .unwrap();
    let resolved = w.accept_conflict_resolution(&second).unwrap();
    assert!(resolved.conflict_ids.is_empty());
    assert!(resolved.materialized);
    assert_eq!(head(&w), resolved.step_id);
    assert!(w.accept_conflict_resolution(&stale).is_err());
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"a\nb\nc\n");
    assert_eq!(fs::read(f.0.join("b")).unwrap(), b"old\n");
    assert_eq!(
        w.state().unwrap().operation.kind(),
        OperationKind::ResolveConflict
    );
    assert!(
        w.accept_conflict_resolution(&second)
            .unwrap()
            .already_accepted
    );
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader
            .get_step(&resolved.step_id)
            .unwrap()
            .unwrap()
            .parent_step_ids(),
        std::slice::from_ref(&partial.step_id)
    );
    assert_eq!(
        reader
            .get_step(&partial.step_id)
            .unwrap()
            .unwrap()
            .parent_step_ids(),
        [accepted.step_id]
    );
    for (id, _) in choices {
        assert!(reader.get_conflict(&id).unwrap().is_some());
    }
    assert_eq!(
        reader
            .products_in_space(w.state().unwrap().space.id())
            .unwrap(),
        [accepted.product_object_id]
    );
    drop(reader);
    drop(store);
    assert!(
        scm_v1::fsck_existing(w.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

/// The output budget bounds what a resolution makes, not the checkout it is
/// written into.
#[test]
fn a_conflict_is_resolved_beside_files_larger_than_the_output_budget() {
    let f = Fixture::new();
    f.write("unrelated.bin", &[7; 128 * 1024]);
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"OTHER\nb\nc\n");
    w.capture().unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let conflict = w.accept_merge(&preview).unwrap().conflict_ids.remove(0);
    let document = preview.plan().conflicts()[&conflict].document();
    let base = ObjectId::parse(document["bases"][0]["termId"].as_str().unwrap()).unwrap();
    let limits = GraphMergeLimits {
        max_output_bytes: 64 * 1024,
        ..Default::default()
    };
    let resolution = w
        .preview_conflict_resolution(&layer(&w), &[(conflict, base)].into(), limits)
        .unwrap();
    assert!(
        w.accept_conflict_resolution(&resolution)
            .unwrap()
            .materialized
    );
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"a\nb\nc\n");
}

/// Admission reads a merge's history up to its base: what lies below it may be
/// of any length.
#[test]
fn a_merge_above_a_long_history_is_admitted() {
    let f = Fixture::new();
    let w = f.workspace();
    let base = head(&w);
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    let tree = reader
        .get_step(&base)
        .unwrap()
        .unwrap()
        .root_tree_id()
        .clone();
    drop(reader);
    drop(store);
    let mut top = base.clone();
    let mut steps = Vec::new();
    for _ in 0..16_385 {
        let step = Step::new(vec![top], tree.clone()).unwrap();
        top = step.id().clone();
        steps.push(CanonicalObject::Step(step));
    }
    let space = w.state().unwrap().space.id().clone();
    let admissions = steps
        .iter()
        .map(|step| SpaceObjectAdmission::new(space.clone(), step.object_id()))
        .collect();
    let transaction = MutationStamp::fresh().unwrap().transaction_id;
    let history = WriteBatch::new(transaction, steps, vec![], admissions, vec![]).unwrap();
    scm_v1::plant_records(w.store_root(), &history).unwrap();
    assert!(w.fast_forward_layer(&layer(&w), &base, &top).unwrap());
    let preview = clean(&f, &w);
    w.accept_merge(&preview).unwrap();
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"A\nb\nc\n");
    assert_eq!(fs::read(f.0.join("b")).unwrap(), b"new\n");
}

#[test]
fn store_refuses_a_local_weave_operation_without_canonical_receipt() {
    let f = Fixture::new();
    let w = f.workspace();
    let state = w.state().unwrap();
    let stamp = MutationStamp::fresh().unwrap();
    let operation = Operation::new(
        stamp.operation_id,
        state.space.id().clone(),
        vec![state.operation.id().clone()],
        state.view.id().clone(),
        OperationKind::Weave,
        "unreceipted Weave",
        vec![],
        None,
        None,
        stamp.timestamp,
        Metadata::empty(),
    )
    .unwrap();
    let batch = WriteBatch::new(
        stamp.transaction_id,
        vec![],
        vec![EntityRecord::Operation(operation)],
        vec![],
        vec![],
    )
    .unwrap();
    let mut repository = scm_v1::NativeScmRepository::new(w.store_root());
    assert!(repository.apply_batch(&batch).is_err());
    assert_eq!(w.state().unwrap().operation.id(), state.operation.id());
}

#[test]
fn undo_and_redo_of_a_conflicted_weave_keep_the_files_and_later_edits() {
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write("code.ts", b"target\n");
    w.capture().unwrap();
    let before = w.state().unwrap().view.clone();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    w.accept_merge(&preview).unwrap();
    let conflicted = w.state().unwrap().view.clone();
    w.undo().unwrap();
    assert_eq!(w.state().unwrap().view, before);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"target\n");
    w.redo(None).unwrap();
    assert_eq!(w.state().unwrap().view, conflicted);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"target\n");

    // Edits cannot be captured on the conflict, nor replaced by older files.
    f.write("code.ts", b"local edits\n");
    assert!(w.capture().is_err());
    let first = w.operations(100).unwrap().last().unwrap().id().clone();
    assert!(w.restore_operation(&first).is_err());
    assert_eq!(w.state().unwrap().view, conflicted);
    // The undo of the conflict moves no file: it keeps them, to capture.
    w.undo().unwrap();
    assert_eq!(w.state().unwrap().view, before);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"local edits\n");
    w.capture().unwrap();
    assert!(!w.is_dirty().unwrap());
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"local edits\n");
}
/// Two conflicts, one resolved: each undo goes further back, to the edits.
#[test]
fn repeated_undos_leave_a_half_resolved_weave() {
    let f = Fixture::new();
    let w = f.workspace();
    w.create_layer("topic").unwrap();
    w.switch_layer("topic").unwrap();
    f.write("code.ts", b"source a\n");
    f.write("b", b"source b\n");
    w.capture().unwrap();
    let source = head(&w);
    w.switch_layer("main").unwrap();
    f.write("code.ts", b"target a\n");
    f.write("b", b"target b\n");
    w.capture().unwrap();
    let view = || w.state().unwrap().view;
    let before = view();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    w.accept_merge(&preview).unwrap();
    let woven = view();
    let (id, conflict) = preview.plan().conflicts().iter().next().unwrap();
    let kept = conflict.document()["bases"][0]["termId"].as_str().unwrap();
    let choice = [(id.clone(), ObjectId::parse(kept).unwrap())].into();
    let plan = w
        .preview_conflict_resolution(&layer(&w), &choice, GraphMergeLimits::default())
        .unwrap();
    w.accept_conflict_resolution(&plan).unwrap();
    let half = view();
    assert!(w.state().unwrap().conflicted());

    f.write("code.ts", b"local edits\n");
    for expected in [&woven, &before] {
        w.undo().unwrap();
        assert_eq!(&view(), expected);
        assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"local edits\n");
    }
    f.write("code.ts", b"target a\n");
    for expected in [&woven, &half] {
        w.redo(None).unwrap();
        assert_eq!(&view(), expected);
    }
    assert!(w.redo(None).is_err());
}
#[test]
fn manual_binary_then_empty_replacements_are_atomic_partial_stale_safe_and_replayable() {
    use layrs_weave::graph_merge::ConflictReplacement;
    use std::collections::BTreeMap;
    let f = Fixture::new();
    let w = f.workspace();
    w.create_layer("topic").unwrap();
    w.switch_layer("topic").unwrap();
    f.write("code.ts", b"source a\n");
    f.write("b", b"source b\n");
    w.capture().unwrap();
    let source = head(&w);
    w.switch_layer("main").unwrap();
    f.write("code.ts", b"target a\n");
    f.write("b", b"target b\n");
    w.capture().unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let bundle = preview.plan().installation_bundle().unwrap();
    let conflict = |name: &str| {
        let root = bundle.step.root_tree_id();
        let root = bundle.trees.iter().find(|tree| tree.id() == root).unwrap();
        root.entries()
            .iter()
            .find(|entry| entry.name().as_str() == name)
            .unwrap()
            .target()
            .conflict_id()
            .unwrap()
            .clone()
    };
    let code = conflict("code.ts");
    let other = conflict("b");
    let accepted = w.accept_merge(&preview).unwrap();
    let before = w.state().unwrap();
    let binary = vec![0, 255, 13, 10, 1];
    let replacements = BTreeMap::from([(
        code.clone(),
        ConflictReplacement {
            bytes: binary.clone(),
            executable: Some(cfg!(unix)),
        },
    )]);
    assert!(w
        .preview_conflict_replacements(
            &layer(&w),
            &replacements,
            GraphMergeLimits {
                max_input_bytes: 1,
                ..GraphMergeLimits::default()
            }
        )
        .is_err());
    let unknown = ConflictId::parse(format!("blake3:{}", "0".repeat(64))).unwrap();
    assert!(w
        .preview_conflict_replacements(
            &layer(&w),
            &BTreeMap::from([(
                unknown,
                ConflictReplacement {
                    bytes: vec![],
                    executable: Some(false)
                }
            )]),
            GraphMergeLimits::default()
        )
        .is_err());
    assert_eq!(w.state().unwrap().operation.id(), before.operation.id());
    let empty = BTreeMap::from([(
        other.clone(),
        ConflictReplacement {
            bytes: vec![],
            executable: Some(false),
        },
    )]);
    let stale = w
        .preview_conflict_replacements(&layer(&w), &empty, GraphMergeLimits::default())
        .unwrap();
    let first = w
        .preview_conflict_replacements(&layer(&w), &replacements, GraphMergeLimits::default())
        .unwrap();
    let partial = w.accept_conflict_resolution(&first).unwrap();
    assert_eq!(partial.conflict_ids, [other]);
    assert!(!partial.materialized);
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), b"target a\n");
    assert!(w.accept_conflict_resolution(&stale).is_err());
    let second = w
        .preview_conflict_replacements(&layer(&w), &empty, GraphMergeLimits::default())
        .unwrap();
    let completed = w.accept_conflict_resolution(&second).unwrap();
    assert!(completed.materialized);
    assert!(completed.conflict_ids.is_empty());
    assert_eq!(fs::read(f.0.join("code.ts")).unwrap(), binary);
    assert_eq!(fs::read(f.0.join("b")).unwrap(), b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_ne!(
            fs::metadata(f.0.join("code.ts"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }
    assert!(
        w.accept_conflict_resolution(&second)
            .unwrap()
            .already_accepted
    );
    assert!(!w.is_dirty().unwrap());
    let store = scm_v1::open(w.store_root()).unwrap();
    let reader = NativeScmReader::new(&store).unwrap();
    assert_eq!(
        reader
            .get_step(&partial.step_id)
            .unwrap()
            .unwrap()
            .parent_step_ids(),
        [accepted.step_id]
    );
    assert_eq!(
        reader
            .get_step(&completed.step_id)
            .unwrap()
            .unwrap()
            .parent_step_ids(),
        [partial.step_id]
    );
    assert!(reader.get_conflict(&code).unwrap().is_some());
    drop(reader);
    drop(store);
    assert!(
        scm_v1::fsck_existing(w.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

/// No foreign key covers the dependencies of a Product: the writer checks them
/// itself, even for a Weave Product only carried, never admitted, that names a
/// missing Conflict.
#[test]
fn a_carried_product_naming_a_missing_conflict_is_refused() {
    let f = Fixture::new();
    let w = f.workspace();
    let source = branch(&f, &w);
    f.write(
        "code.ts",
        b"OTHER
b
c
",
    );
    w.capture().unwrap();
    let preview = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert_eq!(accepted.conflict_ids.len(), 1);
    let product = {
        let store = scm_v1::open(w.store_root()).unwrap();
        NativeScmReader::new(&store)
            .unwrap()
            .get_product(&accepted.product_object_id)
            .unwrap()
            .unwrap()
    };
    let mut envelope = product.envelope().clone();
    let ProductEnvelope::Weave {
        record, product_id, ..
    } = &mut envelope
    else {
        panic!("Weave expected")
    };
    record.conflict_ids = vec![ConflictId::parse(format!("blake3:{}", "c".repeat(64))).unwrap()];
    // The receipt's own id, as `verify_id` derives it.
    let mut json = serde_json::to_value(&**record).unwrap();
    json.as_object_mut().unwrap().remove("weaveId");
    let mut hash = blake3::Hasher::new();
    hash.update(b"layrs-weave-receipt-v1");
    hash.update(&[0]);
    hash.update(&layrs_core::scm::canonical_json(&json).unwrap());
    record.weave_id = ObjectId::parse(format!("blake3:{}", hash.finalize().to_hex())).unwrap();
    *product_id =
        layrs_sync::v3::WeaveLogicalId::parse(format!("weave:{}", record.weave_id)).unwrap();
    let id = envelope.computed_object_id().unwrap();
    if let ProductEnvelope::Weave {
        product_object_id, ..
    } = &mut envelope
    {
        *product_object_id = id;
    }
    let dangling = CanonicalProduct::from_envelope(envelope).unwrap();
    let batch = WriteBatch::new(
        TransactionId::new("transaction:dangling-product").unwrap(),
        vec![CanonicalObject::Product(dangling.clone())],
        vec![],
        vec![],
        vec![],
    )
    .unwrap();
    let mut repository = scm_v1::NativeScmRepository::new(w.store_root());
    let error = repository.apply_batch(&batch).unwrap_err();
    assert!(
        matches!(
            &error,
            StoreError::NotFound {
                kind: "Conflict",
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(repository.get_product(dangling.id()).unwrap(), None);
}

/// Every command that resolves a conflict finds it in this list.
#[test]
fn a_merge_with_many_conflicts_lists_them_all() {
    const FILES: usize = 1_001;
    let f = Fixture::new();
    let w = f.workspace();
    let write_all = |text: &str| {
        for n in 0..FILES {
            f.write(&format!("file-{n}"), format!("{text} {n}\n").as_bytes());
        }
        w.capture().unwrap();
    };
    write_all("base");
    w.create_layer("topic").unwrap();
    w.switch_layer("topic").unwrap();
    write_all("topic");
    let topic = head(&w);
    w.switch_layer("main").unwrap();
    write_all("main");
    let preview = w.preview_merge(&[topic], &layer(&w)).unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert_eq!(accepted.conflict_ids.len(), FILES);
    assert_eq!(w.layer_conflicts(&layer(&w)).unwrap().len(), FILES);
}

/// A clone holds the Steps its heads reach, not always those a retained
/// Conflict comes from: only a rename is checked against them.
#[test]
fn a_conflict_whose_origin_steps_are_absent_is_merged() {
    let elsewhere = Fixture::new();
    let w = elsewhere.workspace();
    let source = branch(&elsewhere, &w);
    elsewhere.write("code.ts", b"OTHER\nb\nc\n");
    w.capture().unwrap();
    let conflicted = w
        .preview_structural_merge(&[source], &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let bundle = conflicted.plan().installation_bundle().unwrap();

    let f = Fixture::new();
    let w = f.workspace();
    let mut objects = Vec::new();
    let sides = [&b"A\nb\nc\n"[..], b"OTHER\nb\nc\n"];
    let sides = sides.map(|bytes| Chunk::new(bytes.to_vec()).unwrap());
    let manifests = sides.each_ref().map(|chunk| {
        let chunks = std::slice::from_ref(chunk);
        FileManifest::from_chunks(ChunkingDescriptor::single(), chunks).unwrap()
    });
    let chunks = sides.iter().chain(&bundle.chunks).cloned();
    objects.extend(chunks.map(CanonicalObject::ChunkRaw));
    let manifests = manifests.iter().chain(&bundle.file_manifests).cloned();
    objects.extend(manifests.map(CanonicalObject::FileManifest));
    let conflict = &bundle.conflicts[0];
    let bytes = conflict.canonical_bytes().unwrap();
    let object = CanonicalConflict::new(conflict.id(), bytes).unwrap();
    objects.push(CanonicalObject::Conflict(object));
    objects.extend(bundle.trees.iter().cloned().map(CanonicalObject::Tree));
    let step = Step::new(
        vec![head(&w)],
        conflicted.plan().step().root_tree_id().clone(),
    )
    .unwrap();
    objects.push(CanonicalObject::Step(step.clone()));
    let space = w.state().unwrap().space.id().clone();
    let admissions = objects
        .iter()
        .map(|object| SpaceObjectAdmission::new(space.clone(), object.object_id()))
        .collect();
    let transaction = TransactionId::new("transaction:received").unwrap();
    let batch = WriteBatch::new(transaction, objects, vec![], admissions, vec![]).unwrap();
    scm_v1::NativeScmRepository::new(w.store_root())
        .apply_batch(&batch)
        .unwrap();

    f.write("b", b"new\n");
    w.capture().unwrap();
    let source = [step.id().clone()];
    let preview = w
        .preview_structural_merge(&source, &layer(&w), policy(), GraphMergeLimits::default())
        .unwrap();
    let accepted = w.accept_merge(&preview).unwrap();
    assert_eq!(accepted.conflict_ids.len(), 1);
    let report = scm_v1::fsck_existing(w.store_root(), scm_v1::fsck::FsckOptions::default());
    assert_eq!(report.unwrap().findings, []);
}
