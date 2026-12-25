//! Native merge previews and proposed CAS objects. No checkout writes, head
//! moves or fictitious accepted Weave receipts occur during preparation.
use super::{
    references::{admitted_step, layer_heads},
    NativeClientError, NativeWorkspace, Result, WorkspaceState,
};
use layrs_core::scm::*;
use layrs_store::scm::*;
#[cfg(test)]
use layrs_store_local::scm_v1::open;
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::graph_merge::{
    self, ConflictChoices, GraphMergeLimits, GraphMergePlan, InstallationBundle, MergeMode,
    PlannedConflict,
};
use layrs_weave::reconciliation::FileMergePolicy;
use std::collections::BTreeMap;
#[path = "merge_input.rs"]
mod input;
pub(super) use input::{load_objects, TreeScope};
#[path = "merge_accept.rs"]
mod accept;
pub use accept::NativeAcceptedMerge;
#[path = "merge_resolution.rs"]
mod resolution;
pub use resolution::NativeAcceptedResolution;
#[path = "merge_blocks.rs"]
mod blocks;
pub use blocks::BlockResolutionChoice;

pub struct NativeMergePreview {
    state: WorkspaceState,
    target_layer: LayerId,
    plan: GraphMergePlan,
    stamp: super::MutationStamp,
}
impl NativeMergePreview {
    pub fn expected_state(&self) -> &WorkspaceState {
        &self.state
    }
    pub fn target_layer(&self) -> &LayerId {
        &self.target_layer
    }
    pub fn plan(&self) -> &GraphMergePlan {
        &self.plan
    }
    pub fn canonical_objects(&self) -> Result<Vec<CanonicalObject>> {
        bundle_objects(self.plan.installation_bundle().map_err(merge_error)?)
    }
}

pub struct NativeResolutionPreview {
    state: WorkspaceState,
    target_layer: LayerId,
    bundle: InstallationBundle,
    stamp: super::MutationStamp,
}
impl NativeResolutionPreview {
    pub fn expected_state(&self) -> &WorkspaceState {
        &self.state
    }
    pub fn target_layer(&self) -> &LayerId {
        &self.target_layer
    }
    pub fn bundle(&self) -> &InstallationBundle {
        &self.bundle
    }
    pub fn canonical_objects(&self) -> Result<Vec<CanonicalObject>> {
        bundle_objects(self.bundle.clone())
    }
}

fn merge_error(error: impl std::fmt::Display) -> NativeClientError {
    NativeClientError::InvalidSnapshot(format!("native reconciliation: {error}"))
}

impl NativeWorkspace {
    /// Source selectors are resolved before this boundary. Read-only preview is
    /// pinned to the returned exact View/Operation and explicit Layer head sets.
    pub fn preview_merge(
        &self,
        source_heads: &[StepId],
        target_layer: &LayerId,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
    ) -> Result<NativeMergePreview> {
        let mode = MergeMode::Native;
        self.plan_merge(source_heads, target_layer, file_policy, limits, mode)
    }

    /// Explicitly disables semantic Lens execution. Structural conflicts remain
    /// successful immutable merge results, suitable for the zero-Lens host.
    pub fn preview_structural_merge(
        &self,
        source_heads: &[StepId],
        target_layer: &LayerId,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
    ) -> Result<NativeMergePreview> {
        let mode = MergeMode::Structural;
        self.plan_merge(source_heads, target_layer, file_policy, limits, mode)
    }

    /// Exact built-in module executed with enforced process and WASM limits.
    pub fn preview_sandboxed_merge(
        &self,
        source_heads: &[StepId],
        target_layer: &LayerId,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
        host: &layrs_weave::wasm_host::WasmHost,
    ) -> Result<NativeMergePreview> {
        let mode = MergeMode::Sandboxed(host);
        self.plan_merge(source_heads, target_layer, file_policy, limits, mode)
    }

