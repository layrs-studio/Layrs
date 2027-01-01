//! The receipt of an accepted plan: what was merged, by which exact
//! implementation, and within which limits.

use super::*;
use layrs_sync::v3::*;

/// Every source of the merge. Those of the merge of lines are in `layrs_lens_text`.
pub(super) const SOURCES: [&str; 18] = [
    include_str!("../graph_merge.rs"),
    include_str!("ahead.rs"),
    include_str!("bases.rs"),
    include_str!("canonical.rs"),
    include_str!("choices.rs"),
    include_str!("conflict_layout.rs"),
    include_str!("files.rs"),
    include_str!("receipt.rs"),
    include_str!("renames.rs"),
    include_str!("renames/model.rs"),
    include_str!("renames/shape.rs"),
    include_str!("replay.rs"),
    include_str!("resolution.rs"),
    include_str!("semantic_blocks.rs"),
    include_str!("semantic_blocks/build.rs"),
    include_str!("semantic_blocks/resolve.rs"),
    include_str!("structural.rs"),
    include_str!("text.rs"),
];

pub struct ReceiptContext {
    pub space_id: SpaceId,
    pub operation_id: OperationId,
    pub created_at: Timestamp,
    pub gate_snapshot_id: Option<ObjectId>,
}

fn recorded(action: FailureAction) -> ResolutionFailureAction {
    match action {
        FailureAction::Reject => ResolutionFailureAction::Reject,
        FailureAction::StructuralFallback => ResolutionFailureAction::StructuralFallback,
    }
}

impl GraphMergePlan {
    pub fn accepted_receipt(&self, context: ReceiptContext) -> MergeResult<WeaveReceiptRecord> {
        for (id, conflict) in &self.conflicts {
            let mut executions = self.executions.iter();
            if !conflict.document()["lensPin"].is_null()
                && !executions.any(|e| e.conflict.as_ref() == Some(id))
            {
                return Err(GraphMergeError::Unsupported("inherited Lens conflicts need a matching execution profile before receipt admission".into()));
            }
        }
        let profile = self.determinism_profile()?;
        let mut executions = self
            .executions
            .iter()
            .map(|pending| pending.recorded(&profile.profile_id))
            .collect::<MergeResult<Vec<_>>>()?;
        executions.sort_by(|a, b| a.execution_id.cmp(&b.execution_id));
        let merge_base = |step: &StepId| -> MergeResult<MergeBase> {
            Ok(MergeBase::Step {
                base_id: ObjectId::parse(step.as_str()).map_err(invalid)?,
                step_id: step.clone(),
            })
        };
        let mut receipt = WeaveReceiptRecord {
            schema_version: WeaveReceiptSchemaVersion::V1,
            weave_id: profile.profile_id.clone(),
            space_id: context.space_id,
            source_heads: self.source_heads.clone(),
            target_heads_before: self.target_heads.clone(),
            merge_bases: self
                .merge_bases
                .iter()
                .map(merge_base)
                .collect::<MergeResult<Vec<_>>>()?,
            result_step_id: self.step.id().clone(),
            outcome: if self.conflicts.is_empty() {
                WeaveOutcome::Clean
            } else {
                WeaveOutcome::Conflicted
            },
            conflict_ids: self.conflicts.keys().cloned().collect(),
            lens_executions: executions,
            determinism_profile: profile,
            operation_id: context.operation_id,
            gate_snapshot_id: Nullable(context.gate_snapshot_id),
            created_at: context.created_at,
        };
        receipt.weave_id = identity("layrs-weave-receipt-v1", &receipt, "weaveId")?;
        Ok(receipt)
    }

    /// Digest of the exact implementation and of every limit and policy it runs
    /// under.
    fn execution_policy_digest(&self) -> MergeResult<Sha256Id> {
        let sources = SOURCES.iter().chain(&layrs_lens_text::SOURCES);
        let implementation = sources
            .map(|source| layrs_lens_sdk::sha256_digest(source.replace("\r\n", "\n").as_bytes()));
        let implementation: Vec<_> = implementation.collect();
        let policy = json!({
            "algorithm": "layrs.native-tree-merge.v1",
            "implementation": implementation,
            "enforcedHost":self.enforced_host,
            "renameAnalysis":renames::POLICY_ID,
            "maxSteps": self.limits.max_steps,
            "fileLimits": {
                "input":self.file_policy.limits.max_input_bytes,
                "output":self.file_policy.limits.max_output_bytes,
                "diffCells":self.file_policy.limits.max_diff_cells,
                "blocks":self.file_policy.limits.max_blocks,
                "segments":self.file_policy.limits.max_segments
            },
            "unsupported":format!("{:?}",self.file_policy.unsupported),
            "quota":format!("{:?}",self.file_policy.quota)
        });
        Sha256Id::parse(layrs_lens_sdk::sha256_digest(
            &canonical_json(&policy).map_err(invalid)?,
        ))
        .map_err(invalid)
    }

