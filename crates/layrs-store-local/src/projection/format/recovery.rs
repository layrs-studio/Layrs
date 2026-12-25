//! Nonmutating discovery and explicit, typed SQLite rollback recovery.
use super::*;
use rusqlite::OptionalExtension;
mod handle;
pub use handle::{ProjectionRecovery, RecoveryBinding};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProjectionRecoveryReason {
    FamilyRollback,
    WorktreeRollback,
    Initializing,
    Conversion,
    FilesystemOperation,
    Publication,
    Reservation,
}

/// Evidence for routing to PARTIAL recovery, not a capability to read or mutate
/// content. Rollback reasons mean SQL identity/schema validation is still pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectionInspection {
    pub binding: RecoveryBinding,
    pub identity: ProjectionIdentity,
    pub shared: bool,
    pub recovery: Vec<ProjectionRecoveryReason>,
    pub conversion_eligible: bool,
    pub conversion_blocker: Option<String>,
}

impl ProjectionStore {
    pub fn inspect_recovery(root: impl AsRef<Path>) -> Result<ProjectionInspection> {
        inspect(root.as_ref(), false, None)
    }
    pub fn open_bound_recovery(
        root: impl AsRef<Path>,
        expected: &RecoveryBinding,
    ) -> Result<ProjectionRecovery> {
        ProjectionRecovery::open(root.as_ref(), expected)
    }
}

/// The checkout at `root`, pinned as the caller named it. Relative spelling and
/// Windows case aliases are accepted only for the exact root of its marker.
fn located(root: &Path) -> Result<(PinnedDirectory, ProjectionStore)> {
    let root = std::path::absolute(root)?;
    let caller = PinnedDirectory::open(&root)?;
    let marker = read_marker(&root)?;
    if caller.identity_token() != marker.checkout_identity {
        return Err(invalid("projection checkout identity changed"));
    }
    let root = PathBuf::from(&marker.checkout_root);
    Ok((caller, ProjectionStore { root, marker }))
}

fn inspect(
    root: &Path,
    recover: bool,
    expected: Option<&RecoveryBinding>,
) -> Result<ProjectionInspection> {
    let (caller, store) = located(root)?;
    // All filesystem boundaries, including both database inodes, precede any
    // SQLite query and therefore any classification of its typed error.
    let held = Held::open(
        &store,
        if recover {
            SessionMode::Exclusive
        } else {
            SessionMode::Shared
        },
    )?;
    let binding = match expected {
        Some(expected) => expected.require(&held)?.clone(),
        None => RecoveryBinding::of(&held)?,
    };
    let verify = || -> Result<()> {
        caller.verify_path_identity()?;
        held.verify()
    };
    if recover && held.family.is_some() {
        // Validate the complete private database on a strictly read-only
        // connection, while the bound owner/lifecycle locks and both filesystem
        // pins are held. A hot journal hides the schema version and staged
        // content, privately and in the family catalog, so both refuse before
        // any writable fallback. Only a checkout alone has an explicit
        // rollback path.
        database::validate(&held.connect(false)?, &store.marker)?;
        verify()?;
    }
    let mut reasons = Vec::new();
    match held.is_ready() {
        Ok(true) => {}
        Ok(false) => reasons.push(ProjectionRecoveryReason::Initializing),
        Err(e) if !recover && database::readonly_rollback(&e) => {
            verify()?;
            reasons.push(ProjectionRecoveryReason::FamilyRollback);
            return Ok(result(&store, binding, reasons));
        }
        Err(e) => return Err(e),
    }
    let c = match read_owner(&held, &store.marker, recover && held.family.is_none()) {
        Err(e) if !recover && database::readonly_rollback(&e) => {
            verify()?;
            reasons.push(ProjectionRecoveryReason::WorktreeRollback);
            return Ok(result(&store, binding, reasons));
        }
        other => other?,
    };
    verify()?;
    if conversion_pending(&c, &store, &reasons)? {
        reasons.push(ProjectionRecoveryReason::Conversion);
    }
    validate_platform(&database::current(&c)?.snapshot)?;
    let filesystem: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM projection_install) OR EXISTS(SELECT 1 FROM projection_refresh_pending) OR EXISTS(SELECT 1 FROM projection_namespace_pending) OR EXISTS(SELECT 1 FROM projection_restore_pending) OR EXISTS(SELECT 1 FROM projection_rebase_pending)", [], |r| r.get(0))?;
    let publication: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_publication_pending)",
        [],
        |r| r.get(0),
    )?;
    if filesystem {
        reasons.push(ProjectionRecoveryReason::FilesystemOperation);
    }
    if publication {
        reasons.push(ProjectionRecoveryReason::Publication);
    }
    if store.marker.shared.is_some() && !filesystem && !publication && reservation_pending(&c)? {
        reasons.push(ProjectionRecoveryReason::Reservation);
    }
    verify()?;
    Ok(result(&store, binding, reasons))
}

