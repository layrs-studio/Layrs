use super::{
    worktree_operations::own_worktree, NativeClient, NativeClientError, NativeWorkspace, Result,
};
use layrs_core::scm::{OperationId, RepositoryViewId, Step, StepId, WorktreeId};
use layrs_graph::scm::{
    ReferenceKind, ReferenceSelector, SelectorError, SelectorSnapshot, StepDag, StepSelector,
};
use layrs_store::scm::{ScmReader, StoreObjectId};
use layrs_store_local::scm_v1::NativeScmReader;
use std::collections::BTreeMap;

/// A read result, not permission to mutate. Applications must bind their later
/// write to these exact expectations and revalidate admission/authorization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedStep {
    pub step_id: StepId,
    pub source_operation_id: OperationId,
    pub repository_view_id: RepositoryViewId,
}

impl NativeWorkspace {
    /// Exact Step ID, or a visible name: of a Marker or a Release with its kind,
    /// else of a Layer, for its last Step here if this folder follows it, or in those
    /// that do, or, when none does, in the project or here. No prefix matching, and
    /// no choice between several last Steps.
    pub fn resolve_step_name(&self, input: &str) -> Result<ResolvedStep> {
        self.resolve_step_name_with(&*self.session_store()?, input)
    }

    /// `resolve_step_name` on an already open Store.
    pub(super) fn resolve_step_name_with(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        input: &str,
    ) -> Result<ResolvedStep> {
        let selector = if input.starts_with("blake3:") {
            StepSelector::Step(StepId::parse(input)?)
        } else if let Some(name) = input.strip_prefix("@marker:") {
            StepSelector::Marker(ReferenceSelector::Name(name.into()))
        } else if let Some(name) = input.strip_prefix("@release:") {
            StepSelector::Release(ReferenceSelector::Name(name.into()))
        } else {
            let name = input.strip_prefix("@layer:").unwrap_or(input);
            let state = self.state_with(store)?;
            let mut named = state.layers.iter().filter(|layer| layer.name() == name);
            let Some(layer) = named.next() else {
                return Err(NativeClientError::Refused(format!(
                    "no Layer is named `{name}`: `layrs layers` lists them, and another Step goes by @marker:NAME, @release:VERSION or its whole ID"
                )));
            };
            let mut heads = Vec::new();
            // A name that two Layers have, as after a `receive`, is refused below.
            let is_alone = named.next().is_none();
            if is_alone && own_worktree(&state)?.active_layer_id() != Some(layer.id()) {
                heads = self.heads_elsewhere(store, layer.id())?;
            }
            match heads.as_slice() {
                [] => StepSelector::Layer {
                    reference: ReferenceSelector::Name(name.into()),
                    head: None,
                },
                [last] => StepSelector::Step(last.clone()),
                several => {
                    let several = several.iter().map(StepId::as_str).collect::<Vec<_>>();
                    return Err(NativeClientError::Refused(format!(
                        "Layer `{name}` has several last Steps: give the ID of one of them\n  {}",
                        several.join("\n  ")
                    )));
                }
            }
        };
        self.client()
            .resolve_step(store, self.worktree_id(), &selector, 100_000)
    }
}

