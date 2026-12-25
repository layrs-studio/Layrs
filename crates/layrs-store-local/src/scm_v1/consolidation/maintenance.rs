//! The consolidation of the pack files a batch leaves out (those above its
//! budgets), as `git maintenance` repacks. One pass at a time. The group is
//! chosen in a short shared session; the new pack is built and verified with
//! no Store lock, under a temporary name orphan collection ignores; then the
//! exclusive session checks every pack is still registered as it was,
//! publishes the new one and registers it, reading the admissions as they are
//! then (those made meanwhile are kept). A crash before that commit leaves only
//! the temporary file, removed by the next pass.
use super::super::acquisition::{ORDINARY_WAIT, SHORT_WAIT, acquire_unless_busy};
use super::super::cas::{
    BuiltPack, ConsolidationFailure, NativeCas, RegisteredCatalog, RegisteredPack,
};
use super::super::layout::METADATA_DIR_NAME;
use super::super::{NativeStoreOpen, open, open_exclusive};
use super::notes::Failures;
use super::{MAX_ATTEMPTS, left_out, replace_packs};
use fs2::FileExt;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Under `metadata/`: held exclusively by the one maintenance pass running.
const LOCK: &str = "maintenance.lock";

/// What a maintenance pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceOutcome {
    /// Another pass holds the maintenance lock, or the Store stayed busy
    /// longer than the pass waits for it (nothing was published).
    Busy,
    /// No group of pack files to consolidate.
    NothingToDo,
    /// Nothing was published (the built file is removed): a candidate
    /// was retired while its pack was built, or was found damaged and is
    /// left out from now on. Another pass may consolidate.
    Abandoned,
    /// `packs` registered packs were written into one.
    Consolidated { packs: usize },
}

/// One automatic pass.
pub fn maintain(root: impl AsRef<Path>) -> Result<MaintenanceOutcome, String> {
    run(root.as_ref(), &mut || Ok(()), false)
}

/// An explicit `layrs maintenance` pass: `maintain`, except that it first
/// consolidates every pack, inline or not, into one, as `git gc` repacks all
/// into one, while their decompressed total stays small; packs past that are
/// left to the geometric groups of `maintain`.
pub fn maintain_explicit(root: impl AsRef<Path>) -> Result<MaintenanceOutcome, String> {
    run(root.as_ref(), &mut || Ok(()), true)
}

/// Test support: `maintain`, running `between` once the pack is built and
/// before the exclusive session.
#[cfg(any(test, feature = "test-support"))]
pub fn maintain_with_pause(
    root: impl AsRef<Path>,
    between: &mut dyn FnMut() -> Result<(), String>,
) -> Result<MaintenanceOutcome, String> {
    run(root.as_ref(), between, false)
}

/// Whether automatic maintenance of the Store at `root` pauses after general
/// failures in a row, as a batch's consolidation does: an explicit `layrs
/// maintenance` still runs.
pub fn maintenance_paused(root: impl AsRef<Path>) -> bool {
    failures(&root.as_ref().join(METADATA_DIR_NAME)).paused()
}

fn failures(metadata: &Path) -> Failures<'_> {
    Failures {
        metadata,
        name: "maintenance-failed",
    }
}

fn run(
    root: &Path,
    between: &mut dyn FnMut() -> Result<(), String>,
    explicit: bool,
) -> Result<MaintenanceOutcome, String> {
    let _span = crate::perf::span("store.maintenance");
    let store = acquire_unless_busy("maintenance read", SHORT_WAIT, || open(root));
    let Some(store) = store.map_err(|error| error.to_string())? else {
        return Ok(MaintenanceOutcome::Busy);
    };
    // Taken in the shared session (`idle_maintenance_lock`) and kept until the
    // outcome is recorded: passes record in turn.
    let Some(lock) = lock_for_pass(store.layout().metadata_dir())? else {
        return Ok(MaintenanceOutcome::Busy);
    };
    let result = pass(root, store, between, explicit);
    failures(&root.join(METADATA_DIR_NAME)).record(&result, |outcome| {
        matches!(
            outcome,
            MaintenanceOutcome::Consolidated { .. } | MaintenanceOutcome::NothingToDo
        )
    });
    drop(lock);
    result
}

fn pass(
    root: &Path,
    store: NativeStoreOpen,
    between: &mut dyn FnMut() -> Result<(), String>,
    explicit: bool,
) -> Result<MaintenanceOutcome, String> {
    let group = Group::choose(&store, explicit)?;
    drop(store);
    if group.positions.is_empty() {
        group.remember_damaged(root, SHORT_WAIT)?;
        return Ok(if group.unfinished {
            MaintenanceOutcome::Abandoned
        } else {
            MaintenanceOutcome::NothingToDo
        });
    }
    let built = match group
        .cas
        .build_maintenance(&group.catalog, &group.positions)
    {
        Ok(built) => built,
        Err(failure) => return group.not_built(root, failure),
    };
    if group.positions.len() == 1 && !built.has_deltas() {
        return Ok(MaintenanceOutcome::NothingToDo);
    }
    between()?;
    group.publish(root, built)
}

