//! Validation of reproducible Weave execution records.
use super::*;

fn require(holds: bool, field: &'static str, message: &str) -> V3Result<()> {
    ensure(holds, "invalid_weave_record", field, message)
}

fn validate_algorithm(value: &AlgorithmVersion, field: &'static str) -> V3Result<()> {
    let id = value.id.as_bytes();
    let named = (1..=128).contains(&id.len())
        && id
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    require(
        named && (1..=64).contains(&value.version.len()),
        field,
        "invalid algorithm id/version",
    )
}

pub(super) fn validate_weave(weave: &WeaveReceiptRecord) -> V3Result<()> {
    require(
        [&weave.source_heads, &weave.target_heads_before]
            .iter()
            .all(|heads| (1..=128).contains(&heads.len())),
        "record.heads",
        "Weave head sets require 1..=128 entries",
    )?;
    sorted_unique(&weave.source_heads, "record.sourceHeads")?;
    sorted_unique(&weave.target_heads_before, "record.targetHeadsBefore")?;
    validate_merge_bases(&weave.merge_bases)?;
    sorted_unique(&weave.conflict_ids, "record.conflictIds")?;
    require(
        weave.outcome != WeaveOutcome::Clean || weave.conflict_ids.is_empty(),
        "record.conflictIds",
        "clean Weave cannot retain conflicts",
    )?;
    require(
        weave.outcome != WeaveOutcome::Conflicted || !weave.conflict_ids.is_empty(),
        "record.conflictIds",
        "conflicted Weave requires conflicts",
    )?;
    validate_executions(&weave.lens_executions)?;
    validate_profile(&weave.determinism_profile)
}

fn validate_merge_bases(bases: &[MergeBase]) -> V3Result<()> {
    max_len(bases, 128, "record.mergeBases")?;
    let ids: Vec<_> = bases.iter().map(MergeBase::base_id).collect();
    sorted_unique(&ids, "record.mergeBases")?;
    for base in bases {
        if let MergeBase::Virtual {
            source_step_ids,
            algorithm,
            ..
        } = base
        {
            require(
                (2..=128).contains(&source_step_ids.len()),
                "record.mergeBases.sourceStepIds",
                "virtual base requires 2..=128 Steps",
            )?;
            sorted_unique(source_step_ids, "record.mergeBases.sourceStepIds")?;
            validate_algorithm(algorithm, "record.mergeBases.algorithm")?;
        }
    }
    Ok(())
}

fn validate_executions(executions: &[LensExecution]) -> V3Result<()> {
    max_len(executions, 100_000, "record.lensExecutions")?;
    let ids: Vec<_> = executions.iter().map(|e| &e.execution_id).collect();
    sorted_unique(&ids, "record.lensExecutions")?;
    for execution in executions {
        require(
            (2..=192).contains(&execution.term_roles.len()),
            "record.lensExecutions.termRoles",
            "requires 2..=192 roles",
        )?;
        let roles = execution.term_roles.iter().map(|r| (&r.term_id, r.role));
        let roles: Vec<_> = roles.collect();
        sorted_unique(&roles, "record.lensExecutions.termRoles")?;
        let (conflicts, message) = match execution.result {
            LensExecutionResult::AutoResolved => (false, "auto-resolved execution must use null"),
            LensExecutionResult::Conflicted | LensExecutionResult::StructuralFallback => {
                (true, "non-auto execution requires Conflict ID")
            }
        };
        require(
            execution.conflict_id.is_some() == conflicts,
            "record.lensExecutions.conflictId",
            message,
        )?;
    }
    Ok(())
}

fn validate_profile(profile: &DeterminismProfile) -> V3Result<()> {
    validate_algorithm(
        &profile.merge_algorithm,
        "record.determinismProfile.mergeAlgorithm",
    )?;
    validate_algorithm(
        &profile.base_algorithm,
        "record.determinismProfile.baseAlgorithm",
    )?;
    let ambient = &profile.host_policy.ambient_capabilities;
    require(
        !(ambient.network
            || ambient.wall_clock
            || ambient.randomness
            || ambient.locale
            || ambient.host_filesystem
            || ambient.environment),
        "record.determinismProfile.hostPolicy",
        "ambient capabilities must all be false",
    )?;
    let policy = &profile.resolution_policy;
    require(
        !policy.automatic_side_selection && !policy.allowed_methods.is_empty(),
        "record.determinismProfile.resolutionPolicy",
        "automatic side selection is false and methods are non-empty",
    )?;
    sorted_unique(
        &policy.allowed_methods,
        "record.determinismProfile.resolutionPolicy.allowedMethods",
    )?;
    let limits = &profile.limits;
    let set = [
        limits.max_memory_bytes,
        limits.max_execution_ms,
        limits.max_input_bytes,
        limits.max_output_bytes,
        limits.max_blocks,
        limits.max_segments,
        limits.max_paths,
        limits.max_recursion_depth,
    ];
    require(
        !set.contains(&0) && limits.max_fuel.as_ref() != Some(&0),
        "record.determinismProfile.limits",
        "all configured limits must be positive",
    )
}
