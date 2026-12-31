use super::{
    references::layer_heads, worktree_operations::own_worktree, CapturePlan, NativeAcceptedMerge,
    NativeClientError, NativeMergePreview, NativeWorkspace, Result,
};
use layrs_core::scm::*;
use layrs_store::scm::{ScmReader, StoreObjectId};
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::{
    graph_merge::GraphMergeLimits, reconciliation::FileMergePolicy, wasm_host::WasmHost,
};
use std::collections::{BTreeMap, BTreeSet};

/// What `NativeWorkspace::plan_merge_steps` finds to do.
pub enum NativeMergePlan {
    /// The Layer holds the Steps already.
    NothingNew,
    /// The Step descends from this head of the Layer, and replaces it.
    FastForward(StepId),
    Merge(NativeMergePreview),
}

/// What `NativeWorkspace::merge_steps` did.
pub enum NativeMerge {
    /// The Layer held the Steps already.
    NothingNew,
    /// The Step descends from the head of the Layer, which moved to it.
    FastForward {
        /// So did the files of the folder.
        materialized: bool,
    },
    Accepted(NativeAcceptedMerge),
    /// The merge has conflicts: its plan, and what recorded them, if asked to.
    Conflicts(NativeMergePreview, Option<NativeAcceptedMerge>),
}

fn invalid<E: std::fmt::Display>(what: &'static str) -> impl Fn(E) -> NativeClientError {
    move |error| NativeClientError::InvalidSnapshot(format!("{what}: {error}"))
}

/// Among how many operations of a folder its side of a merge is looked for: more than
/// it takes to resolve the blocks of a file one by one.
const MOST_OPERATIONS: usize = 5_000;

/// Which of the `sides` of a merge was alone among the `heads` that a folder had: the
/// last such one is its own, and a head beside it was received.
fn alone<'h>(heads: &'h [StepId], sides: &BTreeSet<StepId>) -> Option<&'h StepId> {
    let mut heads = heads.iter().filter(|head| sides.contains(head));
    heads.next().filter(|_| heads.next().is_none())
}