    fn plan_merge(
        &self,
        source_heads: &[StepId],
        target_layer: &LayerId,
        file_policy: FileMergePolicy,
        limits: GraphMergeLimits,
        mode: MergeMode<'_>,
    ) -> Result<NativeMergePreview> {
        let state = self.state()?;
        let targets = layer_heads(&state, target_layer)?;
        let store = self.session_store()?;
        let reader = NativeScmReader::new(&store)?;
        let input = load_objects(
            &reader,
            state.space.id(),
            source_heads.iter().chain(targets).cloned().collect(),
            TreeScope::HeadsAndMergeBases,
            limits,
        )?;
        let plan = graph_merge::plan_graph_merge(
            &input.objects,
            Some(&input.files),
            source_heads,
            targets,
            file_policy,
            limits,
            mode,
        )
        .map_err(merge_error)?;
        Ok(NativeMergePreview {
            state,
            target_layer: target_layer.clone(),
            plan,
            stamp: super::MutationStamp::fresh()?,
        })
    }

    /// Whole-term resolution creates a new Step; callers may choose only some
    /// conflicts and retain the rest. Acceptance/materialization remain separate.
    pub fn preview_conflict_resolution(
        &self,
        target_layer: &LayerId,
        choices: &BTreeMap<ConflictId, ObjectId>,
        limits: GraphMergeLimits,
    ) -> Result<NativeResolutionPreview> {
        self.resolve(target_layer, ConflictChoices::Terms(choices), limits)
    }

    /// Explicit replacement bytes are a new user edit. The prior conflicted
    /// Step/receipt remains immutable and reachable through the descendant.
    pub fn preview_conflict_replacements(
        &self,
        target_layer: &LayerId,
        replacements: &BTreeMap<ConflictId, graph_merge::ConflictReplacement>,
        limits: GraphMergeLimits,
    ) -> Result<NativeResolutionPreview> {
        let choices = ConflictChoices::Replacements(replacements);
        self.resolve(target_layer, choices, limits)
    }

    /// Preview explicit text-block resolutions, retaining all unresolved blocks
    /// and original terms in a new immutable Conflict. Acceptance uses the same
    /// exact state/checkout guards as whole-file conflict resolution.
    pub fn preview_conflict_blocks(
        &self,
        target_layer: &LayerId,
        choices: &BTreeMap<ConflictId, BTreeMap<ObjectId, graph_merge::ConflictBlockResolution>>,
        limits: GraphMergeLimits,
    ) -> Result<NativeResolutionPreview> {
        self.resolve(target_layer, ConflictChoices::Blocks(choices), limits)
    }

    fn resolve(
        &self,
        target_layer: &LayerId,
        choices: ConflictChoices<'_>,
        limits: GraphMergeLimits,
    ) -> Result<NativeResolutionPreview> {
        let state = self.state()?;
        let [parent] = layer_heads(&state, target_layer)? else {
            return Err(NativeClientError::NeedsIntegration);
        };
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let input = load_objects(
            &reader,
            state.space.id(),
            vec![parent.clone()],
            TreeScope::Heads,
            limits,
        )?;
        let files = Some(&input.files as &dyn graph_merge::MergeFileSource);
        let bundle = graph_merge::resolve_conflicts(&input.objects, files, parent, choices, limits)
            .map_err(merge_error)?;
        Ok(NativeResolutionPreview {
            state,
            target_layer: target_layer.clone(),
            bundle,
            stamp: super::MutationStamp::fresh()?,
        })
    }
}

