use super::{files::Directory, roots, types::*};
use crate::{
    backup,
    config::ServerConfig,
    retention::{self, AuditLimits},
};
use layrs_store_server::v3::FsCasMaintenance;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{collections::BTreeSet, path::Path};

pub async fn command(pool: &PgPool, config: &ServerConfig, args: &[String]) -> GcResult<Value> {
    match args.first().map(String::as_str) {
        Some("gc-plan") if args.len() == 2 => {
            create_plan(pool, config, Path::new(&args[1]), &SystemGcClock).await
        }
        Some("gc-apply" | "gc-resume" | "gc-restore" | "gc-purge") if args.len() == 3 => {
            let recovered = if args[0] == "gc-resume" {
                let root = Directory::root(&config.cas_root)?;
                active(&root)?
                    .filter(|value| value.plan_id == args[1])
                    .map(|value| value.action)
            } else {
                None
            };
            let action = match args[0].as_str() {
                "gc-restore" => "restore",
                "gc-purge" => "purge",
                "gc-resume" => recovered.as_deref().unwrap_or("quarantine"),
                _ => "quarantine",
            };
            execute(
                pool,
                config,
                &args[1],
                Path::new(&args[2]),
                action,
                &SystemGcClock,
            )
            .await
        }
        _ => {
            Err("GC usage: gc-plan BACKUP or gc-{apply,resume,restore,purge} PLAN_ID BACKUP".into())
        }
    }
}
/// The durable points of an action. A crash after any of them is recoverable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Started,
    Candidate(usize),
    Completed,
}
#[cfg(feature = "test-support")]
thread_local!(static STOP_AFTER: std::cell::Cell<Option<Boundary>> = const { std::cell::Cell::new(None) });
/// Fails the next action of this thread that reaches `boundary`, as a crash there would.
#[cfg(feature = "test-support")]
pub fn stop_after(boundary: Boundary) {
    STOP_AFTER.set(Some(boundary));
}
#[cfg(feature = "test-support")]
fn reached(boundary: Boundary) -> GcResult<()> {
    if STOP_AFTER.get() == Some(boundary) {
        STOP_AFTER.set(None);
        return Err("injected process-stop boundary".into());
    }
    Ok(())
}
#[cfg(not(feature = "test-support"))]
fn reached(_: Boundary) -> GcResult<()> {
    Ok(())
}
fn record(plan: &str, name: &str) -> String {
    format!(".layrs-retention/{plan}/{name}.json")
}
fn quarantine(plan: &str, index: usize) -> String {
    format!(".layrs-retention/{plan}/quarantine/{index:06}")
}
fn parse<T: DeserializeOwned + serde::Serialize>(bytes: &[u8]) -> GcResult<T> {
    let value: T = serde_json::from_slice(bytes)?;
    if serde_jcs::to_vec(&value)? != bytes {
        return Err("GC journal is not canonical".into());
    }
    Ok(value)
}
fn id_valid(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn active(root: &Directory) -> GcResult<Option<Active>> {
    root.read(ACTIVE, MAX_RECORD_BYTES)?
        .map(|v| parse(&v))
        .transpose()
}
fn validate_config(root: &Directory, config: &ServerConfig, plan: &GcPlan) -> GcResult<()> {
    if plan.schema_version != "layrs.gc-plan.v1"
        || plan.deployment_id != config.deployment_id
        || plan.store_id != config.store_id.as_str()
        || root.identity()? != (plan.root_device, plan.root_inode)
        || plan.retain_seconds < MIN_RETENTION_SECONDS
        || plan.candidates.len() > MAX_CANDIDATES
    {
        return Err("GC plan does not match this installation".into());
    }
    Ok(())
}
fn check_restore_marker(root: &Directory) -> GcResult<()> {
    if root
        .read(backup::RESTORE_MARKER, MAX_RECORD_BYTES)?
        .is_some()
    {
        return Err("GC refuses an unfinished restore".into());
    }
    Ok(())
}
fn object_id(path: &str) -> Option<String> {
    let pieces: Vec<_> = path.split('/').collect();
    if pieces.len() != 4
        || pieces[0] != "objects"
        || !matches!(
            pieces[1],
            "chunk"
                | "file_manifest"
                | "step"
                | "tree"
                | "conflict"
                | "repository_view"
                | "product"
                | "policy_set"
                | "evidence"
                | "authorization_snapshot"
                | "symlink"
                | "tombstone"
        )
        || !id_valid(pieces[3])
        || pieces[2] != &pieces[3][..2]
    {
        return None;
    }
    Some(format!("blake3:{}", pieces[3]))
}
pub async fn create_plan(
    pool: &PgPool,
    config: &ServerConfig,
    backup: &Path,
    clock: &dyn GcClock,
) -> GcResult<Value> {
    let _fence = FsCasMaintenance::try_acquire(&config.cas_root)?;
    let root = Directory::root(&config.cas_root)?;
    check_restore_marker(&root)?;
    if active(&root)?.is_some() {
        return Err("resume the active GC before planning".into());
    }
    let report = retention::audit(pool, config, AuditLimits::default()).await?;
    if !report.missing_files.is_empty() || !report.size_mismatches.is_empty() {
        return Err("GC refuses inconsistent catalogue/files".into());
    }
    let roots = roots::read(pool, config, backup, &root).await?;
    let now = clock.now()?;
    let mut candidates = Vec::new();
    let mut bytes = 0u64;
    for finding in report.files_to_examine {
        let Some(id) = object_id(&finding.relative_path) else {
            continue;
        };
        if roots.retained.contains(&id) {
            continue;
        }
        let Some((identity, raw_sha256)) = root.fingerprint(&finding.relative_path)? else {
            return Err("GC file disappeared".into());
        };
        let modified =
            u64::try_from(identity.modified_seconds).map_err(|_| "GC timestamp before epoch")?;
        if now.saturating_sub(modified) < MIN_RETENTION_SECONDS || modified > now {
            continue;
        }
        bytes = bytes
            .checked_add(identity.bytes)
            .ok_or("GC byte overflow")?;
        if bytes > MAX_TOTAL_BYTES || candidates.len() >= MAX_CANDIDATES {
            return Err("GC candidate bound exceeded".into());
        }
        candidates.push(Candidate {
            path: finding.relative_path,
            object_id: id,
            identity,
            raw_sha256,
        });
    }
    candidates.sort_by(|a, b| a.path.cmp(&b.path));
    let (root_device, root_inode) = root.identity()?;
    let plan = GcPlan {
        schema_version: "layrs.gc-plan.v1".into(),
        deployment_id: config.deployment_id.clone(),
        store_id: config.store_id.as_str().into(),
        root_device,
        root_inode,
        created_at: now,
        retain_seconds: MIN_RETENTION_SECONDS,
        backup_manifest_sha256: roots.backup_digest,
        roots_sha256: roots.digest,
        catalogued_retained: roots.catalog.len(),
        reserved_retained: roots.reservations,
        candidates,
    };
    let document = serde_jcs::to_vec(&plan)?;
    let id = roots::digest(&document);
    root.write_new(&record(&id, "plan"), &document)?;
    roots.transaction.commit().await?;
    Ok(
        json!({"schemaVersion":"layrs.gc-plan-result.v1","planId":id,"candidateFiles":plan.candidates.len(),"candidateBytes":bytes,"cataloguedRetained":plan.catalogued_retained,"reservedRetained":plan.reserved_retained,"mutation":"plan-only","retainSeconds":MIN_RETENTION_SECONDS}),
    )
}

/// One action on a stored plan, with the maintenance fence held.
struct Action<'a> {
    root: Directory,
    id: &'a str,
    name: &'a str,
    plan: GcPlan,
    journal: Active,
    resumed: bool,
}

