use crate::{error::CliError, render::Rendered};
use layrs_client_core::native_scm::{
    MaintenancePasses, NativeWorkspace, run_maintenance_passes, warm_step_projections,
};
use layrs_store_local::scm_v1::{
    MaintenanceOutcome, MetadataRewrite, ProjectionTrim, rewrite_metadata, trim_projections,
};
use std::path::Path;

/// Maintenance passes over the Store at `store_root` (council s17, B2b):
/// consolidate the pack files batches leave out, building outside the
/// Store lock.
pub(super) fn maintain(store_root: &Path) -> Result<Rendered, CliError> {
    let passes = run_maintenance_passes(store_root, true);
    let consolidated = passes.as_ref().map_or(0, |passes| passes.consolidated);
    // Format 8: the cached projections no Worktree or Room stands on are
    // removed, and once a pass retired packs the others may name files in,
    // they are read again so the next command finds them (best effort,
    // reported in the data only).
    let projections = match trim_projections(store_root) {
        Ok(ProjectionTrim::Unsupported) => None,
        Ok(ProjectionTrim::Trimmed { removed, bases }) => {
            if consolidated > 0 {
                warm_step_projections(store_root, &bases);
            }
            Some(serde_json::json!({ "status": "trimmed", "removed": removed }))
        }
        Ok(ProjectionTrim::Skipped) => Some(serde_json::json!({ "status": "skipped" })),
        Err(error) => Some(serde_json::json!({ "status": "failed", "error": error })),
    };
    // Format 8: the metadata database is rewritten once it has grown enough
    // (any size when asked explicitly), even after a failed pass; a failure
    // is reported, not fatal. Other formats have no rewrite and no field.
    let (rewrite_human, rewrite_data) = match rewrite_metadata(store_root, false) {
        Ok(MetadataRewrite::Unsupported) => (None, None),
        Ok(MetadataRewrite::Rewritten { before, after }) => (
            Some(format!(
                "Rewrote the metadata database: {before} to {after} pages."
            )),
            Some(
                serde_json::json!({ "status": "rewritten", "beforePages": before, "afterPages": after }),
            ),
        ),
        Ok(MetadataRewrite::Busy) => (None, Some(serde_json::json!({ "status": "busy" }))),
        Ok(MetadataRewrite::NotDue | MetadataRewrite::Paused) => {
            (None, Some(serde_json::json!({ "status": "notDue" })))
        }
        Err(error) => (
            Some(format!("Rewriting the metadata database failed: {error}")),
            Some(serde_json::json!({ "status": "failed", "error": error })),
        ),
    };
    let with_rewrite = |human: String| match &rewrite_human {
        Some(line) => format!("{human}\n{line}"),
        None => human,
    };
    let MaintenancePasses {
        last: outcome,
        consolidated,
        failure,
    } = passes.map_err(|error| CliError::runtime(with_rewrite(error)))?;
    let with_data = |mut data: serde_json::Value| {
        if let Some(metadata) = &rewrite_data {
            data["metadata"] = metadata.clone();
        }
        if let Some(projections) = &projections {
            data["projections"] = projections.clone();
        }
        data
    };
    if consolidated > 0 {
        let mut human = format!("Consolidated {consolidated} packs.");
        if let Some(failure) = &failure {
            human.push_str(&format!("\nA later pass failed: {failure}"));
        }
        return Ok(Rendered {
            human: with_rewrite(human),
            data: with_data(serde_json::json!({
                "status": "consolidated",
                "packs": consolidated,
                "warning": failure,
            })),
        });
    }
    let (human, status, packs) = match outcome {
        MaintenanceOutcome::Busy => (
            "Busy: another maintenance pass or a long command holds the Store. Run it again."
                .to_owned(),
            "busy",
            0,
        ),
        MaintenanceOutcome::NothingToDo => ("Nothing to consolidate.".to_owned(), "nothingToDo", 0),
        MaintenanceOutcome::Abandoned => (
            "Pack files changed during maintenance; nothing published. Run it again.".to_owned(),
            "abandoned",
            0,
        ),
        MaintenanceOutcome::Consolidated { packs } => (
            format!("Consolidated {packs} packs into one."),
            "consolidated",
            packs,
        ),
    };
    Ok(Rendered {
        human: with_rewrite(human),
        data: with_data(serde_json::json!({ "status": status, "packs": packs })),
    })
}

/// Discovery uses audit validation: a durable maintenance journal fences
/// normal Store admission until this explicit resume command finishes.
pub(super) fn compact(start: &Path, resume: bool) -> Result<Rendered, CliError> {
    let start = std::path::absolute(start).map_err(super::error)?;
    let mut checkout = None;
    for ancestor in start.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".layrs")) {
            Ok(_) => {
                checkout = Some(ancestor);
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(super::error(error)),
        }
    }
    let checkout = checkout.ok_or_else(|| CliError::runtime("No native .layrs checkout found."))?;
    let store = NativeWorkspace::audit_worktree_store(checkout).map_err(super::error)?;
    let report = if resume {
        store.resume_metadata_compaction()
    } else {
        store.compact_metadata()
    }
    .map_err(super::error)?;
    Ok(Rendered {
        human: format!(
            "Metadata compacted: {} -> {} bytes. {} rows retained.\nHistory preserved. Backup: {}\nRestart any active history traversal.",
            report.before_bytes,
            report.after_bytes,
            report.retained_rows,
            report.backup_directory.display()
        ),
        data: serde_json::to_value(report).map_err(super::error)?,
    })
}
