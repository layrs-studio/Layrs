//! Read-only integrity inspection of a complete Store: its files and rows, then
//! every record of its packs, read once and one at a time. What is kept of a
//! record is its number, its state and the records it names (`records.rs`), so
//! the memory depends on how many records there are, never on what they hold.

use super::cas::{CasError, NativeCas, RegisteredCatalog};
use super::format::{
    MAX_FORMAT_BYTES, NativeStoreError, NativeStoreInspection, inspect, open_audit,
};
use super::layout::{NativeStoreAudit, NativeStoreLayout};
use super::sqlite;
use layrs_core::scm::canonical_json;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::layout::open_read_no_follow;

mod ancestry;
mod history;
mod integrity;
mod reachability;
mod records;
mod references;
mod rows;
mod scan;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FsckFindingCode {
    FormatInvalid,
    StoreIdMismatch,
    SchemaMetadataMismatch,
    SchemaFingerprintMismatch,
    SqliteIntegrityFailure,
    ForeignKeyViolation,
    CasCorruption,
    /// Stored bytes could not be read, sound or not: the disk or the system
    /// refused.
    CasUnreadable,
    /// A registered pack's keys row is missing, unbound, or differs from
    /// what its index gives: a wrong row would turn a lost pack into a false
    /// "absent".
    CasPackKeysMismatch,
    ManifestReconstructionFailure,
    TreeClosureBroken,
    StepParentMissing,
    OperationParentMissing,
    OperationCycle,
    OperationHistoryInvalid,
    AdmissionClosureBroken,
    ViewHeadsNotAntichain,
    CrossSpaceReference,
    CurrentReferenceInvalid,
    ProjectionDivergence,
    GcRootInvalid,
    UncheckpointedWal,
    WorkBudgetExceeded,
}

impl FsckFindingCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FormatInvalid => "format_invalid",
            Self::StoreIdMismatch => "store_id_mismatch",
            Self::SchemaMetadataMismatch => "schema_metadata_mismatch",
            Self::SchemaFingerprintMismatch => "schema_fingerprint_mismatch",
            Self::SqliteIntegrityFailure => "sqlite_integrity_failure",
            Self::ForeignKeyViolation => "foreign_key_violation",
            Self::CasCorruption => "cas_corruption",
            Self::CasUnreadable => "cas_unreadable",
            Self::CasPackKeysMismatch => "cas_pack_keys_mismatch",
            Self::ManifestReconstructionFailure => "manifest_reconstruction_failure",
            Self::TreeClosureBroken => "tree_closure_broken",
            Self::StepParentMissing => "step_parent_missing",
            Self::OperationParentMissing => "operation_parent_missing",
            Self::OperationCycle => "operation_cycle",
            Self::OperationHistoryInvalid => "operation_history_invalid",
            Self::AdmissionClosureBroken => "admission_closure_broken",
            Self::ViewHeadsNotAntichain => "view_heads_not_antichain",
            Self::CrossSpaceReference => "cross_space_reference",
            Self::CurrentReferenceInvalid => "current_reference_invalid",
            Self::ProjectionDivergence => "projection_divergence",
            Self::GcRootInvalid => "gc_root_invalid",
            Self::UncheckpointedWal => "uncheckpointed_wal",
            Self::WorkBudgetExceeded => "work_budget_exceeded",
        }
    }

    /// `damage`, unless `error` says nothing of the stored bytes.
    fn of(error: &CasError, damage: Self) -> Self {
        match error {
            CasError::Io { .. } => Self::CasUnreadable,
            _ => damage,
        }
    }

    /// Whether what it tells left something unchecked.
    fn is_incomplete(self) -> bool {
        matches!(
            self,
            Self::CasUnreadable | Self::UncheckpointedWal | Self::WorkBudgetExceeded
        )
    }
}

/// One defect. Every finding is an error: nothing is reported that a sound
/// Store may hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsckFinding {
    pub code: FsckFindingCode,
    pub path: Option<PathBuf>,
    pub object_id: Option<String>,
    pub entity_id: Option<String>,
    pub message: String,
}

impl FsckFinding {
    fn new(code: FsckFindingCode, message: impl Into<String>) -> Self {
        Self {
            code,
            path: None,
            object_id: None,
            entity_id: None,
            message: message.into(),
        }
    }