/// The packs one pass writes into one.
struct Group {
    cas: NativeCas,
    catalog: Arc<RegisteredCatalog>,
    /// In `catalog`; none when there is nothing to do.
    positions: Vec<usize>,
    /// Packs found damaged, not recorded yet.
    damaged: Vec<usize>,
    /// The attempts ran out with candidates left: the next pass goes on, with
    /// the damaged ones left out.
    unfinished: bool,
}

/// What tells a registered pack: its sequence, name and metadata digest.
type Registration = (i64, OsString, [u8; 32]);

fn registration(pack: &RegisteredPack) -> Registration {
    (pack.seq, pack.name().to_os_string(), pack.digest())
}

impl Group {
    /// The first group without a malformed admission bitmap, in at most
    /// `MAX_ATTEMPTS` scans of the admissions under the shared lock.
    fn choose(store: &NativeStoreOpen, explicit: bool) -> Result<Self, String> {
        let cas = NativeCas::open_lazy(store).map_err(|error| error.to_string())?;
        cas.remove_stale_maintenance_packs()
            .map_err(|error| error.to_string())?;
        let catalog = cas
            .store_catalog(store)
            .map_err(|error| error.to_string())?;
        let mut excluded = left_out::positions(store.layout().metadata_dir(), &catalog);
        let mut group = Self {
            cas,
            catalog,
            positions: Vec::new(),
            damaged: Vec::new(),
            unfinished: false,
        };
        for _ in 0..MAX_ATTEMPTS {
            let candidates = group.catalog.candidates(&excluded, None);
            let mut positions = candidates.maintenance_group();
            if explicit {
                let whole = candidates.whole_group();
                // One pack alone may be built for nothing: after the others.
                if whole.len() > 1 || positions.is_empty() {
                    positions = whole;
                }
            }
            let sqlite_path = store.layout().sqlite_path();
            let malformed = left_out::malformed(sqlite_path, &group.catalog, &positions)?;
            if malformed.is_empty() {
                group.positions = positions;
                return Ok(group);
            }
            group.damaged.extend_from_slice(&malformed);
            excluded.extend_from_slice(&malformed);
        }
        group.unfinished = true;
        Ok(group)
    }

    fn registrations(&self) -> Vec<Registration> {
        let packs = self.catalog.packs();
        self.positions
            .iter()
            .map(|&position| registration(&packs[position]))
            .collect()
    }

    /// What a failed build means: a batch may have retired a pack of the group
    /// meanwhile and collected its file, and a pack whose records cannot all be
    /// copied is damaged (fsck reports it) and left out from now on.
    fn not_built(
        mut self,
        root: &Path,
        failure: ConsolidationFailure,
    ) -> Result<MaintenanceOutcome, String> {
        let store = acquire_unless_busy("maintenance read", SHORT_WAIT, || open(root));
        let Some(store) = store.map_err(|error| error.to_string())? else {
            return Ok(MaintenanceOutcome::Busy);
        };
        let current = NativeCas::open_lazy(&store)
            .and_then(|cas| cas.store_catalog(&store))
            .map_err(|error| error.to_string())?;
        drop(store);
        if !all_registered(&current, &self.registrations()) {
            return Ok(MaintenanceOutcome::Abandoned);
        }
        let Some(position) = failure.pack else {
            return Err(failure.error.to_string());
        };
        crate::perf::count("store.maintenance_skipped_pack", 1);
        self.damaged.push(position);
        // Waited for as a batch waits: unrecorded, the next pass would build
        // the same group again.
        self.remember_damaged(root, ORDINARY_WAIT)?;
        Ok(MaintenanceOutcome::Abandoned)
    }

    /// Records the damaged packs in a short exclusive session. Best effort, as
    /// the record itself: a busy Store is no failure of the pass, and the next
    /// one finds them again.
    fn remember_damaged(&self, root: &Path, wait: Duration) -> Result<(), String> {
        if self.damaged.is_empty() {
            return Ok(());
        }
        let store = acquire_unless_busy("maintenance skip record", wait, || open_exclusive(root))
            .map_err(|error| error.to_string())?;
        if let Some(store) = store {
            left_out::remember(&store, &self.catalog, &self.damaged);
        }
        Ok(())
    }

