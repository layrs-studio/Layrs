//! Exact local versions and explicit preparation; no transport or inferred grants.
use super::*;
use layrs_core::{
    projection::{
        AvailabilityBlocker as Block, AvailabilityRequest, EntryState, OfflineOperation as Op,
        ProjectionAvailability, ProjectionEntry, ProjectionSelection, ProjectionVersion,
        VersionPathAvailability,
    },
    scm::{FileId, FileManifest, RepoPath, TreeEntryTarget, canonical_json},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::BTreeMap,
    io::{Seek, SeekFrom, Write},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OfflinePreparation {
    pub id: String,
    pub request: AvailabilityRequest,
    pub status: String,
}
const MAX_ACTIVE_PREPARATIONS: u64 = 1024;
const RETAINED_RELEASED_PREPARATIONS: u64 = 64;
const UNKNOWN_PREPARATION: &str = "preparation unknown or released history expired";

fn preparation_record(c: &Connection, id: &str) -> Result<Option<(OfflinePreparation, String)>> {
    if id.is_empty() || id.len() > 256 {
        return Err(invalid("invalid preparation identifier"));
    }
    let row: Option<(Vec<u8>, String, String)> = c.query_row(
        "SELECT payload,status,reservation FROM projection_preparations WHERE id=?1 AND length(payload)<=16777216",
        [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    row.map(|(payload, status, reservation)| {
        let p: OfflinePreparation = serde_json::from_slice(&payload).map_err(invalid)?;
        if p.id != id || p.status != status || canonical_json(&p).map_err(invalid)? != payload {
            return Err(invalid("preparation identity mismatch"));
        }
        p.request.validate()?;
        Ok((p, reservation))
    })
    .transpose()
}

fn prune_released(c: &Connection, held: &format::Held) -> Result<()> {
    // Cleanup precedes deletion: a crash keeps the exact reservation owner
    // available for retry, rather than turning it into an untracked attempt.
    let mut q = c.prepare("SELECT id FROM projection_preparations WHERE status='released' ORDER BY rowid DESC LIMIT -1 OFFSET ?1")?;
    let ids = q
        .query_map([RETAINED_RELEASED_PREPARATIONS], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(q);
    let (lease, owner) = (held.lease()?, &held.store.identity().worktree_id);
    for id in ids {
        let (p, reservation) = preparation_record(c, &id)?
            .ok_or_else(|| invalid("released preparation disappeared"))?;
        if p.status != "released" || c.query_row(
            "SELECT EXISTS(SELECT 1 FROM projection_claims WHERE kind='preparation' AND owner=?1)",
            [&id], |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid("released preparation still has accepted claims"));
        }
        lease.cancel_installations(&reservation, owner)?;
        lease.release_reservation(&reservation, owner)?;
        c.execute(
            "DELETE FROM projection_preparations WHERE id=?1 AND status='released'",
            [&id],
        )?;
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparationPoint {
    IntentDurable,
    ContentVerified,
    ProtectionDurable,
    ReadyDurable,
}
pub trait PreparationFaults {
    fn check(&self, point: PreparationPoint) -> io::Result<()>;
}
pub struct NoPreparationFaults;
impl PreparationFaults for NoPreparationFaults {
    fn check(&self, _: PreparationPoint) -> io::Result<()> {
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VersionDifference {
    pub path: RepoPath,
    pub before: Option<FileId>,
    pub after: Option<FileId>,
    pub before_executable: bool,
    pub after_executable: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct VersionState {
    pub snapshot: ProjectionSnapshot,
    pub selection: ProjectionSelection,
}

struct ChargedSpool<'a> {
    spool: &'a mut std::fs::File,
    lease: &'a shared::Lease,
    reservation: &'a str,
    owner: &'a WorktreeId,
    file_id: &'a FileId,
    bytes: u64,
}
impl Write for ChargedSpool<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self
            .bytes
            .checked_add(bytes.len() as u64)
            .filter(|v| *v <= MAX_CAPTURE_FILE_BYTES)
            .ok_or_else(|| io::Error::other("preparation file exceeds 1GiB"))?;
        let file = CapturedFile {
            file_id: self.file_id.clone(),
            bytes: end,
            executable: false,
        };
        // Both the anonymous spool and its eventual shared staging copy coexist.
        // Persist their charge before either receives the corresponding bytes.
        let need = retention::budget_for(&[file], end).map_err(io::Error::other)?;
        self.lease
            .ensure_reservation_capacity(self.reservation, self.owner, need)
            .map_err(io::Error::other)?;
        if fs2::available_space(std::env::temp_dir())?
            < self.lease.usage().map_err(io::Error::other)?.reserved_bytes
        {
            return Err(io::Error::other(
                "partial_store_quota: insufficient temporary spool volume capacity",
            ));
        }
        let written = self.spool.write(bytes)?;
        self.bytes += written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.spool.flush()
    }
}

type WriteFile<'a> =
    dyn FnMut(&ProjectionVersion, &RepoPath, &mut dyn Write) -> io::Result<()> + 'a;

/// The bytes of `dependency`, written by the caller and installed in the family.
fn acquire(
    held: &format::Held,
    reservation: &str,
    dependency: Dependency,
    write_file: &mut WriteFile,
) -> Result<FileManifest> {
    let lease = held.lease()?;
    let mut spool = crate::private_spool_file()?;
    let mut charged = ChargedSpool {
        spool: &mut spool,
        lease,
        reservation,
        owner: &held.store.identity().worktree_id,
        file_id: &dependency.file_id,
        bytes: 0,
    };
    let mut writer = install::files::FileWriter::new(&mut charged, MAX_CAPTURE_FILE_BYTES);
    write_file(&dependency.version, &dependency.path, &mut writer)?;
    let bytes = writer.finish(&dependency.file_id)?;
    spool.seek(SeekFrom::Start(0))?;
    let file = CapturedFile {
        file_id: dependency.file_id,
        executable: dependency.executable,
        bytes,
    };
    lease.install_file(&mut spool, &file, reservation)
}
/// The manifest this checkout accepted for a file, or the one of its family.
fn local_manifest(
    c: &Connection,
    held: &format::Held,
    file_id: &FileId,
    protected: &retention::Protected,
) -> Result<Option<FileManifest>> {
    match retention::lookup(c, held, file_id, protected)? {
        Some(exact) => Ok(Some(exact)),
        None => held.lease()?.manifest_for(file_id),
    }
}

pub(super) fn snapshot_at(
    c: &Connection,
    generation: u64,
    expected: Option<&str>,
) -> Result<VersionedProjection> {
    let (digest,parent,payload):(String,Option<String>,Vec<u8>)=c.query_row("SELECT digest,parent_digest,payload FROM projection_snapshots WHERE generation=?1 AND length(payload)<=67108864",[generation],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
    if expected.is_some_and(|e| e != digest)
        || database::digest(generation, parent.as_deref(), &payload) != digest
    {
        return Err(invalid("version generation digest mismatch"));
    }
    let snapshot: ProjectionSnapshot = serde_json::from_slice(&payload).map_err(invalid)?;
    if snapshot.canonical_bytes()? != payload {
        return Err(invalid("version snapshot is not canonical"));
    }
    Ok(VersionedProjection {
        generation,
        digest,
        snapshot,
    })
}
pub(super) fn resolve(
    c: &Connection,
    held: &format::Held,
    version: &ProjectionVersion,
) -> Result<VersionState> {
    held.validate(c)?;
    match version {
        ProjectionVersion::Generation {
            worktree_id,
            generation,
            digest,
        } => {
            if worktree_id != &held.store.identity().worktree_id {
                return Err(invalid("version belongs to another Worktree"));
            }
            let snapshot = snapshot_at(c, *generation, Some(digest))?.snapshot;
            let selection = selection::at(c, *generation)?;
            selection.validate_snapshot(&snapshot)?;
            Ok(VersionState {
                snapshot,
                selection,
            })
        }
        ProjectionVersion::Capture {
            worktree_id,
            sequence,
            digest,
        } => {
            if worktree_id != &held.store.identity().worktree_id {
                return Err(invalid("capture version belongs to another Worktree"));
            }
            captured_state(c, held, *sequence, digest)
        }
        ProjectionVersion::Remote {
            step_id,
            root_tree_id,
            policy_set_id,
            authorization_epoch,
            observation_digest,
        } => {
            let payload:Vec<u8>=c.query_row("SELECT payload FROM projection_observations WHERE digest=?1 AND length(payload)<=67108864",[observation_digest],|r|r.get(0))?;
            let value: VersionState = serde_json::from_slice(&payload).map_err(invalid)?;
            if shared::digest(&value)? != *observation_digest
                || canonical_json(&value).map_err(invalid)? != payload
                || value.snapshot.base_step_id != *step_id
                || value.snapshot.base_root_tree_id != *root_tree_id
                || value.snapshot.observed_policy_set_id != *policy_set_id
                || value.snapshot.observed_authorization_epoch != *authorization_epoch
            {
                return Err(invalid("remote version observation mismatch"));
            }
            value.selection.validate_snapshot(&value.snapshot)?;
            Ok(value)
        }
    }
}
/// The generation a capture was made on, with the changes of that capture.
fn captured_state(
    c: &Connection,
    held: &format::Held,
    sequence: u64,
    digest: &str,
) -> Result<VersionState> {
    // Accepted replacements are durable local history. Missing or damaged
    // replacement bytes are corruption, never a remote acquisition miss.
    let patch = capture::storage::load_metadata(c, held, sequence)?;
    let protected = retention::protected(c, held)?;
    for file in patch.changes.iter().filter_map(|v| v.replacement.as_ref()) {
        let manifest = retention::lookup(c, held, &file.file_id, &protected)?.ok_or_else(|| {
            invalid("captured replacement missing; corruption is not an acquisition miss")
        })?;
        if manifest.byte_length() != file.bytes {
            return Err(invalid("capture replacement length mismatch"));
        }
    }
    if patch.digest != digest {
        return Err(invalid("capture version digest mismatch"));
    }
    let base = Some(patch.projection_digest.as_str());
    let mut snapshot = snapshot_at(c, patch.projection_generation, base)?.snapshot;
    for change in patch.changes {
        let index = snapshot
            .entries
            .binary_search_by(|e| e.path.cmp(&change.path))
            .map_err(|_| invalid("capture path missing from its base"))?;
        let e = &mut snapshot.entries[index];
        e.executable = change.replacement.as_ref().is_some_and(|f| f.executable);
        e.state = match change.replacement {
            Some(_) => EntryState::Materialized,
            None => EntryState::Absent,
        };
        e.target = change
            .replacement
            .map(|file| TreeEntryTarget::file(file.file_id));
    }
    snapshot.validate()?;
    Ok(VersionState {
        snapshot,
        selection: selection::at(c, patch.projection_generation)?,
    })
}
fn require_shared(store: &ProjectionStore) -> Result<()> {
    if store.marker.shared.is_none() {
        Err(invalid(
            "offline version API requires a member of a shared family",
        ))
    } else {
        Ok(())
    }
}
fn require_generation(c: &Connection, expected: u64) -> Result<()> {
    let actual = database::current(c)?.generation;
    if actual != expected {
        return Err(ProjectionStoreError::Stale { expected, actual });
    }
    Ok(())
}
pub(super) fn entry<'a>(
    snapshot: &'a ProjectionSnapshot,
    path: &RepoPath,
) -> Option<&'a ProjectionEntry> {
    let n = snapshot
        .entries
        .binary_search_by(|e| e.path.cmp(path))
        .ok()?;
    Some(&snapshot.entries[n])
}
fn pending(c: &Connection) -> Result<bool> {
    Ok(journal::files_pending(c)? || journal::publication_pending(c)?)
}
/// The versions that a request reads.
struct Operands<'a> {
    request: &'a AvailabilityRequest,
    first: VersionState,
    second: Option<VersionState>,
}
impl<'a> Operands<'a> {
    fn resolve(
        c: &Connection,
        held: &format::Held,
        request: &'a AvailabilityRequest,
    ) -> Result<Self> {
        let other = request.other.as_ref();
        Ok(Self {
            request,
            first: resolve(c, held, &request.version)?,
            second: other.map(|v| resolve(c, held, v)).transpose()?,
        })
    }
    fn versions(&self) -> impl Iterator<Item = (&ProjectionVersion, &VersionState)> {
        std::iter::once((&self.request.version, &self.first))
            .chain(self.request.other.as_ref().zip(self.second.as_ref()))
    }
    /// A comparison reads no bytes when both versions name the same file.
    fn needs_content(&self, path: &RepoPath) -> bool {
        let mut targets = self
            .versions()
            .map(|(_, state)| entry(&state.snapshot, path).map(|e| &e.target));
        match self.request.operation {
            Op::Read | Op::Edit | Op::Restore => true,
            Op::CompareContent => {
                let first = targets.next().flatten();
                first.is_none() || first != targets.next().flatten()
            }
            _ => false,
        }
    }
}
/// The bytes of one path of one version.
struct Dependency {
    version: ProjectionVersion,
    path: RepoPath,
    file_id: FileId,
    executable: bool,
}

/// This stage prepares immutable content dependencies. Mutating whole-checkout
/// plans use the existing capture/restore preflight, not a path-only ready receipt.
fn preparation_dependencies(
    c: &Connection,
    held: &format::Held,
    request: &AvailabilityRequest,
) -> Result<Vec<Dependency>> {
    if matches!(request.operation, Op::Capture | Op::Restore) {
        return Err(invalid(
            "offline_preparation_unsupported: capture and restore require their whole-checkout preflight; prepare immutable restore target bytes with Read",
        ));
    }
    let coverage = availability(c, held, request)?;
    if !coverage.blockers.is_empty()
        || coverage
            .paths
            .iter()
            .any(|row| row.blockers.iter().any(|b| *b != Block::MissingContent))
    {
        return Err(invalid(format!(
            "offline_preparation_unavailable: {}",
            serde_json::to_string(&coverage).map_err(invalid)?
        )));
    }
    let operands = Operands::resolve(c, held, request)?;
    let mut dependencies = Vec::new();
    for path in request.paths.iter().filter(|p| operands.needs_content(p)) {
        for (version, state) in operands.versions() {
            let value = entry(&state.snapshot, path)
                .ok_or_else(|| invalid("preparation path unobserved"))?;
            if let Some(TreeEntryTarget::File { file_id }) = &value.target {
                dependencies.push(Dependency {
                    version: version.clone(),
                    path: path.clone(),
                    file_id: file_id.clone(),
                    executable: value.executable,
                });
            }
        }
    }
    Ok(dependencies)
}

pub(super) fn availability(
    c: &Connection,
    held: &format::Held,
    request: &AvailabilityRequest,
) -> Result<ProjectionAvailability> {
    held.validate(c)?;
    request.validate()?;
    let operands = Operands::resolve(c, held, request)?;
    let current = database::current(c)?;
    let protected = retention::protected(c, held)?;
    let effective_paths = if request.operation == Op::Capture {
        selection::current(c)?.validate_snapshot(&current.snapshot)?;
        current
            .snapshot
            .entries
            .iter()
            .filter(|e| {
                operands.first.selection.includes(&e.path)
                    && matches!(e.state, EntryState::Materialized | EntryState::Absent)
            })
            .map(|e| e.path.clone())
            .collect()
    } else {
        request.paths.clone()
    };
    let mut paths = Vec::new();
    for path in &effective_paths {
        for (operand, (_, state)) in (0..).zip(operands.versions()) {
            let mut row = content_availability(c, held, &protected, (operand, state), path)?;
            if row.manifest_id.is_none() && row.file_id.is_some() && operands.needs_content(path) {
                row.blockers.push(Block::MissingContent);
            }
            if matches!(request.operation, Op::Edit | Op::Restore)
                && !row.blockers.contains(&Block::UnknownPath)
            {
                let live = entry(&current.snapshot, path);
                row.blockers
                    .extend(write_blockers(request.operation, live, &row));
            }
            paths.push(row);
        }
    }
    let mut blockers = request_blockers(c, held, request, &current)?;
    if matches!(request.operation, Op::Capture | Op::Restore)
        && !blockers.contains(&Block::PendingOperation)
        && paths.iter().all(|row| row.blockers.is_empty())
    {
        blockers.extend(checkout_blockers(c, held, &operands, &current, &paths)?);
    }
    let available = blockers.is_empty() && paths.iter().all(|p| p.blockers.is_empty());
    let prepared = is_prepared(c, request)?
        && available
        && paths
            .iter()
            .all(|p| p.file_id.is_none() || p.retained || !operands.needs_content(&p.path));
    Ok(ProjectionAvailability {
        request: request.clone(),
        effective_paths,
        paths,
        blockers,
        available,
        prepared,
    })
}
/// What stops the whole request, whatever its paths.
fn request_blockers(
    c: &Connection,
    held: &format::Held,
    request: &AvailabilityRequest,
    current: &VersionedProjection,
) -> Result<Vec<Block>> {
    let mut blockers = Vec::new();
    if matches!(request.operation, Op::Edit | Op::Capture | Op::Restore) && pending(c)? {
        blockers.push(Block::PendingOperation);
    }
    if matches!(request.operation, Op::Edit | Op::Capture)
        && request.version != generation_version(&held.store, current)
    {
        blockers.push(Block::UnsupportedTarget);
    }
    Ok(blockers)
}
/// What this checkout holds of `path` in one version.
fn content_availability(
    c: &Connection,
    held: &format::Held,
    protected: &retention::Protected,
    (operand, state): (u8, &VersionState),
    path: &RepoPath,
) -> Result<VersionPathAvailability> {
    let e = entry(&state.snapshot, path);
    let mut row = VersionPathAvailability {
        path: path.clone(),
        operand,
        absent: false,
        file_id: None,
        manifest_id: None,
        selected: state.selection.includes(path),
        observed_writable: e.is_some_and(|e| e.writable),
        materialized: e.is_some_and(|e| e.state == EntryState::Materialized),
        retained: false,
        blockers: Vec::new(),
    };
    let Some(e) = e else {
        row.blockers.push(Block::UnknownPath);
        return Ok(row);
    };
    if e.state == EntryState::Reserved {
        row.blockers.push(Block::ProtectedPath);
    }
    match &e.target {
        None if e.state == EntryState::Absent => {
            row.absent = true;
            row.retained = true;
        }
        Some(TreeEntryTarget::File { file_id }) => {
            row.file_id = Some(file_id.clone());
            if let Some(m) = retention::lookup(c, held, file_id, protected)? {
                row.retained = protected.contains_key(m.id());
                row.manifest_id = Some(m.id().clone());
            }
        }
        _ => row.blockers.push(Block::UnsupportedTarget),
    }
    Ok(row)
}
/// A capture has none of these: it checks only the files that changed, and an
/// untouched read-only file stays a valid reference.
fn write_blockers(
    operation: Op,
    live: Option<&ProjectionEntry>,
    row: &VersionPathAvailability,
) -> Vec<Block> {
    let writable = live.is_some_and(|e| {
        e.writable && !matches!(e.state, EntryState::Reserved | EntryState::Unavailable)
    });
    [
        (!writable, Block::ProtectedPath),
        (!row.selected, Block::ExcludedPath),
        (
            operation == Op::Edit && !row.materialized,
            Block::NotMaterialized,
        ),
    ]
    .into_iter()
    .filter_map(|(blocked, reason)| blocked.then_some(reason))
    .collect()
}
/// A capture or a restore needs the files of the checkout as they are now, and
/// the space to keep them.
fn checkout_blockers(
    c: &Connection,
    held: &format::Held,
    operands: &Operands,
    current: &VersionedProjection,
    paths: &[VersionPathAvailability],
) -> Result<Vec<Block>> {
    let Ok(scan) = capture::scan::scan(c, held, &current.snapshot) else {
        held.validate(c)?;
        return Ok(vec![Block::ChangedCheckout]);
    };
    let mut changes = BTreeMap::new();
    if operands.request.operation == Op::Restore {
        for row in paths {
            let manifest = match &row.manifest_id {
                Some(id) => Some(held.lease()?.manifest(id)?),
                None => None,
            };
            let file = manifest.map(|manifest| CapturedFile {
                file_id: manifest.file_id().clone(),
                bytes: manifest.byte_length(),
                executable: entry(&operands.first.snapshot, &row.path)
                    .is_some_and(|e| e.executable),
            });
            changes.insert(row.path.to_string(), file);
        }
    }
    let mut blockers = Vec::new();
    let (files, staging) =
        retention::checkout_requirements(&scan.files, &current.snapshot, &changes)?;
    if !retention::capacity_available(held, &files, staging)? {
        blockers.push(Block::Quota);
    }
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_budgets WHERE state='active')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        blockers.push(Block::PendingOperation);
    }
    if capture::scan::scan(c, held, &current.snapshot)?.files != scan.files {
        blockers.push(Block::ChangedCheckout);
    }
    Ok(blockers)
}
/// Whether a finished preparation answered this very request.
fn is_prepared(c: &Connection, request: &AvailabilityRequest) -> Result<bool> {
    let mut q=c.prepare("SELECT payload FROM projection_preparations WHERE status='ready' AND length(payload)<=16777216")?;
    for payload in q.query_map([], |r| r.get::<_, Vec<u8>>(0))? {
        let p: OfflinePreparation = serde_json::from_slice(&payload?).map_err(invalid)?;
        if p.request == *request {
            return Ok(true);
        }
    }
    Ok(false)
}
fn generation_version(store: &ProjectionStore, state: &VersionedProjection) -> ProjectionVersion {
    ProjectionVersion::Generation {
        worktree_id: store.identity().worktree_id.clone(),
        generation: state.generation,
        digest: state.digest.clone(),
    }
}
impl ProjectionStore {
    pub fn generation_version(&self, generation: u64) -> Result<ProjectionVersion> {
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, _| Ok(generation_version(self, &snapshot_at(c, generation, None)?)))
    }
    pub fn current_version(&self) -> Result<ProjectionVersion> {
        Ok(generation_version(self, &self.state()?))
    }
    pub fn availability(&self, request: &AvailabilityRequest) -> Result<ProjectionAvailability> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| availability(c, held, request))
    }
    /// Resolve immutable metadata only from the named version. Capture changes
    /// overlay their own recorded base; this does not supply acquisition authority.
    pub fn version_metadata(
        &self,
        version: &ProjectionVersion,
    ) -> Result<(ProjectionSnapshot, ProjectionSelection)> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            let state = resolve(c, held, version)?;
            Ok((state.snapshot, state.selection))
        })
    }
    /// Accept a complete correlated server observation only while the caller's
    /// private generation remains current. It is evidence: acquisition and
    /// publication need fresh authority of their own.
    pub fn record_version_observation_at_generation(
        &self,
        expected_generation: u64,
        snapshot: &ProjectionSnapshot,
        selection: &ProjectionSelection,
    ) -> Result<ProjectionVersion> {
        require_shared(self)?;
        selection.validate_snapshot(snapshot)?;
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, _| {
            database::require_mutable(c)?;
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            require_generation(&tx, expected_generation)?;
            let value = VersionState {
                snapshot: snapshot.clone(),
                selection: selection.clone(),
            };
            let digest = shared::digest(&value)?;
            let payload = canonical_json(&value).map_err(invalid)?;
            if payload.len() > 64 * 1024 * 1024 {
                return Err(invalid("offline observation exceeds bound"));
            }
            tx.execute(
                "INSERT INTO projection_observations VALUES(?1,?2) ON CONFLICT(digest) DO NOTHING",
                params![digest, payload],
            )?;
            tx.commit()?;
            Ok(ProjectionVersion::Remote {
                step_id: snapshot.base_step_id.clone(),
                root_tree_id: snapshot.base_root_tree_id.clone(),
                policy_set_id: snapshot.observed_policy_set_id.clone(),
                authorization_epoch: snapshot.observed_authorization_epoch,
                observation_digest: digest,
            })
        })
    }
    pub fn read_version_file(
        &self,
        version: &ProjectionVersion,
        path: &RepoPath,
        out: &mut dyn Write,
    ) -> Result<()> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            let state = resolve(c, held, version)?;
            let e = entry(&state.snapshot, path)
                .ok_or_else(|| invalid(format!("offline_missing_metadata: {path}")))?;
            if e.state == EntryState::Reserved {
                return Err(invalid("offline path is protected"));
            }
            let Some(TreeEntryTarget::File { file_id }) = &e.target else {
                return Err(invalid("version path is absent or is not a regular file"));
            };
            let protected = retention::protected(c, held)?;
            let manifest = retention::lookup(c, held, file_id, &protected)?
                .ok_or_else(|| invalid(format!("offline_missing_content: {path} {file_id}")))?;
            held.lease()?.stream(&manifest, out)
        })
    }
    pub fn compare_versions(
        &self,
        request: &AvailabilityRequest,
    ) -> Result<Vec<VersionDifference>> {
        if !matches!(request.operation, Op::CompareMetadata | Op::CompareContent) {
            return Err(invalid("compare requires comparison operation"));
        }
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, held| {
            let coverage = availability(c, held, request)?;
            if !coverage.available {
                return Err(invalid(format!(
                    "offline_compare_unavailable: {}",
                    serde_json::to_string(&coverage).map_err(invalid)?
                )));
            }
            let Operands { first, second, .. } = Operands::resolve(c, held, request)?;
            let second = second.ok_or_else(|| invalid("missing comparison operand"))?;
            let mut rows = Vec::new();
            for path in &request.paths {
                let a = entry(&first.snapshot, path)
                    .ok_or_else(|| invalid("unknown comparison path"))?;
                let b = entry(&second.snapshot, path)
                    .ok_or_else(|| invalid("unknown comparison path"))?;
                if a.target != b.target || a.executable != b.executable {
                    let id = |e: &ProjectionEntry| match &e.target {
                        Some(TreeEntryTarget::File { file_id }) => Some(file_id.clone()),
                        _ => None,
                    };
                    rows.push(VersionDifference {
                        path: path.clone(),
                        before: id(a),
                        after: id(b),
                        before_executable: a.executable,
                        after_executable: b.executable,
                    });
                }
            }
            Ok(rows)
        })
    }
    pub fn begin_preparation_at_generation(
        &self,
        expected_generation: u64,
        request: &AvailabilityRequest,
    ) -> Result<OfflinePreparation> {
        require_shared(self)?;
        request.validate()?;
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, held| {
            database::require_mutable(c)?;
            require_generation(c, expected_generation)?;
            let active: u64 = c.query_row(
                "SELECT COUNT(*) FROM projection_preparations WHERE status!='released'",
                [],
                |r| r.get(0),
            )?;
            if active >= MAX_ACTIVE_PREPARATIONS {
                return Err(invalid(
                    "active preparation limit reached; release an existing preparation",
                ));
            }
            held.validate(c)?;
            let lease = held.lease()?;
            let dependencies = preparation_dependencies(c, held, request)?;
            // Retain existing representations now. Missing files acquire their
            // spool plus installation capacity before every write, by actual length.
            let reserve = 65536u64;
            let mut seen = std::collections::BTreeSet::new();
            let mut retained = Vec::new();
            let protected = retention::protected(c, held)?;
            for Dependency { file_id, .. } in &dependencies {
                if seen.insert(file_id) {
                    if let Some(manifest) = local_manifest(c, held, file_id, &protected)? {
                        lease.check_manifest_resident(&manifest)?;
                        retained.push(manifest);
                    }
                }
            }
            let id = unique_id()?;
            let reservation = lease.reserve(
                &self.identity().worktree_id,
                &format!("preparation:{id}"),
                reserve,
            )?;
            let preparation = OfflinePreparation {
                id: id.clone(),
                request: request.clone(),
                status: "acquiring".into(),
            };
            let payload = canonical_json(&preparation).map_err(invalid)?;
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            require_generation(&tx, expected_generation)?;
            retention::accept_claim(&tx, held, "preparation", &id, &retained)?;
            tx.execute(
                "INSERT INTO projection_preparations VALUES(?1,?2,'acquiring',NULL,?3)",
                params![id, payload, reservation],
            )?;
            tx.commit()?;
            Ok(preparation)
        })
    }
    /// The writer must only copy already authorized, verified local input. Both
    /// intent creation and ready acceptance reject an intervening generation change.
    pub fn prepare_offline_at_generation(
        &self,
        expected_generation: u64,
        request: &AvailabilityRequest,
        write_file: &mut WriteFile,
    ) -> Result<OfflinePreparation> {
        let preparation = self.begin_preparation_at_generation(expected_generation, request)?;
        self.resume_preparation_at_generation(expected_generation, &preparation.id, write_file)
    }
    /// Uses the stored immutable request, never a caller-supplied replacement.
    /// Fresh remote authorization belongs to the caller on every resume attempt.
    pub fn resume_preparation_at_generation(
        &self,
        expected_generation: u64,
        id: &str,
        write_file: &mut WriteFile,
    ) -> Result<OfflinePreparation> {
        self.resume_preparation_with_faults(
            expected_generation,
            id,
            write_file,
            &NoPreparationFaults,
        )
    }
    pub fn resume_preparation_with_faults(
        &self,
        expected_generation: u64,
        id: &str,
        write_file: &mut WriteFile,
        faults: &dyn PreparationFaults,
    ) -> Result<OfflinePreparation> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, held| {
            database::require_mutable(c)?;
            require_generation(c, expected_generation)?;
            held.validate(c)?;
            let (lease, owner) = (held.lease()?, &self.identity().worktree_id);
            let (mut p, reservation) =
                preparation_record(c, id)?.ok_or_else(|| invalid(UNKNOWN_PREPARATION))?;
            if p.status == "released" {
                return Err(invalid("preparation released"));
            }
            let dependencies = preparation_dependencies(c, held, &p.request)?;
            if p.status == "ready" {
                lease.release_reservation(&reservation, owner)?;
                held.validate(c)?;
                return Ok(p);
            }
            faults.check(PreparationPoint::IntentDurable)?;
            // An interrupted previous attempt may own a spool-sized installation.
            // Resolve only its authenticated stages before charging a new spool.
            lease.cancel_installations(&reservation, owner)?;
            let mut manifests = Vec::new();
            let protected = retention::protected(c, held)?;
            for dependency in dependencies {
                let manifest = match local_manifest(c, held, &dependency.file_id, &protected)? {
                    Some(manifest) => {
                        lease.verify_manifest(&manifest)?;
                        manifest
                    }
                    None => acquire(held, &reservation, dependency, write_file)?,
                };
                // Preserve successful acquisition progress across a later file's
                // failure. Release removes these exact private preparation claims.
                let progress = std::slice::from_ref(&manifest);
                retention::accept_claim(c, held, "preparation", id, progress)?;
                manifests.push(manifest);
            }
            faults.check(PreparationPoint::ContentVerified)?;
            let (root, digest) =
                lease.protect(&self.marker, &format!("preparation:{id}"), &manifests)?;
            faults.check(PreparationPoint::ProtectionDurable)?;
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            require_generation(&tx, expected_generation)?;
            // Root membership and private ready receipt are accepted atomically.
            tx.execute(
                "INSERT INTO projection_claims VALUES(?1,?2,'preparation',?3) ON CONFLICT(root_id) DO NOTHING",
                params![root, digest, id],
            )?;
            for m in &manifests {
                tx.execute(
                    "INSERT INTO projection_content VALUES(?1,?2,?3) ON CONFLICT(file_id) DO NOTHING",
                    params![m.file_id().as_str(), m.id().as_str(), m.byte_length()],
                )?;
            }
            p.status = "ready".into();
            tx.execute(
                "UPDATE projection_preparations SET payload=?1,status='ready',root_id=?2 WHERE id=?3",
                params![canonical_json(&p).map_err(invalid)?, root, id],
            )?;
            tx.commit()?;
            faults.check(PreparationPoint::ReadyDurable)?;
            lease.release_reservation(&reservation, owner)?;
            Ok(p)
        })
    }
    /// Exact lookup is independent of listing/history bounds. Pruned released
    /// receipts return None; active preparations are never pruned.
    pub fn preparation(&self, id: &str) -> Result<Option<OfflinePreparation>> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        access.run(|c, _| Ok(preparation_record(c, id)?.map(|(p, _)| p)))
    }
    /// The active entries, then the last released ones; newest first in each.
    pub fn preparations(&self) -> Result<Vec<OfflinePreparation>> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Shared)?;
        let limit = MAX_ACTIVE_PREPARATIONS + RETAINED_RELEASED_PREPARATIONS;
        access.run(|c, _| {
            let mut out = Vec::new();
            let mut q = c.prepare("SELECT id FROM projection_preparations ORDER BY status='released',rowid DESC LIMIT ?1")?;
            for id in q.query_map([limit], |r| r.get::<_, String>(0))? {
                let (p, _) = preparation_record(c, &id?)?
                    .ok_or_else(|| invalid("listed preparation disappeared"))?;
                out.push(p);
            }
            Ok(out)
        })
    }
    pub fn release_preparation(&self, id: &str) -> Result<()> {
        require_shared(self)?;
        let access = format::access(self, SessionMode::Exclusive)?;
        access.run(|c, held| {
            database::require_mutable(c)?;
            let (mut p, reservation) =
                preparation_record(c, id)?.ok_or_else(|| invalid(UNKNOWN_PREPARATION))?;
            let lease = held.lease()?;
            lease.cancel_installations(&reservation, &self.identity().worktree_id)?;
            p.status = "released".into();
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            tx.execute(
                "DELETE FROM projection_claims WHERE kind='preparation' AND owner=?1",
                [id],
            )?;
            tx.execute(
                "UPDATE projection_preparations SET payload=?1,status='released' WHERE id=?2",
                params![canonical_json(&p).map_err(invalid)?, id],
            )?;
            tx.commit()?;
            lease.release_reservation(&reservation, &self.identity().worktree_id)?;
            prune_released(c, held)?;
            // Shared root removal requires exclusive reconciliation of every owner.
            Ok(())
        })
    }
}