    fn at(self, path: impl Into<PathBuf>) -> Self {
        Self {
            path: Some(path.into()),
            ..self
        }
    }

    fn object(self, id: impl Into<String>) -> Self {
        Self {
            object_id: Some(id.into()),
            ..self
        }
    }

    fn entity(self, id: impl Into<String>) -> Self {
        Self {
            entity_id: Some(id.into()),
            ..self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FsckOptions {
    pub max_findings: usize,
}

impl Default for FsckOptions {
    fn default() -> Self {
        Self { max_findings: 1024 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionAction {
    pub table: String,
    pub entity_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectionRebuildPlan {
    pub actions: Vec<ProjectionAction>,
}

/// What the Store's history and rows still name, as a garbage collection would
/// find it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReachability {
    pub roots: u64,
    pub reachable_objects: u64,
    pub unreachable_count: u64,
    /// The first unreachable ones, at most as many as findings.
    pub unreachable_objects: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsckReport {
    pub findings: Vec<FsckFinding>,
    pub checked_objects: u64,
    pub checked_rows: u64,
    /// The findings past `max_findings`.
    pub truncated_count: u64,
    /// Whether something could not be checked; a finding says what.
    pub incomplete: bool,
    pub projection_rebuild_plan: ProjectionRebuildPlan,
    pub gc_reachability: GcReachability,
}

impl FsckReport {
    pub fn is_clean(&self) -> bool {
        self.findings.is_empty()
    }

    /// Whether there is, or may be, more to report.
    pub fn is_truncated(&self) -> bool {
        self.incomplete || self.truncated_count != 0
    }

    /// Adds `finding`, or counts it once there are `max_findings`.
    fn push(&mut self, max_findings: usize, finding: FsckFinding) {
        self.incomplete |= finding.code.is_incomplete();
        if self.findings.len() < max_findings {
            self.findings.push(finding);
        } else {
            self.truncated_count = self.truncated_count.saturating_add(1);
        }
    }

    /// The report of a Store that cannot be inspected.
    fn only(max_findings: usize, finding: FsckFinding) -> Self {
        let mut report = Self {
            incomplete: true,
            ..Self::default()
        };
        report.push(max_findings, finding);
        report
    }
}

#[derive(Debug)]
pub enum FsckError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Native(String),
}

impl fmt::Display for FsckError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "native fsck I/O failed: {error}"),
            Self::Sqlite(error) => write!(formatter, "native fsck SQLite failed: {error}"),
            Self::Native(message) => write!(formatter, "native fsck failed: {message}"),
        }
    }
}

impl Error for FsckError {}

impl From<std::io::Error> for FsckError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<rusqlite::Error> for FsckError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

/// Inspects the Store `audit` holds.
pub fn fsck(audit: &NativeStoreAudit, options: FsckOptions) -> Result<FsckReport, FsckError> {
    let connection = match audit.try_connection() {
        Ok(connection) => connection,
        Err(super::ScmSchemaError::UncheckpointedWal(path)) => {
            return Ok(uncheckpointed_wal(path, options.max_findings));
        }
        Err(error) => return Err(FsckError::Native(error.to_string())),
    };
    let mut context = Context {
        audit,
        connection: &connection,
        max_findings: options.max_findings,
        report: FsckReport::default(),
    };
    match context.check() {
        Ok(()) | Err(Halt::Stopped) => Ok(context.report),
        Err(Halt::Failed(error)) => Err(error),
    }
}

/// Inspects the Store at `root`; one of another format, or none, gives a report
/// that says so and is left as it is.
pub fn fsck_existing(
    root: impl AsRef<Path>,
    options: FsckOptions,
) -> Result<FsckReport, FsckError> {
    let root = root.as_ref();
    let max_findings = options.max_findings;
    if let Some(path) = oversized_format(root)? {
        return Ok(FsckReport::only(
            max_findings,
            FsckFinding::new(
                FsckFindingCode::WorkBudgetExceeded,
                "FORMAT is too large to be read",
            )
            .at(path),
        ));
    }
    match inspect(root).map_err(|error| FsckError::Native(error.to_string()))? {
        NativeStoreInspection::NativeReady { .. } => match open_audit(root) {
            Ok(audit) => fsck(&audit, options),
            Err(NativeStoreError::Schema(super::ScmSchemaError::UncheckpointedWal(path))) => {
                Ok(uncheckpointed_wal(path, max_findings))
            }
            Err(error) => Err(FsckError::Native(error.to_string())),
        },
        inspection => Ok(FsckReport::only(
            max_findings,
            FsckFinding::new(FsckFindingCode::FormatInvalid, inspection.refusal())
                .at(inspection.layout().root()),
        )),
    }
}

/// The FORMAT marker of `root` when it is larger than one is: known without
/// following a link, before anything reads it.
fn oversized_format(root: &Path) -> Result<Option<PathBuf>, FsckError> {
    let Ok(layout) = NativeStoreLayout::new(root) else {
        return Ok(None);
    };
    let Ok(file) = open_read_no_follow(layout.format_path()) else {
        return Ok(None);
    };
    let oversized = file.metadata()?.len() > MAX_FORMAT_BYTES;
    Ok(oversized.then(|| layout.format_path().to_path_buf()))
}

/// The check only reads: what a killed command, or one still at work, has in
/// the write-ahead log is folded in by the next command, not by it.
fn uncheckpointed_wal(path: PathBuf, max_findings: usize) -> FsckReport {
    FsckReport::only(
        max_findings,
        FsckFinding::new(
            FsckFindingCode::UncheckpointedWal,
            "nothing was checked: a stopped or running command left changes in the \
             write-ahead log. Run another command, such as `layrs status`, then check again",
        )
        .at(path),
    )
}

/// Why an inspection ends before its last check.
enum Halt {
    /// A bound was reached: the report says which.
    Stopped,
    Failed(FsckError),
}

impl From<FsckError> for Halt {
    fn from(error: FsckError) -> Self {
        Self::Failed(error)
    }
}

impl From<rusqlite::Error> for Halt {
    fn from(error: rusqlite::Error) -> Self {
        Self::Failed(error.into())
    }
}

impl From<std::io::Error> for Halt {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.into())
    }
}

