//! The Git bridge: a repository scanned (or its scan cached), imported and
//! exported.
use super::*;
use layrs_git_bridge::{BridgeProgress, ExportMode, GitBridgeLimits, ImportPlan, ImportSelection};

// Progress goes to stderr, preserving the machine-readable stdout envelope.
fn progress() -> impl FnMut(&BridgeProgress) -> bool {
    let mut last = None;
    let mut phase = None;
    move |progress| {
        let now = std::time::Instant::now();
        if phase != Some(progress.phase)
            || last.is_none_or(|at: std::time::Instant| now.duration_since(at).as_millis() >= 500)
        {
            eprintln!(
                "Git {:?}: {}/{}; {} objects; {} bytes",
                progress.phase,
                progress.completed,
                progress.total.map_or_else(|| "?".into(), |v| v.to_string()),
                progress.objects,
                progress.bytes
            );
            last = Some(now);
            phase = Some(progress.phase);
        }
        true
    }
}

fn limits(seconds: u32) -> GitBridgeLimits {
    GitBridgeLimits {
        max_duration_ms: u64::from(seconds) * 1000,
        ..Default::default()
    }
}

fn selection(references: &[String]) -> ImportSelection {
    if references.is_empty() {
        ImportSelection::AllLocalReferences
    } else {
        ImportSelection::References(references.to_vec())
    }
}

pub(super) fn cache_scan(
    source: &Path,
    output: &Path,
    references: &[String],
    seconds: u32,
) -> Result<Rendered, CliError> {
    let checkpoint = layrs_git_bridge::prepare_git_scan_checkpoint(
        source,
        output,
        &selection(references),
        limits(seconds),
        &mut progress(),
    )
    .map_err(error)?;
    Ok(Rendered {
        human: format!(
            "Cached {} commits at {}\nPin: {}\nThe cache contains the selected history; protect it like the source repository.",
            checkpoint.commits,
            checkpoint.path.display(),
            checkpoint.digest
        ),
        data: json!({"checkpoint":checkpoint}),
    })
}

pub(super) fn scan(
    source: &Path,
    references: &[String],
    seconds: u32,
) -> Result<ImportPlan, CliError> {
    let references = selection(references);
    layrs_git_bridge::scan_git_selected_with_progress(
        source,
        &references,
        limits(seconds),
        &mut progress(),
    )
    .map_err(error)
}

pub(super) fn resume(
    checkpoint: &Path,
    digest: &str,
    seconds: u32,
) -> Result<ImportPlan, CliError> {
    layrs_git_bridge::resume_git_scan_checkpoint(
        checkpoint,
        digest,
        limits(seconds),
        &mut progress(),
    )
    .map_err(error)
}

pub(super) fn dry_run(plan: &ImportPlan, commits: &str) -> Rendered {
    let report = plan.report();
    Rendered {
        human: format!(
            "{} {commits}, {} references\n{}",
            report.commits.len(),
            report.references.len(),
            report.warnings.join("\n")
        ),
        data: json!({"dryRun":true,"report":report}),
    }
}

pub(super) fn install(workspace: &NativeWorkspace, plan: &ImportPlan) -> Result<Value, CliError> {
    let outcome = plan.install(workspace).map_err(error)?;
    Ok(json!({"import":outcome,"report":plan.report()}))
}

pub(super) fn export_mode(
    snapshot: Option<&str>,
    references: &[String],
) -> Result<ExportMode, CliError> {
    Ok(match snapshot {
        Some(id) => ExportMode::Snapshot {
            step_id: StepId::parse(id).map_err(error)?,
            reference: "refs/heads/main".into(),
        },
        None if references.is_empty() => ExportMode::History,
        None => ExportMode::SelectedHistory {
            references: references.to_vec(),
        },
    })
}

pub(super) fn export(
    workspace: &NativeWorkspace,
    destination: &Path,
    mode: ExportMode,
    resume: bool,
    seconds: u32,
) -> Result<Value, CliError> {
    let report = layrs_git_bridge::export_workspace(
        workspace,
        &absolute(destination)?,
        mode,
        limits(seconds),
        resume,
        &mut progress(),
    )
    .map_err(error)?;
    Ok(json!({"export":report}))
}
