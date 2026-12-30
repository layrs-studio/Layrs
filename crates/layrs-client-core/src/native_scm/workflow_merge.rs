use super::{
    references::layer_heads, restore::retry_stale, NativeAcceptedMerge, NativeClientError,
    NativeMergePreview, NativeWorkspace, Result, WorkspaceState,
};
use layrs_core::scm::*;
use layrs_store::scm::{ScmReader, StoreObjectId};
use layrs_store_local::scm_v1::NativeScmReader;
use layrs_weave::{graph_merge::GraphMergeLimits, reconciliation::FileMergePolicy};
use std::collections::BTreeSet;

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
    pub fn prepare_named_weave(&self, source: &str, target: &str) -> Result<NativeMergePreview> {
        self.named_weave(source, target, Some(true))
    }
    /// As `prepare_named_weave` without capturing this folder, for a Room
    /// merge. As in git, its working changes are neither recorded nor required
    /// clean; `accept_merge` writes only the paths the result changes, each
    /// proven to hold its base content first.
    pub fn prepare_named_weave_without_capture(
        &self,
        source: &str,
        target: &str,
    ) -> Result<NativeMergePreview> {
        self.named_weave(source, target, None)
    }
    /// Merges as `prepare_named_weave_without_capture` prepares it, unless it
    /// conflicts. Prepared again, as a fast-forward is, when the target or the
    /// Store moved before it was accepted.
    pub fn merge_named_without_capture(
        &self,
        source: &str,
        target: &str,
    ) -> Result<(NativeMergePreview, Option<NativeAcceptedMerge>)> {
        retry_stale(|| {
            let span = layrs_store_local::perf::span("room.merge.weave_prepare");
            let plan = self.prepare_named_weave_without_capture(source, target)?;
            drop(span);
            let _span = layrs_store_local::perf::span("room.merge.weave_accept");
            let clean = plan.plan().conflicts().is_empty();
            let accepted = clean.then(|| self.accept_merge(&plan)).transpose()?;
            Ok((plan, accepted))
        })
    }
    /// Read-only preview; pending edits must be captured explicitly first.
    pub fn preview_named_weave(&self, source: &str, target: &str) -> Result<NativeMergePreview> {
        self.named_weave(source, target, Some(false))
    }
    /// `capture`: Some(true) captures first, Some(false) requires a clean
    /// folder, None does neither.
    fn named_weave(
        &self,
        source: &str,
        target: &str,
        capture: Option<bool>,
    ) -> Result<NativeMergePreview> {
        // Only the launching user's deployment environment configures executable
        // trust. Repository files and remote metadata never supply a worker pin.
        let worker = std::env::var_os("LAYRS_LENS_WORKER");
        let digest = std::env::var("LAYRS_LENS_WORKER_SHA256");
        let host = match (worker, digest) {
            (None, Err(std::env::VarError::NotPresent)) => None,
            (Some(path), Ok(digest)) if std::path::Path::new(&path).is_absolute() => Some(
                layrs_weave::wasm_host::WasmHost::open(
                    std::path::Path::new(&path),
                    &digest,
                    Default::default(),
                )
                .map_err(|error| {
                    NativeClientError::InvalidSnapshot(format!("configured Lens host: {error}"))
                })?,
            ),
            _ => {
                return Err(NativeClientError::InvalidState(
                    "configure both an absolute LAYRS_LENS_WORKER and LAYRS_LENS_WORKER_SHA256",
                ));
            }
        };
        let host = if let Some(mut host) = host {
            if let Some(cache) = super::remote::lenses::read_cache(self).map_err(|error| {
                NativeClientError::InvalidSnapshot(format!("project Lens cache: {error}"))
            })? {
                host = host.restrict_to_project();
                for manifest in &cache.catalogue {
                    host = host
                        .with_project_manifest(manifest.clone())
                        .map_err(|error| {
                            NativeClientError::InvalidSnapshot(format!(
                                "project Lens catalogue: {error}"
                            ))
                        })?;
                }
                for module in &cache.modules {
                    if !cache.pins.contains(&module.pin)
                        || module.manifest.pin().as_ref() != Some(&module.pin)
                    {
                        return Err(NativeClientError::InvalidSnapshot(
                            "project Lens cache pin mismatch".into(),
                        ));
                    }
                    let bytes = super::remote::lenses::read_module(
                        self.store_root(),
                        &module.module_digest,
                    )
                    .map_err(|error| {
                        NativeClientError::InvalidSnapshot(format!("project Lens module: {error}"))
                    })?;
                    host = host
                        .with_package(module.manifest.clone(), bytes)
                        .map_err(|error| {
                            NativeClientError::InvalidSnapshot(format!(
                                "project Lens module: {error}"
                            ))
                        })?;
                }
                for association in &cache.associations {
                    host = host
                        .assign_extension(&association.extension, &association.lens_id)
                        .map_err(|error| {
                            NativeClientError::InvalidSnapshot(format!(
                                "project Lens association: {error}"
                            ))
                        })?;
                }
            }
            Some(host)
        } else {
            None
        };
        let named = |state: &WorkspaceState| {
            let heads = if source.starts_with("blake3:")
                || source.starts_with("@marker:")
                || source.starts_with("@release:")
            {
                vec![self.resolve_step_name(source)?.step_id]
            } else {
                layer_heads(state, &Self::layer_named_in(state, source)?)?.to_vec()
            };
            Ok::<_, NativeClientError>((Self::layer_named_in(state, target)?, heads))
        };
        let after_capture = match capture {
            Some(true) => {
                let (_, named) = self.capture_to_make(CaptureReason::BeforeOperation, named)?;
                Some(named)
            }
            Some(false) if self.is_dirty()? => {
                return Err(NativeClientError::InvalidState(
                    "capture pending edits before requesting a read-only preview",
                ));
            }
            _ => None,
        };
        // The structural preview only reads the Store: one held session. A
        // Lens host may run for long: it reads in sessions of its own, so
        // writers never wait on it.
        let _session = if host.is_none() {
            Some(super::restore::HeldSessionGuard::hold(self)?)
        } else {
            None
        };
        let (target, source_heads) = match after_capture {
            Some(named) => named,
            None => named(&self.state()?)?,
        };
        let policy = FileMergePolicy::default();
        match host {
            Some(host) => self.preview_sandboxed_merge(
                &source_heads,
                &target,
                policy,
                GraphMergeLimits::default(),
                &host,
            ),
            None => self.preview_structural_merge(
                &source_heads,
                &target,
                policy,
                GraphMergeLimits::default(),
            ),
        }
    }
    /// The conflict documents of the selected Layer, as many as one merge may
    /// make: each is resolved by the ids found here.
    pub fn layer_conflicts(&self, layer: &LayerId) -> Result<Vec<serde_json::Value>> {
        let state = self.state()?;
        let heads = layer_heads(&state, layer)?;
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
        for head in heads {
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
        Ok(result)
    }
}