impl<'a> Action<'a> {
    fn open(config: &ServerConfig, id: &'a str, name: &'a str) -> GcResult<Self> {
        let root = Directory::root(&config.cas_root)?;
        check_restore_marker(&root)?;
        let bytes = root
            .read(&record(id, "plan"), MAX_RECORD_BYTES)?
            .ok_or("GC plan missing")?;
        if roots::digest(&bytes) != id {
            return Err("GC plan digest mismatch".into());
        }
        let plan: GcPlan = parse(&bytes)?;
        validate_config(&root, config, &plan)?;
        let journal = Active {
            plan_id: id.into(),
            action: name.into(),
        };
        let previous = active(&root)?;
        if previous.as_ref().is_some_and(|value| value != &journal) {
            return Err("another GC action requires recovery".into());
        }
        for terminal in ["restore", "purge"] {
            if name != terminal
                && root
                    .read(&record(id, terminal), MAX_RECORD_BYTES)?
                    .is_some()
            {
                return Err("GC plan is already terminal".into());
            }
        }
        Ok(Self {
            root,
            id,
            name,
            plan,
            journal,
            resumed: previous.is_some(),
        })
    }

    fn completion(&self, action: &str, now: u64) -> GcResult<Option<Completion>> {
        let Some(bytes) = self.root.read(&record(self.id, action), MAX_RECORD_BYTES)? else {
            return Ok(None);
        };
        let value: Completion = parse(&bytes)?;
        if value.plan_id != self.id
            || value.action != action
            || value.completed_at < self.plan.created_at
            || value.completed_at > now
            || value.affected.checked_add(value.retained) != Some(self.plan.candidates.len())
            || (action != "purge" && value.retained != 0)
        {
            return Err("GC completion journal is inconsistent".into());
        }
        Ok(Some(value))
    }

