//! Local exact-version operations shared by CLI and Desktop. These entrypoints
//! never acquire bytes from a server; online preparation is a separate action.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use layrs_core::{
    projection::{AvailabilityRequest, ProjectionVersion},
    scm::{RepoPath, StoreId, WorktreeId},
};
use layrs_store_local::projection::{
    PartialStoreFamily, PartialStoreIdentity, ProjectionInspection, ProjectionStore,
    RecoveryBinding, RestorePreview, RestoreSource, SharedQuota,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ProjectionOfflineAction {
    InspectConversionSource {},
    InspectRecovery {},
    RecoverDatabases {
        expected: RecoveryBinding,
    },
    ResumeInitialization {
        expected: RecoveryBinding,
    },
    CurrentVersion {},
    Availability {
        request: AvailabilityRequest,
    },
    Compare {
        request: AvailabilityRequest,
    },
    ReadFile {
        version: ProjectionVersion,
        path: RepoPath,
        max_bytes: u32,
    },
    PreviewRestore {
        expected_generation: u64,
        version: ProjectionVersion,
        paths: Vec<RepoPath>,
    },
    ApplyRestore {
        preview: RestorePreview,
    },
    Preparations {},
    ReleasePreparation {
        id: String,
    },
    CancelSharedReservation {
        expected: RecoveryBinding,
    },
    ReleaseGenerationRetention {
        generation: u64,
    },
    FamilyUsage {},
    SetFamilyQuota {
        bytes: u64,
    },
    EvictUnretained {},
    CreateFamily {
        path: PathBuf,
        quota_bytes: u64,
    },
    ConvertIntoFamily {
        family_root: PathBuf,
        destination: PathBuf,
    },
    ResumeConversion {
        destination: PathBuf,
    },
    AbandonConversion {
        family_root: PathBuf,
        destination: PathBuf,
    },
}

/// Discovery, recovery and conversion each open the checkout in their own way:
/// showing a surface must not resume an interrupted operation.
pub fn execute_projection_offline(
    root: impl AsRef<Path>,
    action: ProjectionOfflineAction,
) -> Result<Value, String> {
    use ProjectionOfflineAction as Action;
    let root = root.as_ref();
    let open = || ProjectionStore::open(root).map_err(error);
    let recovery = |expected| ProjectionStore::open_bound_recovery(root, expected).map_err(error);
    let conversion_source = || ProjectionStore::open_conversion_source(root).map_err(error);
    match action {
        Action::InspectConversionSource {} | Action::InspectRecovery {} => {
            inspection_result(ProjectionStore::inspect_recovery(root))
        }
        Action::RecoverDatabases { expected } => {
            inspection_result(recovery(&expected)?.recover_databases())
        }
        Action::ResumeInitialization { expected } => {
            inspection_result(recovery(&expected)?.resume_initialization())
        }
        Action::CancelSharedReservation { expected } => {
            recovery(&expected)?
                .cancel_shared_reservation()
                .map_err(error)?;
            Ok(json!({"reservationCancelled":true}))
        }
        Action::CurrentVersion {} => {
            let store = open()?;
            let version = store.current_version().map_err(error)?;
            Ok(json!({"version":version,"shared":store.is_shared()}))
        }
        Action::Availability { request } => {
            Ok(json!(open()?.availability(&request).map_err(error)?))
        }
        Action::Compare { request } => {
            let differences = open()?.compare_versions(&request).map_err(error)?;
            Ok(json!({"differences":differences}))
        }
        Action::ReadFile {
            version,
            path,
            max_bytes,
        } => read_file(&open()?, &version, &path, max_bytes),
        Action::PreviewRestore {
            expected_generation,
            version,
            paths,
        } => {
            let source = RestoreSource::Version { version, paths };
            let preview = open()?
                .preview_restore(expected_generation, &source)
                .map_err(error)?;
            Ok(json!({"preview":preview}))
        }
        Action::ApplyRestore { preview } => apply_restore(&open()?, &preview),
        Action::Preparations {} => {
            Ok(json!({"preparations":open()?.preparations().map_err(error)?}))
        }
        Action::ReleasePreparation { id } => release_preparation(&open()?, &id),
        Action::ReleaseGenerationRetention { generation } => {
            let released = open()?
                .release_generation_retention(generation)
                .map_err(error)?;
            Ok(json!({"generation":generation,"releasedClaims":released}))
        }
        Action::FamilyUsage {} => described(&family(&open()?)?),
        Action::SetFamilyQuota { bytes } => {
            let family = family(&open()?)?;
            family.set_quota(SharedQuota { bytes }).map_err(error)?;
            Ok(json!({"usage":family.usage().map_err(error)?}))
        }
        Action::EvictUnretained {} => {
            let family = family(&open()?)?;
            // The Store reconciles durable private claims before reclaiming.
            let reclaimed = family.evict_unretained().map_err(error)?;
            Ok(json!({"evictedObjects":reclaimed,"usage":family.usage().map_err(error)?}))
        }
        Action::CreateFamily { path, quota_bytes } => {
            create_family(&conversion_source()?, path, quota_bytes)
        }
        Action::ConvertIntoFamily {
            family_root,
            destination,
        } => convert(&conversion_source()?, &family_root, &destination),
        Action::ResumeConversion { destination } => {
            let (converted, receipt) = conversion_source()?
                .resume_conversion_into(&destination)
                .map_err(error)?;
            conversion_result(&converted, &destination, receipt)
        }
        // Binds the explicit family and destination itself: the original checkout
        // may have changed or become unavailable after the conversion failed.
        Action::AbandonConversion {
            family_root,
            destination,
        } => {
            let family = PartialStoreFamily::open(family_root).map_err(error)?;
            family.abandon_conversion(&destination).map_err(error)?;
            Ok(json!({"destination":destination,"abandoned":true,"filesRetained":true}))
        }
    }
}

fn read_file(
    store: &ProjectionStore,
    version: &ProjectionVersion,
    path: &RepoPath,
    max_bytes: u32,
) -> Result<Value, String> {
    if max_bytes == 0 || max_bytes > 1024 * 1024 {
        return Err("offline_preview_limit: maxBytes must be between 1 and 1048576".into());
    }
    let mut output = BoundedOutput {
        bytes: Vec::new(),
        limit: max_bytes as usize,
    };
    store
        .read_version_file(version, path, &mut output)
        .map_err(error)?;
    Ok(json!({"version":version,"path":path,"encoding":"base64",
        "bytes":output.bytes.len(),"content":STANDARD.encode(&output.bytes)}))
}

/// Recomputes the preview under exclusive access, checking current eligibility,
/// generation and checkout bytes before staging writes.
fn apply_restore(store: &ProjectionStore, preview: &RestorePreview) -> Result<Value, String> {
    if !matches!(preview.source, RestoreSource::Version { .. }) {
        return Err("offline_restore_requires_exact_version".into());
    }
    let receipt = store.apply_restore(preview).map_err(error)?;
    Ok(json!({"restoration":receipt}))
}

fn release_preparation(store: &ProjectionStore, id: &str) -> Result<Value, String> {
    if id.is_empty() || id.len() > 256 {
        return Err("invalid_preparation_id".into());
    }
    store.release_preparation(id).map_err(error)?;
    Ok(json!({"released":id}))
}

fn create_family(source: &ProjectionStore, path: PathBuf, bytes: u64) -> Result<Value, String> {
    let source = source.identity();
    let identity = PartialStoreIdentity {
        store_id: StoreId::parse(format!("store:{}", uuid::Uuid::new_v4())).map_err(error)?,
        space_id: source.space_id.clone(),
        origin: source.origin.clone(),
        principal_id: source.principal_id.clone(),
    };
    let family =
        PartialStoreFamily::create(path, identity, SharedQuota { bytes }).map_err(error)?;
    described(&family)
}

fn convert(
    source: &ProjectionStore,
    family_root: &Path,
    destination: &Path,
) -> Result<Value, String> {
    let family = PartialStoreFamily::open(family_root).map_err(error)?;
    let id = WorktreeId::parse(format!("worktree:{}", uuid::Uuid::new_v4())).map_err(error)?;
    let (converted, receipt) = source
        .convert_into_family(&family, destination, id)
        .map_err(error)?;
    conversion_result(&converted, destination, receipt)
}

fn described(family: &PartialStoreFamily) -> Result<Value, String> {
    let usage = family.usage().map_err(error)?;
    Ok(json!({"identity":family.identity(),"path":family.root(),"usage":usage}))
}

fn family(store: &ProjectionStore) -> Result<PartialStoreFamily, String> {
    store.shared_family().map_err(error)?.ok_or_else(|| {
        "shared_partial_store_required: convert a copy into a shared family first".into()
    })
}

fn conversion_result(
    store: &ProjectionStore,
    destination: &Path,
    receipt: layrs_store_local::projection::ConversionReceipt,
) -> Result<Value, String> {
    let (projection, selection) = store.state_with_selection().map_err(error)?;
    Ok(
        json!({"path":destination,"identity":store.identity(),"projection":projection,
        "selection":selection,"receipt":receipt}),
    )
}

fn error(value: impl std::fmt::Display) -> String {
    value.to_string()
}

fn inspection_result(
    inspection: layrs_store_local::projection::Result<ProjectionInspection>,
) -> Result<Value, String> {
    let inspection = inspection.map_err(error)?;
    Ok(json!({
        "identity":inspection.identity,
        "binding":inspection.binding,
        "shared":inspection.shared,
        "recovery":inspection.recovery,
        "conversion":{
            "allowed":inspection.conversion_eligible,
            "reason":inspection.conversion_blocker,
        },
    }))
}

struct BoundedOutput {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for BoundedOutput {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        if input.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other(
                "offline_preview_limit: file exceeds requested maximum",
            ));
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_limit_never_returns_a_truncated_success() {
        let mut out = BoundedOutput {
            bytes: Vec::new(),
            limit: 4,
        };
        out.write_all(&[0, 255]).unwrap();
        assert!(out.write_all(&[1, 2, 3]).is_err());
        assert_eq!(out.bytes, [0, 255]);
        out.write_all(&[1, 2]).unwrap();
        assert!(out.write_all(&[3]).is_err());
    }
    #[test]
    fn local_actions_reject_network_flags_and_unknown_parameters() {
        for action in [
            "inspectConversionSource",
            "inspectRecovery",
            "currentVersion",
            "preparations",
            "familyUsage",
            "evictUnretained",
        ] {
            assert!(serde_json::from_value::<ProjectionOfflineAction>(json!({
                "action": action
            }))
            .is_ok());
            assert!(serde_json::from_value::<ProjectionOfflineAction>(json!({
                "action": action, "hydrate": true
            }))
            .is_err());
        }
        let action: ProjectionOfflineAction = serde_json::from_value(json!({
            "action":"convertIntoFamily","familyRoot":"family","destination":"copy"
        }))
        .unwrap();
        assert!(matches!(
            action,
            ProjectionOfflineAction::ConvertIntoFamily { .. }
        ));
    }
}