pub(super) fn restore_targets(
    c: &Connection,
    held: &format::Held,
    version: &ProjectionVersion,
    paths: &[RepoPath],
) -> Result<BTreeMap<RepoPath, Option<CapturedFile>>> {
    if paths.is_empty() || paths.len() > 1024 || paths.windows(2).any(|p| p[0] >= p[1]) {
        return Err(invalid("restore version paths must be sorted and unique"));
    }
    held.validate(c)?;
    let lease = held.lease()?;
    let state = resolve(c, held, version)?;
    let protected = retention::protected(c, held)?;
    let mut out = BTreeMap::new();
    for path in paths {
        let e = entry(&state.snapshot, path)
            .ok_or_else(|| invalid("offline_restore_missing_metadata"))?;
        if e.state == EntryState::Reserved {
            return Err(invalid("offline restore source protected"));
        }
        let file = match &e.target {
            None if e.state == EntryState::Absent => None,
            Some(TreeEntryTarget::File { file_id }) => {
                let m = retention::lookup(c, held, file_id, &protected)?.ok_or_else(|| {
                    invalid(format!("offline_restore_missing_content: {path} {file_id}"))
                })?;
                lease.verify_manifest(&m)?;
                Some(CapturedFile {
                    file_id: file_id.clone(),
                    executable: e.executable,
                    bytes: m.byte_length(),
                })
            }
            _ => return Err(invalid("offline restore target unsupported")),
        };
        out.insert(path.clone(), file);
    }
    Ok(out)
}