impl NativeWorkspace {
    /// Reads only a term reachable from the selected Layer's canonical conflicts.
    pub fn conflict_variant(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        term: &ObjectId,
    ) -> Result<serde_json::Value> {
        let documents = self.layer_conflicts(layer)?;
        let document = documents
            .iter()
            .find(|c| c["conflictId"].as_str() == Some(conflict.as_str()))
            .ok_or(NativeClientError::Missing(
                "conflict reachable from selected Layer",
            ))?;
        let variant = ["bases", "sides"]
            .iter()
            .flat_map(|k| document["document"][k].as_array().into_iter().flatten())
            .find(|v| v["termId"].as_str() == Some(term.as_str()))
            .ok_or(NativeClientError::Missing("term in conflict"))?;
        let value = &variant["values"][0]["value"];
        if variant["values"]
            .as_array()
            .is_none_or(|values| values.len() != 1)
            || document["document"]["placements"]
                .as_array()
                .is_none_or(|placements| placements.len() != 1)
        {
            return Err(NativeClientError::InvalidState(
                "variant preview requires one canonical placement",
            ));
        }
        let path = &document["document"]["placements"][0]["path"];
        if value["kind"] != "file" {
            return Ok(
                serde_json::json!({"conflictId":conflict,"termId":term,"path":path,"value":value,"text":null}),
            );
        }
        let state = self.state()?;
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let input = super::merge::load_objects(
            &reader,
            state.space.id(),
            layer_heads(&state, layer)?.to_vec(),
            super::merge::TreeScope::Heads,
            GraphMergeLimits::default(),
        )?;
        let file = FileId::parse(
            value["objectId"]
                .as_str()
                .ok_or(NativeClientError::Missing("variant File ID"))?,
        )?;
        let length = input.files.length(&file)?;
        let text = if length <= 1024 * 1024 {
            let text = String::from_utf8(input.files.read(&file)?).ok();
            text.filter(|text| !text.contains('\0'))
        } else {
            None
        };
        Ok(
            serde_json::json!({"conflictId":conflict,"termId":term,"path":path,"value":value,"byteLength":length,"text":text}),
        )
    }
    /// Bounded text comparison; omitted binary/large/structural content is never
    /// represented as an empty file or a successful identical comparison.
    pub fn compare_conflict_variants(
        &self,
        layer: &LayerId,
        conflict: &ConflictId,
        before: &ObjectId,
        after: &ObjectId,
    ) -> Result<serde_json::Value> {
        let operation = self.state()?.operation.id().clone();
        let left = self.conflict_variant(layer, conflict, before)?;
        let right = self.conflict_variant(layer, conflict, after)?;
        if self.state()?.operation.id() != &operation {
            return Err(NativeClientError::StaleCapture);
        }
        fn entries(value: &serde_json::Value) -> Option<Vec<layrs_core::scm::DiffEntry<'_>>> {
            match value["value"]["kind"].as_str()? {
                "absent" => Some(vec![]),
                "file" => Some(vec![layrs_core::scm::DiffEntry {
                    path: value["path"].as_str()?,
                    content: layrs_core::scm::DiffContent::File {
                        bytes: value["text"].as_str()?.as_bytes(),
                        executable: value["value"]["executable"].as_bool().unwrap_or(false),
                    },
                }]),
                _ => None,
            }
        }
        let changes = entries(&left)
            .zip(entries(&right))
            .map(|(left, right)| layrs_core::scm::diff_entries(&left, &right));
        Ok(
            serde_json::json!({"conflictId":conflict,"beforeTerm":before,"afterTerm":after,"available":changes.is_some(),"changes":changes,"before":left,"after":right}),
        )
    }
    pub fn layer_named(&self, name: &str) -> Result<LayerId> {
        Self::layer_named_in(&self.state()?, name)
    }

    /// `layer_named` among the Layers of an already read `state`.
    pub fn layer_named_in(state: &super::WorkspaceState, name: &str) -> Result<LayerId> {
        let name = name.strip_prefix("@layer:").unwrap_or(name);
        let candidates: Vec<_> = state
            .layers
            .iter()
            .filter(|layer| layer.id().as_str() == name || layer.name() == name)
            .collect();
        match candidates.as_slice() {
            [layer] => Ok(layer.id().clone()),
            _ => Err(NativeClientError::InvalidState(
                "Layer is missing or ambiguous; use an exact ID",
            )),
        }
    }
    /// Plans the merge of `sources` into `target`. As in git, the folder is
    /// neither captured nor required clean: `accept_merge` writes only the paths
    /// the result changes, each proven to hold its base content first.
    pub fn preview_merge(
        &self,
        sources: &[StepId],
        target: &LayerId,
    ) -> Result<NativeMergePreview> {
        let (policy, limits) = (FileMergePolicy::default(), GraphMergeLimits::default());
        match self.lens_host()? {
            // It may run for long, and reads in sessions of its own: writers
            // never wait on it.
            Some(host) => {
                self.release_session();
                self.preview_sandboxed_merge(sources, target, policy, limits, &host)
            }
            // It only reads the Store: one held session.
            None => {
                let _session = super::restore::HeldSessionGuard::hold(self)?;
                self.preview_structural_merge(sources, target, policy, limits)
            }
        }
    }
    /// What merging `sources` into `target` comes to. It records nothing.
    pub fn plan_merge_steps(
        &self,
        sources: &[StepId],
        target: &LayerId,
    ) -> Result<NativeMergePlan> {
        let merge = match self.preview_merge(sources, target) {
            Err(NativeClientError::NothingToMerge) => return Ok(NativeMergePlan::NothingNew),
            merge => merge?,
        };
        let plan = merge.plan();
        if let ([_], [head]) = (sources, plan.target_heads()) {
            // A merge keeps every conflict of its inputs, those that the Step
            // resolved since included.
            if plan.merge_bases() == [head.clone()]
                && (plan.conflicts().is_empty() || self.conflicts_at(sources)?.is_empty())
            {
                return Ok(NativeMergePlan::FastForward(head.clone()));
            }
        }
        Ok(NativeMergePlan::Merge(merge))
    }
    /// Merges `sources` into `target`, and answers the plan of the merge, if it
    /// needed one. Conflicts are recorded only if `record_conflicts`: the edits
    /// of the folder are then captured first, as they must be a Step for the
    /// conflicts to be resolved or undone. Planned again when the target or the
    /// Store moved before the merge was accepted.
    pub fn merge_steps(
        &self,
        sources: &[StepId],
        target: &LayerId,
        record_conflicts: bool,
    ) -> Result<NativeMerge> {
        self.retry(|| {
            let span = layrs_store_local::perf::span("weave.prepare");
            let plan = self.plan_merge_steps(sources, target)?;
            drop(span);
            let _span = layrs_store_local::perf::span("weave.accept");
            let plan = match plan {
                NativeMergePlan::NothingNew => return Ok(NativeMerge::NothingNew),
                NativeMergePlan::FastForward(head) => {
                    return match self.fast_forward_layer(target, &head, &sources[0]) {
                        Ok(materialized) => Ok(NativeMerge::FastForward { materialized }),
                        // The Layer moved since: planned again.
                        Err(NativeClientError::NeedsIntegration) => {
                            Err(NativeClientError::StaleCapture)
                        }
                        Err(e) => Err(e),
                    };
                }
                NativeMergePlan::Merge(plan) => plan,
            };
            if !plan.plan().conflicts().is_empty() {
                // Those that the target has already are resolved first.
                let target_heads = plan.plan().target_heads();
                if !record_conflicts || !self.conflicts_at(target_heads)?.is_empty() {
                    return Ok(NativeMerge::Conflicts(plan, None));
                }
                let own = own_worktree(plan.expected_state())?;
                if own.active_layer_id() == Some(target)
                    && matches!(self.capture()?, CapturePlan::Change(_))
                {
                    // Planned again, with the edits.
                    return Err(NativeClientError::StaleCapture);
                }
                let accepted = self.accept_merge(&plan)?;
                return Ok(NativeMerge::Conflicts(plan, Some(accepted)));
            }
            Ok(NativeMerge::Accepted(self.accept_merge(&plan)?))
        })
    }
    /// Read-only preview; pending edits must be captured explicitly first.
    pub fn preview_named_weave(&self, source: &str, target: &str) -> Result<NativeMergePreview> {
        if self.is_dirty()? {
            return Err(NativeClientError::InvalidState(
                "capture pending edits before requesting a read-only preview",
            ));
        }
        let state = self.state()?;
        let sources = match self.named_step(source)? {
            Some(step) => vec![step],
            None => layer_heads(&state, &Self::layer_named_in(&state, source)?)?.to_vec(),
        };
        self.preview_merge(&sources, &Self::layer_named_in(&state, target)?)
    }
    /// The Step that `name` names, if it names one and not a Layer.
    pub fn named_step(&self, name: &str) -> Result<Option<StepId>> {
        let names_a_step = ["blake3:", "@marker:", "@release:"]
            .iter()
            .any(|kind| name.starts_with(kind));
        let step = names_a_step.then(|| self.resolve_step_name(name));
        Ok(step.transpose()?.map(|step| step.step_id))
    }
    /// The host that runs the Lenses, if the user configured one: only the
    /// environment of that user configures executable trust. Repository files
    /// and remote metadata never supply a worker pin.
    fn lens_host(&self) -> Result<Option<WasmHost>> {
        let worker = std::env::var_os("LAYRS_LENS_WORKER");
        let digest = std::env::var("LAYRS_LENS_WORKER_SHA256");
        let host = match (worker, digest) {
            (None, Err(std::env::VarError::NotPresent)) => return Ok(None),
            (Some(path), Ok(digest)) if std::path::Path::new(&path).is_absolute() => {
                WasmHost::open(std::path::Path::new(&path), &digest, Default::default())
                    .map_err(invalid("configured Lens host"))?
            }
            _ => {
                return Err(NativeClientError::InvalidState(
                    "configure both an absolute LAYRS_LENS_WORKER and LAYRS_LENS_WORKER_SHA256",
                ));
            }
        };
        let cache = super::remote::lenses::read_cache(self);
        let Some(cache) = cache.map_err(invalid("project Lens cache"))? else {
            return Ok(Some(host));
        };
        let mut host = host.restrict_to_project();
        for manifest in &cache.catalogue {
            host = host
                .with_project_manifest(manifest.clone())
                .map_err(invalid("project Lens catalogue"))?;
        }
        for module in &cache.modules {
            if !cache.pins.contains(&module.pin)
                || module.manifest.pin().as_ref() != Some(&module.pin)
            {
                return Err(NativeClientError::InvalidSnapshot(
                    "project Lens cache pin mismatch".into(),
                ));
            }
            let bytes =
                super::remote::lenses::read_module(self.store_root(), &module.module_digest)
                    .map_err(invalid("project Lens module"))?;
            host = host
                .with_package(module.manifest.clone(), bytes)
                .map_err(invalid("project Lens module"))?;
        }
        for association in &cache.associations {
            host = host
                .assign_extension(&association.extension, &association.lens_id)
                .map_err(invalid("project Lens association"))?;
        }
        Ok(Some(host))
    }
    /// The conflict documents of the selected Layer, as many as one merge may
    /// make: each is resolved by the ids found here.
    pub fn layer_conflicts(&self, layer: &LayerId) -> Result<Vec<serde_json::Value>> {
        self.conflicts_at(layer_heads(&self.state()?, layer)?)
    }
    /// The names of the Layers that the sides of conflicts in `layer` come from, by
    /// term: that of `layer` for the one that this folder had, which tells one
    /// received beside it, and of another one for the Step where it still is.
    pub fn conflict_side_names<'d>(
        &self,
        layer: &LayerId,
        documents: impl IntoIterator<Item = &'d serde_json::Value>,
    ) -> Result<BTreeMap<String, String>> {
        // Conflicts of one merge have the same sides.
        let mut merges = BTreeMap::<BTreeSet<StepId>, Vec<(StepId, String)>>::new();
        for document in documents {
            let sides = document["sides"].as_array().into_iter().flatten();
            let sides = sides.map(|side| {
                let step = side["provenance"]["stepId"].as_str().unwrap_or_default();
                let term = side["termId"].as_str().unwrap_or_default();
                Ok((StepId::parse(step)?, term.to_owned()))
            });
            let sides: Vec<_> = sides.collect::<Result<_>>()?;
            let steps = sides.iter().map(|side| side.0.clone()).collect();
            merges.entry(steps).or_default().extend(sides);
        }
        if merges.is_empty() {
            return Ok(BTreeMap::new());
        }
        let state = self.state()?;
        let mut had = vec![];
        let mut unknown: Vec<_> = merges.keys().collect();
        self.visit_operations(MOST_OPERATIONS, |reader, operation| {
            let view = reader.get_repository_view(operation.resulting_view_id())?;
            let view = view.ok_or(NativeClientError::Missing("View"))?;
            let heads = view.heads_of(layer).to_vec();
            unknown.retain(|sides| alone(&heads, sides).is_none());
            had.push(heads);
            Ok(!unknown.is_empty())
        })?;
        let mut names = BTreeMap::new();
        for (steps, sides) in merges {
            let own = had.iter().find_map(|heads| alone(heads, &steps));
            let beside = |heads: &Vec<StepId>, step| {
                own.is_some_and(|own| heads.contains(own)) && heads.contains(step)
            };
            let mut labels = BTreeMap::new();
            for step in &steps {
                let label = if own == Some(step) {
                    Some(state.layer_label(layer).to_owned())
                } else if had.iter().any(|heads| beside(heads, step)) {
                    Some(format!("{}, received", state.layer_label(layer)))
                } else {
                    let other = self.other_layer_at(step, layer)?;
                    other.map(|other| state.layer_label(&other).to_owned())
                };
                labels.extend(label.map(|label| (step, label)));
            }
            for (step, term) in sides {
                names.extend(labels.get(&step).map(|label| (term, label.clone())));
            }
        }
        Ok(names)
    }
    /// The conflict documents that `steps` hold, by path.
    pub fn conflicts_at(&self, steps: &[StepId]) -> Result<Vec<serde_json::Value>> {
        let state = self.state()?;
        let store = self.open_store()?;
        let reader = NativeScmReader::new(&store)?;
        let admitted = |id: &StoreObjectId| -> Result<()> {
            if !reader.object_admitted_to_space(id, state.space.id())? {
                return Err(NativeClientError::Missing("object admitted to this Space"));
            }
            Ok(())
        };
        let mut pending = vec![];
        let mut visited = BTreeSet::new();
        let mut conflicts = BTreeSet::new();
        let mut result = vec![];
        let mut bytes = 0usize;
        let mut entries = 0usize;
        let most = GraphMergeLimits::default();
        for head in steps {
            admitted(&StoreObjectId::Step(head.clone()))?;
            pending.push((
                reader
                    .get_step(head)?
                    .ok_or(NativeClientError::Missing("Layer head"))?
                    .root_tree_id()
                    .clone(),
                0,
            ));
        }
        while let Some((id, depth)) = pending.pop() {
            if depth > 128 || visited.len() > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
                return Err(NativeClientError::InvalidState("conflict traversal limit"));
            }
            if !visited.insert(id.clone()) {
                continue;
            }
            admitted(&StoreObjectId::Tree(id.clone()))?;
            let tree = reader
                .get_tree(&id)?
                .ok_or(NativeClientError::Missing("conflict Tree"))?;
            entries = entries.saturating_add(tree.entries().len());
            if entries > layrs_core::scm::MAX_CHECKOUT_ENTRIES {
                return Err(NativeClientError::InvalidState("conflict traversal limit"));
            }
            for entry in tree.entries() {
                match entry.target() {
                    TreeEntryTarget::Tree { tree_id } => pending.push((tree_id.clone(), depth + 1)),
                    TreeEntryTarget::Conflict { conflict_id }
                        if conflicts.insert(conflict_id.clone()) =>
                    {
                        admitted(&StoreObjectId::Conflict(conflict_id.clone()))?;
                        let conflict = reader
                            .get_conflict(conflict_id)?
                            .ok_or(NativeClientError::Missing("Conflict"))?;
                        bytes = bytes.saturating_add(conflict.canonical_json().len());
                        if bytes > most.max_output_bytes || conflicts.len() > most.max_paths {
                            return Err(NativeClientError::InvalidState(
                                "this Layer holds more conflicts than one merge may make",
                            ));
                        }
                        result.push(serde_json::json!({"conflictId":conflict_id,"document":serde_json::from_slice::<serde_json::Value>(conflict.canonical_json()).map_err(|_|NativeClientError::InvalidState("invalid Conflict JSON"))?}));
                    }
                    _ => {}
                }
            }
        }
        result.sort_by_cached_key(|conflict| {
            let places = conflict["document"]["placements"].as_array();
            let paths = places.into_iter().flatten();
            let paths = paths.filter_map(|place| place["path"].as_str());
            paths.min().map(str::to_owned)
        });
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_received_beside_that_of_the_folder_is_not_its_own() {
        let step = |digit: &str| StepId::parse(format!("blake3:{}", digit.repeat(64))).unwrap();
        let [older, ours, received, merge] = ["0", "1", "2", "3"].map(step);
        for (ours, received) in [(&ours, &received), (&received, &ours)] {
            let mut both = vec![ours.clone(), received.clone()];
            both.sort();
            let sides = both.iter().cloned().collect();
            let had = [
                vec![merge.clone()],
                both,
                vec![ours.clone()],
                vec![older.clone()],
            ];
            let own = |had: &[Vec<_>]| had.iter().find_map(|heads| alone(heads, &sides)).cloned();
            assert_eq!(own(&had), Some(ours.clone()));
            assert_eq!(own(&had[..2]), None);
        }
    }
}