pub(super) fn bundle_objects(bundle: InstallationBundle) -> Result<Vec<CanonicalObject>> {
    let mut result = Vec::new();
    result.extend(bundle.chunks.into_iter().map(CanonicalObject::ChunkRaw));
    result.extend(
        bundle
            .file_manifests
            .into_iter()
            .map(CanonicalObject::FileManifest),
    );
    result.extend(bundle.trees.into_iter().map(CanonicalObject::Tree));
    for conflict in bundle.conflicts {
        result.push(CanonicalObject::Conflict(CanonicalConflict::new(
            conflict.id(),
            conflict.canonical_bytes().map_err(merge_error)?,
        )?));
    }
    result.push(CanonicalObject::Step(bundle.step));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_scm::{prepare, MutationStamp, SnapshotBuilder, SnapshotLimits};
    use layrs_store_local::scm_v1::NativeScmRepository;
    use layrs_weave::reconciliation::{FailureAction, FileMergeLimits};

    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("layrs-native-merge-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            if self.0.parent() == Some(std::env::temp_dir().as_path()) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
    fn policy() -> FileMergePolicy {
        FileMergePolicy {
            unsupported: FailureAction::StructuralFallback,
            quota: FailureAction::Reject,
            limits: FileMergeLimits::default(),
        }
    }
    fn import(workspace: &NativeWorkspace, objects: Vec<CanonicalObject>) {
        let state = workspace.state().unwrap();
        let batch = WriteBatch::new(
            MutationStamp::fresh().unwrap().transaction_id,
            objects.clone(),
            vec![],
            prepare::admissions(state.space.id(), &objects),
            vec![],
        )
        .unwrap();
        NativeScmRepository::new(workspace.store_root())
            .apply_batch(&batch)
            .unwrap();
    }
    fn fork(workspace: &NativeWorkspace, parent: StepId, bytes: &[u8]) -> StepId {
        let mut builder = SnapshotBuilder::new(SnapshotLimits::default());
        builder
            .add_file(RepoPath::parse("code.ts").unwrap(), bytes, false)
            .unwrap();
        let snapshot = builder.finish().unwrap();
        let step = Step::new(vec![parent], snapshot.root_tree_id().clone()).unwrap();
        let id = step.id().clone();
        let mut objects = snapshot.objects().to_vec();
        objects.push(CanonicalObject::Step(step));
        import(workspace, objects);
        id
    }

    #[test]
    fn native_merge_preview_reads_admitted_closure_without_mutating_checkout_or_heads() {
        let temp = Temp::new();
        std::fs::write(temp.0.join("code.ts"), b"a\nb\nc\n").unwrap();
        let workspace = NativeWorkspace::initialize(&temp.0, "merge test").unwrap();
        let initial = workspace.state().unwrap();
        let layer = initial.view.layer_heads()[0].layer_id().clone();
        let base = initial.view.layer_heads()[0].step_ids()[0].clone();
        let source = fork(&workspace, base, b"a\nb\nC\n");
        std::fs::write(temp.0.join("code.ts"), b"A\nb\nc\n").unwrap();
        workspace.capture().unwrap();
        let before = workspace.state().unwrap();
        let preview = workspace
            .preview_merge(&[source], &layer, policy(), GraphMergeLimits::default())
            .unwrap();
        assert!(preview.plan().conflicts().is_empty());
        assert!(preview
            .plan()
            .files()
            .values()
            .any(|bytes| bytes == b"A\nb\nC\n"));
        assert_eq!(workspace.state().unwrap().view.id(), before.view.id());
        assert_eq!(std::fs::read(temp.0.join("code.ts")).unwrap(), b"A\nb\nc\n");
        let store = open(workspace.store_root()).unwrap();
        assert!(NativeScmReader::new(&store)
            .unwrap()
            .get_step(preview.plan().step().id())
            .unwrap()
            .is_none());
        drop(store);
        // Importing the proposed CAS objects is independently valid. This does
        // not claim to accept a Weave or move Layer/Worktree references.
        import(&workspace, preview.canonical_objects().unwrap());
        let reopened = NativeWorkspace::open(&temp.0).unwrap();
        let store = open(reopened.store_root()).unwrap();
        assert!(NativeScmReader::new(&store)
            .unwrap()
            .get_step(preview.plan().step().id())
            .unwrap()
            .is_some());
    }

    #[test]
    fn merge_input_reads_no_tree_file_content_and_only_selected_root_trees() {
        use graph_merge::MergeFileSource;
        let temp = Temp::new();
        std::fs::write(temp.0.join("code.ts"), b"a\nb\nc\n").unwrap();
        let workspace = NativeWorkspace::initialize(&temp.0, "lazy input").unwrap();
        let initial = workspace.state().unwrap();
        let base = initial.view.layer_heads()[0].step_ids()[0].clone();
        let older = fork(&workspace, base.clone(), b"older\n");
        let head = fork(&workspace, older.clone(), b"head\n");
        let state = workspace.state().unwrap();
        let store = open(workspace.store_root()).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let input = load_objects(
            &reader,
            state.space.id(),
            vec![head.clone()],
            TreeScope::Heads,
            GraphMergeLimits::default(),
        )
        .unwrap();
        // No ancestor, no File content and no historical Trees.
        assert!(input.objects.steps.keys().eq([&head]));
        assert!(input.objects.files.is_empty());
        assert!(input
            .objects
            .trees
            .contains_key(input.objects.steps[&head].root_tree_id()));
        let current = FileId::from_bytes(b"head\n");
        assert!(input.files.contains(&current));
        assert!(!input.files.contains(&FileId::from_bytes(b"older\n")));
        assert_eq!(input.files.load(&current).unwrap(), b"head\n");
        // Replay/revert scope adds the parents' root Trees.
        let input = load_objects(
            &reader,
            state.space.id(),
            vec![head],
            TreeScope::HeadsAndParents,
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert!(input.files.contains(&FileId::from_bytes(b"older\n")));
        assert!(input.objects.files.is_empty());
    }

    #[test]
    fn a_merge_is_bounded_by_the_way_to_its_base_and_not_by_the_history() {
        let temp = Temp::new();
        std::fs::write(temp.0.join("code.ts"), b"a\nb\nc\n").unwrap();
        let workspace = NativeWorkspace::initialize(&temp.0, "long history").unwrap();
        let layer = workspace.state().unwrap().view.layer_heads()[0]
            .layer_id()
            .clone();
        for edit in 0..12 {
            std::fs::write(temp.0.join("code.ts"), format!("a\nb\nc\n{edit}\n")).unwrap();
            workspace.capture().unwrap();
        }
        let base = workspace.state().unwrap().view.layer_heads()[0].step_ids()[0].clone();
        std::fs::write(temp.0.join("code.ts"), b"A\nb\nc\n11\n").unwrap();
        workspace.capture().unwrap();
        let near = fork(&workspace, base.clone(), b"a\nb\nC\n11\n");
        let far = fork(&workspace, near.clone(), b"a\nb\nC\n12\n");
        let limits = GraphMergeLimits {
            max_steps: 3,
            ..GraphMergeLimits::default()
        };
        let preview = |source| workspace.preview_merge(&[source], &layer, policy(), limits);
        assert_eq!(preview(near).unwrap().plan().merge_bases(), [base]);
        let error = preview(far).err().unwrap().to_string();
        assert!(error.contains("more than 3 Steps away"), "{error}");
    }

    #[test]
    fn persisted_native_conflict_roundtrips_and_resolves_after_reopen() {
        let temp = Temp::new();
        std::fs::write(temp.0.join("code.ts"), b"base").unwrap();
        let workspace = NativeWorkspace::initialize(&temp.0, "conflict test").unwrap();
        let initial = workspace.state().unwrap();
        let layer = initial.view.layer_heads()[0].layer_id().clone();
        let source = fork(
            &workspace,
            initial.view.layer_heads()[0].step_ids()[0].clone(),
            b"incoming",
        );
        std::fs::write(temp.0.join("code.ts"), b"existing").unwrap();
        workspace.capture().unwrap();
        let preview = workspace
            .preview_merge(&[source], &layer, policy(), GraphMergeLimits::default())
            .unwrap();
        import(&workspace, preview.canonical_objects().unwrap());
        let reopened = NativeWorkspace::open(&temp.0).unwrap();
        let state = reopened.state().unwrap();
        let store = open(reopened.store_root()).unwrap();
        let reader = NativeScmReader::new(&store).unwrap();
        let input = load_objects(
            &reader,
            state.space.id(),
            vec![preview.plan().step().id().clone()],
            TreeScope::Heads,
            GraphMergeLimits::default(),
        )
        .unwrap();
        let conflict = input.objects.conflicts.values().next().unwrap();
        let choice =
            ObjectId::parse(conflict.document()["sides"][0]["termId"].as_str().unwrap()).unwrap();
        let result = graph_merge::resolve_conflicts(
            &input.objects,
            Some(&input.files),
            preview.plan().step().id(),
            ConflictChoices::Terms(&BTreeMap::from([(conflict.id(), choice)])),
            GraphMergeLimits::default(),
        )
        .unwrap();
        assert!(result.conflicts.is_empty());
        assert_eq!(
            result.step.parent_step_ids(),
            std::slice::from_ref(preview.plan().step().id())
        );
        assert_eq!(std::fs::read(temp.0.join("code.ts")).unwrap(), b"existing");
    }
}