    /// Publishes and registers the `built` pack, if nothing moved. Waits for
    /// the Store as a batch waits: the built pack is kept meanwhile.
    fn publish(self, root: &Path, built: BuiltPack) -> Result<MaintenanceOutcome, String> {
        let registrations = self.registrations();
        let store = acquire_unless_busy("maintenance publication", ORDINARY_WAIT, || {
            open_exclusive(root)
        });
        let Some(store) = store.map_err(|error| error.to_string())? else {
            return Ok(MaintenanceOutcome::Busy);
        };
        left_out::remember(&store, &self.catalog, &self.damaged);
        // The files it holds open are removed below.
        drop(self);
        let cas = NativeCas::open_exclusive(&store).map_err(|error| error.to_string())?;
        let current = cas.catalog().map_err(|error| error.to_string())?;
        if !all_registered(current, &registrations) {
            return Ok(MaintenanceOutcome::Abandoned);
        }
        let consolidation = cas
            .publish_maintenance(built)
            .map_err(|error| error.to_string())?;
        replace_packs(&store, cas, &consolidation, &|| Ok(()))?;
        // Best effort: the pass is committed, and the next exclusive session
        // collects the retired files.
        drop(NativeCas::open_exclusive(&store));
        let packs = registrations.len();
        crate::perf::count("store.maintenance_packs", packs as u64);
        Ok(MaintenanceOutcome::Consolidated { packs })
    }
}

fn all_registered(current: &RegisteredCatalog, wanted: &[Registration]) -> bool {
    let current: BTreeSet<Registration> = current.packs().iter().map(registration).collect();
    let all = wanted.iter().all(|pack| current.contains(pack));
    if !all {
        crate::perf::count("store.maintenance_abandoned", 1);
    }
    all
}

/// Opens the maintenance lock without following links, creating it when
/// `create`; `None` when it is absent and not created.
fn open_lock(metadata: &Path, create: bool) -> io::Result<Option<File>> {
    let path = metadata.join(LOCK);
    match crate::layout::open_read_write_no_follow(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        opened => return opened.map(Some),
    }
    if !create {
        return Ok(None);
    }
    match crate::layout::create_new_file_no_follow(&path) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            crate::layout::open_read_write_no_follow(&path).map(Some)
        }
        created => created.map(Some),
    }
}

/// The lock of a starting pass; `None` when another pass holds it.
fn lock_for_pass(metadata: &Path) -> Result<Option<File>, String> {
    let lock = open_lock(metadata, true)
        .map_err(|error| error.to_string())?
        .ok_or("the maintenance lock was not created")?;
    // A few tries: another process may only be probing the lock
    // (`maintenance_running`) for a moment.
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        if FileExt::try_lock_exclusive(&lock).is_ok() {
            return Ok(Some(lock));
        }
    }
    Ok(None)
}

/// Under the exclusive Store lock: `Some` when no maintenance pass can be
/// building, with the maintenance lock held when its file exists (never created
/// here). An absent lock file means no pass is building: a pass creates it in
/// its shared session, which the exclusive one excludes, and keeps it open
/// while it builds (a crash may lose its unsynced entry). `None` when a pass
/// holds it or it cannot be opened.
pub(crate) fn idle_maintenance_lock(root: &Path) -> Option<Option<File>> {
    let lock = open_lock(&root.join(METADATA_DIR_NAME), false).ok()?;
    if let Some(lock) = &lock {
        FileExt::try_lock_exclusive(lock).ok()?;
    }
    Some(lock)
}

/// Whether a maintenance pass holds the Store at `root`'s maintenance lock
/// now. Never creates the lock file.
pub fn maintenance_running(root: impl AsRef<Path>) -> bool {
    match open_lock(&root.as_ref().join(METADATA_DIR_NAME), false) {
        Ok(Some(lock)) => FileExt::try_lock_exclusive(&lock).is_err(),
        _ => false,
    }
}

/// The Store roots for which a batch of this process found a maintenance
/// pass due: the CLI starts it detached once its command is done.
fn due_roots() -> &'static Mutex<BTreeSet<PathBuf>> {
    static DUE: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    DUE.get_or_init(Default::default)
}

/// Notes that a maintenance pass is due on the Store at `root`.
pub(crate) fn note_maintenance_due(root: &Path) {
    if let Ok(mut roots) = due_roots().lock() {
        roots.insert(root.to_path_buf());
    }
}

/// The Store roots a batch of this process found a maintenance pass due on,
/// forgotten here.
pub fn take_maintenance_due() -> Vec<PathBuf> {
    due_roots()
        .lock()
        .map(|mut roots| std::mem::take(&mut *roots).into_iter().collect())
        .unwrap_or_default()
}