/// Reads the private database; `rollback` first recovers a hot journal.
fn read_owner(held: &Held, marker: &Marker, rollback: bool) -> Result<rusqlite::Connection> {
    if rollback {
        return database::read_owner_with_recovery(&held.database_path(), marker, &held.database);
    }
    let c = held.connect(false)?;
    database::validate(&c, marker)?;
    Ok(c)
}

/// Whether a conversion made this checkout and is not finished. Before its
/// source is copied, the member may hold nothing else.
fn conversion_pending(
    c: &rusqlite::Connection,
    store: &ProjectionStore,
    reasons: &[ProjectionRecoveryReason],
) -> Result<bool> {
    if store.marker.import_digest.is_none() {
        return Ok(false);
    }
    let imported: bool =
        c.query_row("SELECT EXISTS(SELECT 1 FROM projection_imports)", [], |r| {
            r.get(0)
        })?;
    let ready: Option<bool> = c
        .query_row(
            "SELECT ready FROM projection_conversion WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if imported {
        conversion::provenance(c, store)?;
        let ready = ready.ok_or_else(|| invalid("conversion receipt missing"))?;
        return Ok(!ready);
    }
    if ready.is_some() || !reasons.contains(&ProjectionRecoveryReason::Initializing)
        || database::current(c)?.generation != 0
        || c.query_row("SELECT EXISTS(SELECT 1 FROM projection_captures) OR EXISTS(SELECT 1 FROM projection_claims) OR EXISTS(SELECT 1 FROM projection_preparations) OR EXISTS(SELECT 1 FROM projection_budgets) OR EXISTS(SELECT 1 FROM projection_prejournal)", [], |r| r.get::<_, bool>(0))?
    {
        return Err(invalid("unverified conversion bootstrap; retain data and restore backup"));
    }
    Ok(true)
}

/// Discovery only: an outstanding reservation or prejournal is not permission
/// to cancel. An accepted journal keeps its own recovery reason and authority.
fn reservation_pending(c: &rusqlite::Connection) -> rusqlite::Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_budgets) OR EXISTS(SELECT 1 FROM projection_prejournal)",
        [], |r| r.get(0),
    )
}

fn result(
    store: &ProjectionStore,
    binding: RecoveryBinding,
    recovery: Vec<ProjectionRecoveryReason>,
) -> ProjectionInspection {
    let shared = store.marker.shared.is_some();
    let conversion_blocker = if recovery.iter().any(|r| {
        matches!(
            r,
            ProjectionRecoveryReason::FamilyRollback | ProjectionRecoveryReason::WorktreeRollback
        )
    }) {
        Some("database_recovery_required")
    } else if recovery.contains(&ProjectionRecoveryReason::FilesystemOperation) {
        Some("pending_filesystem_operation")
    } else if recovery.contains(&ProjectionRecoveryReason::Publication) {
        Some("pending_publication")
    } else if recovery.contains(&ProjectionRecoveryReason::Reservation) {
        Some("pending_reservation")
    } else if recovery.contains(&ProjectionRecoveryReason::Conversion) {
        Some("conversion_pending")
    } else if recovery.contains(&ProjectionRecoveryReason::Initializing) {
        Some("initializing")
    } else if shared {
        Some("already_shared")
    } else {
        None
    };
    ProjectionInspection {
        binding,
        identity: store.identity().clone(),
        shared,
        conversion_eligible: conversion_blocker.is_none(),
        conversion_blocker: conversion_blocker.map(str::to_owned),
        recovery,
    }
}