    fn check_quarantine_delay(&self, now: u64) -> GcResult<()> {
        let quarantined = self
            .completion("quarantine", now)?
            .ok_or("GC quarantine not completed")?;
        if now - quarantined.completed_at < self.plan.retain_seconds {
            return Err("GC quarantine retention delay not elapsed".into());
        }
        Ok(())
    }

    /// Checks every candidate before the first one moves, and counts those a
    /// purge must keep.
    fn check_candidates(&self, protected: &BTreeSet<String>) -> GcResult<usize> {
        let candidates = &self.plan.candidates;
        if candidates.windows(2).any(|p| p[0].path >= p[1].path) {
            return Err("GC candidates are not strictly ordered".into());
        }
        // An absent quarantine folder would make the reads below fail.
        self.root
            .child(".layrs-retention", true)?
            .child(self.id, true)?
            .child("quarantine", true)?;
        let mut total = 0u64;
        let mut kept = 0;
        for (index, candidate) in candidates.iter().enumerate() {
            if object_id(&candidate.path).as_deref() != Some(candidate.object_id.as_str()) {
                return Err("GC candidate path differs from ID".into());
            }
            total = total
                .checked_add(candidate.identity.bytes)
                .ok_or("GC byte overflow")?;
            if total > MAX_TOTAL_BYTES {
                return Err("GC byte bound exceeded".into());
            }
            let modified = u64::try_from(candidate.identity.modified_seconds)
                .map_err(|_| "GC candidate timestamp invalid")?;
            if modified > self.plan.created_at
                || self.plan.created_at - modified < self.plan.retain_seconds
            {
                return Err("GC candidate retention age invalid".into());
            }
            if !protected.contains(&candidate.object_id) {
                self.check_movable(index, candidate)?;
            } else if self.name == "purge" {
                self.check_protected(index, candidate)?;
                kept += 1;
            } else {
                return Err("GC candidate acquired an authority/reservation".into());
            }
        }
        Ok(kept)
    }

    fn check_protected(&self, index: usize, candidate: &Candidate) -> GcResult<()> {
        let stored = self.root.fingerprint(&quarantine(self.id, index))?;
        let source = self.root.fingerprint(&candidate.path)?;
        if stored.as_ref().is_some_and(|value| !candidate.is(value)) {
            return Err("GC protected quarantine changed".into());
        }
        if source.as_ref().is_some_and(|(identity, raw_sha256)| {
            identity.bytes != candidate.identity.bytes || *raw_sha256 != candidate.raw_sha256
        }) {
            return Err("GC protected source collision; both copies retained".into());
        }
        if source.is_none() && stored.is_none() {
            return Err("GC protected candidate missing".into());
        }
        Ok(())
    }