type Checked<T = ()> = Result<T, Halt>;

/// One inspection: the Store, and the report so far.
struct Context<'a> {
    audit: &'a NativeStoreAudit,
    connection: &'a Connection,
    max_findings: usize,
    report: FsckReport,
}

impl Context<'_> {
    fn check(&mut self) -> Checked {
        self.check_format()?;
        self.check_schema();
        if !self.has_required_tables() {
            self.report.incomplete = true;
            return Ok(());
        }
        self.check_sqlite_integrity();
        self.check_foreign_keys();
        self.check_entities()?;
        self.check_receipts()?;
        self.check_row_links()?;
        match self.open_catalog() {
            Some((cas, catalog)) => scan::RecordCheck::new(self, cas, catalog).check(),
            None => Ok(()),
        }
    }

    /// The registered packs, from the metadata on disk now, never the process
    /// cache.
    fn open_catalog(&mut self) -> Option<(NativeCas, Arc<RegisteredCatalog>)> {
        let opened = NativeCas::open_audit(self.audit).and_then(|cas| {
            let catalog = Arc::clone(cas.catalog()?);
            Ok((cas, catalog))
        });
        opened
            .map_err(|error| {
                let objects = self.audit.layout().objects_dir().to_path_buf();
                self.report.incomplete = true;
                self.finding(
                    FsckFinding::new(
                        FsckFindingCode::of(&error, FsckFindingCode::CasCorruption),
                        format!("the registered packs cannot be read: {error}"),
                    )
                    .at(objects),
                );
            })
            .ok()
    }

    fn finding(&mut self, finding: FsckFinding) {
        self.report.push(self.max_findings, finding);
    }

    /// Ends the inspection because `message`. The report keeps room for that
    /// finding, which explains why the rest is missing.
    fn stop(&mut self, message: impl Into<String>) -> Halt {
        if self.report.findings.len() >= self.max_findings && self.report.findings.pop().is_some() {
            self.report.truncated_count = self.report.truncated_count.saturating_add(1);
        }
        self.finding(FsckFinding::new(
            FsckFindingCode::WorkBudgetExceeded,
            message,
        ));
        Halt::Stopped
    }
}