    /// Only the plan's own limits describe the planner: those of a Lens call
    /// are the host's, or the smallest ones when no Lens is called.
    fn determinism_profile(&self) -> MergeResult<DeterminismProfile> {
        let (host_id, memory_bytes, deadline_ms, fuel) = match &self.enforced_host {
            Some(host) => (
                wasm_host::HOST_ID,
                host.limits.process.memory_bytes as u64,
                host.limits.process.deadline_ms as u64,
                Some(host.limits.fuel),
            ),
            None => ("layrs.no-lens-execution", 1, 1, None),
        };
        let sha = self.execution_policy_digest()?;
        let unsupported = recorded(self.file_policy.unsupported);
        let quota = recorded(self.file_policy.quota);
        // Only a host outlives a Lens that fails.
        let lens_failure = match self.enforced_host {
            Some(_) => unsupported,
            None => ResolutionFailureAction::Reject,
        };
        let mut value = json!({
            "canonicalization":{"id":"rfc8785","version":"RFC8785"},"contentHash":{"id":"blake3","version":"1"},
            "mergeAlgorithm":{"id":"layrs.native-tree-merge","version":"1"},"baseAlgorithm":{"id":"layrs.step-dag-bases","version":"1"},
            "hostPolicy":{"id":host_id,"version":"1","digest":sha,"ambientCapabilities":{"network":false,"wallClock":false,"randomness":false,"locale":false,"hostFilesystem":false,"environment":false}},
            "resolutionPolicy":{"id":"layrs.structural","version":"1","digest":sha,"allowedMethods":["select_term"],"automaticSideSelection":false,
                "absentSemantics":"distinct_from_empty_file","combineOrder":"term_id_ascii","manualInput":"forbidden","renameResolution":"forbidden",
                "onUnsupportedLens":unsupported,"onUnavailableLens":"reject","onTimeout":"reject","onQuotaExceeded":quota,"onTrap":lens_failure,"onInvalidOutput":lens_failure,"onInvalidSignature":"reject","onDigestMismatch":"reject"},
            "limits":{"maxMemoryBytes":memory_bytes,"maxExecutionMs":deadline_ms,"maxFuel":fuel,"maxInputBytes":self.limits.max_input_bytes,"maxOutputBytes":self.limits.max_output_bytes,
                "maxBlocks":self.file_policy.limits.max_blocks,"maxSegments":self.file_policy.limits.max_segments,"maxPaths":self.limits.max_paths,"maxRecursionDepth":self.limits.max_depth}
        });
        value["profileId"] = json!(digest("layrs-determinism-profile-v1", &value)?);
        serde_json::from_value(value).map_err(invalid)
    }
}

impl PendingExecution {
    fn recorded(&self, profile: &ObjectId) -> MergeResult<LensExecution> {
        let mut execution = LensExecution {
            execution_id: profile.clone(),
            path: self.path.clone(),
            pin: layrs_sync::v3::LensPin {
                lens_id: self.pin.lens_id.clone(),
                version: self.pin.version.clone(),
                digest: Sha256Id::parse(&self.pin.digest).map_err(invalid)?,
            },
            implementation_digest: Sha256Id::parse(&self.implementation_digest).map_err(invalid)?,
            determinism_profile_id: profile.clone(),
            term_roles: self.term_roles.clone(),
            result: if self.conflict.is_some() {
                LensExecutionResult::StructuralFallback
            } else {
                LensExecutionResult::AutoResolved
            },
            conflict_id: Nullable(self.conflict.clone()),
        };
        execution.execution_id = identity("layrs-lens-execution-v1", &execution, "executionId")?;
        Ok(execution)
    }
}

/// The id of a record: the digest of its other fields.
fn identity(domain: &'static str, record: &impl Serialize, id: &str) -> MergeResult<ObjectId> {
    let mut value = serde_json::to_value(record).map_err(invalid)?;
    value.as_object_mut().expect("a record").remove(id);
    digest(domain, &value)
}