impl NativeClient {
    /// Resolves against the Worktree's current Operation. The authorized closure
    /// comes from native Space admissions, never from the mere existence of a
    /// content-addressed Step.
    fn resolve_step(
        &self,
        store: &layrs_store_local::scm_v1::NativeStoreOpen,
        worktree_id: &WorktreeId,
        selector: &StepSelector,
        max_steps: usize,
    ) -> Result<ResolvedStep> {
        let reader = NativeScmReader::new(store)?;
        let worktree = reader
            .get_worktree(worktree_id)?
            .ok_or(NativeClientError::Missing("Worktree"))?;
        let operation = reader
            .get_operation(worktree.active_operation_id())?
            .ok_or(NativeClientError::Missing("Operation"))?;
        let view = reader
            .get_repository_view(operation.resulting_view_id())?
            .ok_or(NativeClientError::Missing("View"))?;
        let admitted = |id: &StepId| -> Result<Step> {
            if !reader
                .object_admitted_to_space(&StoreObjectId::Step(id.clone()), worktree.space_id())?
            {
                return Err(SelectorError::OutsideSpace {
                    kind: ReferenceKind::Step,
                    id: id.to_string(),
                }
                .into());
            }
            reader
                .get_step(id)?
                .ok_or(NativeClientError::Missing("Step"))
        };
        let resolved = |step_id| ResolvedStep {
            step_id,
            source_operation_id: operation.id().clone(),
            repository_view_id: view.id().clone(),
        };
        // An exact Step depends on no reference, and its admission closed over
        // its ancestors: a caller that needs them reads them itself.
        if let StepSelector::Step(id) = selector {
            admitted(id)?;
            return Ok(resolved(id.clone()));
        }
        let mut layers = Vec::new();
        let mut markers = Vec::new();
        let mut releases = Vec::new();
        let mut pending = Vec::new();
        for head in view.layer_heads() {
            layers.push(
                reader
                    .get_layer(head.layer_id())?
                    .ok_or(NativeClientError::Missing("Layer"))?,
            );
            pending.extend_from_slice(head.step_ids());
        }
        for id in view.marker_ids() {
            let marker = reader
                .get_marker(id)?
                .ok_or(NativeClientError::Missing("Marker"))?;
            pending.push(marker.target_step_id().clone());
            markers.push(marker);
        }
        for id in view.release_ids() {
            let release = reader
                .get_release(id)?
                .ok_or(NativeClientError::Missing("Release"))?;
            pending.push(release.target_step_id().clone());
            releases.push(release);
        }
        for state in view.worktrees() {
            if let Some(id) = state.base_step_id() {
                pending.push(id.clone());
            }
        }
        let mut steps = BTreeMap::new();
        while let Some(id) = pending.pop() {
            if steps.contains_key(&id) {
                continue;
            }
            if steps.len() >= max_steps {
                return Err(NativeClientError::InvalidState(
                    "selector Step traversal limit exceeded",
                ));
            }
            let step = admitted(&id)?;
            pending.extend_from_slice(step.parent_step_ids());
            steps.insert(id, step);
        }
        let graph = StepDag::from_steps(steps.values()).map_err(SelectorError::from)?;
        let snapshot = SelectorSnapshot::new(
            worktree.space_id(),
            &graph,
            &view,
            steps.keys().cloned(),
            &layers,
            &markers,
            &releases,
        )?;
        Ok(resolved(snapshot.resolve(selector)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_scm::MutationStamp;
    use layrs_core::scm::*;
    use layrs_store::scm::EntityRecord;

    #[test]
    fn a_name_that_two_layers_have_is_refused() {
        let root = std::env::temp_dir().join(format!("layrs-named-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Names").unwrap();
        let (one, step) = workspace.start_layer("topic").unwrap();
        assert_eq!(workspace.resolve_step_name("topic").unwrap().step_id, step);
        let (stamp, id) = (MutationStamp::fresh().unwrap(), uuid::Uuid::new_v4());
        let other = Layer::new(
            LayerId::parse(format!("layer:{id}")).unwrap(),
            one.space_id().clone(),
            one.name(),
            LayerKind::Exploration,
            LayerStatus::Active,
            vec![],
            LayerSettings::new(true, 500).unwrap(),
            stamp.timestamp.clone(),
            Metadata::empty(),
        );
        let other = other.unwrap();
        let (id, records) = (other.id(), vec![EntityRecord::Layer(other.clone())]);
        let state = workspace.state().unwrap();
        let added = workspace.add_layer(&state, id, &step, records, "Receive", stamp);
        added.unwrap();
        let refused = workspace.resolve_step_name("topic").unwrap_err();
        assert!(refused.to_string().contains(id.as_str()), "{refused}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_name_is_not_resolved_past_the_step_limit() {
        let root = std::env::temp_dir().join(format!("layrs-selection-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let workspace = NativeWorkspace::initialize(&root, "Limit").unwrap();
        std::fs::write(root.join("file"), b"second Step").unwrap();
        workspace.capture().unwrap();
        let store = workspace.open_store().unwrap();
        let main = StepSelector::Layer {
            reference: ReferenceSelector::Name("main".into()),
            head: None,
        };
        let resolve = |max_steps| {
            let client = workspace.client();
            client.resolve_step(&store, workspace.worktree_id(), &main, max_steps)
        };
        assert!(resolve(1).is_err());
        assert!(resolve(2).is_ok());
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