    fn check_movable(&self, index: usize, candidate: &Candidate) -> GcResult<()> {
        let source = self.root.fingerprint(&candidate.path)?;
        let stored = self.root.fingerprint(&quarantine(self.id, index))?;
        match (source, stored) {
            (Some(value), None) if self.name != "purge" => {
                if !candidate.is(&value) {
                    return Err("GC source changed".into());
                }
            }
            (None, Some(value)) => {
                if !candidate.is(&value) {
                    return Err("GC quarantine changed".into());
                }
            }
            (None, None) if self.name == "purge" && self.resumed => (),
            _ => return Err("GC candidate missing, duplicated or inconsistent".into()),
        }
        Ok(())
    }

    /// Moves or removes the candidates. One already done by an interrupted run is skipped.
    fn apply(&self, protected: &BTreeSet<String>) -> GcResult<usize> {
        let present = |path: &str| Ok::<_, GcError>(self.root.fingerprint(path)?.is_some());
        let mut affected = 0;
        for (index, candidate) in self.plan.candidates.iter().enumerate() {
            let live = candidate.path.as_str();
            let held = quarantine(self.id, index);
            let keep = self.name == "purge" && protected.contains(&candidate.object_id);
            match self.name {
                "quarantine" if present(live)? => self.root.move_checked(live, &held, candidate)?,
                "restore" if present(&held)? => self.root.move_checked(&held, live, candidate)?,
                // A reservation acquired since quarantine must not strand its only
                // bytes outside the active CAS. Never overwrite an existing object.
                "purge" if keep => {
                    if !present(live)? && present(&held)? {
                        self.root.move_checked(&held, live, candidate)?
                    }
                }
                "purge" if present(&held)? => self.root.unlink_checked(&held, candidate)?,
                _ => (),
            }
            affected += usize::from(!keep);
            reached(Boundary::Candidate(index))?;
        }
        Ok(affected)
    }
}

pub async fn execute(
    pool: &PgPool,
    config: &ServerConfig,
    id: &str,
    backup: &Path,
    action: &str,
    clock: &dyn GcClock,
) -> GcResult<Value> {
    if !id_valid(id) || !matches!(action, "quarantine" | "restore" | "purge") {
        return Err("invalid GC action/plan ID".into());
    }
    let _fence = FsCasMaintenance::try_acquire(&config.cas_root)?;
    let run = Action::open(config, id, action)?;
    let journal = serde_jcs::to_vec(&run.journal)?;
    if let Some(done) = run.completion(action, clock.now()?)? {
        if run.resumed {
            run.root.remove_record(ACTIVE, &journal)?
        }
        return Ok(
            json!({"schemaVersion":"layrs.gc-result.v1","planId":id,"action":action,"replayed":true,"affected":done.affected,"retained":done.retained}),
        );
    }
    let roots = roots::read(pool, config, backup, &run.root).await?;
    if action != "purge"
        && (roots.digest != run.plan.roots_sha256
            || roots.backup_digest != run.plan.backup_manifest_sha256)
    {
        return Err("GC roots or backup changed; plan refused".into());
    }
    let now = clock.now()?;
    if now < run.plan.created_at {
        return Err("GC clock moved backwards".into());
    }
    if action == "purge" {
        run.check_quarantine_delay(now)?;
    }
    let retained = run.check_candidates(&roots.retained)?;
    if !run.resumed {
        run.root.write_new(ACTIVE, &journal)?
    }
    reached(Boundary::Started)?;
    let affected = run.apply(&roots.retained)?;
    let completion = Completion {
        plan_id: id.into(),
        action: action.into(),
        completed_at: now,
        affected,
        retained,
    };
    run.root
        .write_new(&record(id, action), &serde_jcs::to_vec(&completion)?)?;
    reached(Boundary::Completed)?;
    run.root.remove_record(ACTIVE, &journal)?;
    roots.transaction.commit().await?;
    Ok(
        json!({"schemaVersion":"layrs.gc-result.v1","planId":id,"action":action,"replayed":false,"affected":affected,"retained":retained,"cataloguedRetained":roots.catalog.len()}),
    )
}
