//! Virtual wall time advances over multiple five-minute leases while real files
//! are installed/restored. No sleeps and no production TTL override.
mod temp_dir;

use layrs_client_core::native_scm::NativeWorkspace;
use layrs_core::scm::{StepId, WorktreeId};
use layrs_store_local::scm_v1::{
    self,
    materialize::{MaterializationFaults, MaterializationPoint},
    NativeRecovery,
};
use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicI64, Ordering},
};
use temp_dir::TempDir;

struct Fixture(TempDir);
impl Fixture {
    fn new() -> Self {
        Self(TempDir::best_effort("materialize-lease"))
    }
    fn files(&self, old: bool) {
        for i in 0..12 {
            fs::write(
                self.0.join(format!("file-{i:02}")),
                if old { b"old bytes" } else { b"new bytes" },
            )
            .unwrap();
        }
    }
    fn assert_files(&self, old: bool) {
        for i in 0..12 {
            assert_eq!(
                fs::read(self.0.join(format!("file-{i:02}"))).unwrap(),
                if old { b"old bytes" } else { b"new bytes" }
            );
        }
    }
    fn prepare(&self) -> (NativeWorkspace, StepId) {
        self.files(true);
        let w = NativeWorkspace::initialize(&self.0, "Lease fixture").unwrap();
        let target = w.create_marker("old", "").unwrap().target_step_id().clone();
        self.files(false);
        w.capture().unwrap();
        (w, target)
    }
}
struct Clock {
    now: AtomicI64,
    stop: Option<MaterializationPoint>,
    stopped: AtomicBool,
}
impl Clock {
    fn new(stop: Option<MaterializationPoint>) -> Self {
        Self {
            now: AtomicI64::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
            ),
            stop,
            stopped: AtomicBool::new(false),
        }
    }
}
impl MaterializationFaults for Clock {
    // Leases renewed over virtual time, or taken by another owner: the lease
    // path, never a held session.
    fn held_session(&self) -> bool {
        false
    }
    fn lease_time_ms(&self) -> io::Result<i64> {
        Ok(self.now.fetch_add(31_000, Ordering::SeqCst))
    }
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if self.stop == Some(point) && !self.stopped.swap(true, Ordering::SeqCst) {
            Err(io::Error::other("interrupted virtual-time checkout"))
        } else {
            Ok(())
        }
    }
}
/// The journal ended more than one lease after `started_ms`.
fn assert_renewed(w: &NativeWorkspace, started_ms: i64) {
    let db = rusqlite::Connection::open(w.store_root().join("metadata/layrs.sqlite3")).unwrap();
    let (elapsed, unfinished): (i64, i64) = db
        .query_row(
            "SELECT min(updated_at_ms-?1), sum(state<>'completed') FROM recovery_journals",
            [started_ms],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(
        elapsed > 300_000,
        "the recipe must span more than the original lease"
    );
    assert_eq!(unfinished, 0);
    assert!(
        scm_v1::fsck_existing(w.store_root(), scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}
#[test]
fn checkout_and_both_recovery_directions_renew_over_multiple_lease_periods() {
    for stop in [
        None,
        Some(MaterializationPoint::BeforeMetadata),
        Some(MaterializationPoint::AfterMetadata),
    ] {
        let f = Fixture::new();
        let (w, target) = f.prepare();
        let old = w.state().unwrap().operation.id().clone();
        let clock = Clock::new(stop);
        let started_ms = clock.now.load(Ordering::SeqCst);
        let result = w.restore_step_with_faults(&target, None, &clock);
        if let Some(point) = stop {
            assert!(result.is_err());
            // The metadata and the completed journal commit together: stopping
            // after that commit leaves nothing to recover.
            let committed = point == MaterializationPoint::AfterMetadata;
            assert_eq!(w.needs_repair().unwrap(), !committed);
            assert_eq!(
                w.recover_with_faults(&clock).unwrap(),
                usize::from(!committed)
            );
            f.assert_files(point == MaterializationPoint::AfterMetadata);
            if point == MaterializationPoint::BeforeMetadata {
                assert_eq!(w.state().unwrap().operation.id(), &old);
            }
        } else {
            result.unwrap();
            f.assert_files(true);
            assert_ne!(w.state().unwrap().operation.id(), &old);
        }
        assert_renewed(&w, started_ms);
        assert!(!w.needs_repair().unwrap());
    }
}

struct LoseLease {
    clock: Clock,
    store: PathBuf,
    worktree: WorktreeId,
    mode: u8,
    hit: AtomicBool,
}
impl MaterializationFaults for LoseLease {
    // Leases renewed over virtual time, or taken by another owner: the lease
    // path, never a held session.
    fn held_session(&self) -> bool {
        false
    }
    fn lease_time_ms(&self) -> io::Result<i64> {
        self.clock.lease_time_ms()
    }
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point != MaterializationPoint::AfterBackup || self.hit.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let mut store = scm_v1::open_exclusive(&self.store).unwrap();
        let mut journal = NativeRecovery::new(&mut store).unwrap();
        let record = journal.unfinished(&self.worktree).unwrap().unwrap();
        // Advance beyond expiry then exercise the real claim API. Mode0 leaves
        // the original owner expired; modes1/2 change owner or generation.
        let takeover_time = self.clock.now.load(Ordering::SeqCst) + 300_001;
        self.clock.now.store(takeover_time, Ordering::SeqCst);
        if self.mode != 0 {
            let owner = if self.mode == 1 {
                "competing-owner"
            } else {
                record.owner.as_deref().unwrap()
            };
            journal
                .claim(&record.plan.id, owner, takeover_time)
                .unwrap();
        }
        Ok(())
    }
}
#[test]
fn expired_or_reclaimed_lease_stops_before_next_filesystem_mutation() {
    for mode in 0..3 {
        let f = Fixture::new();
        let (w, target) = f.prepare();
        let old = w.state().unwrap().operation.id().clone();
        let faults = LoseLease {
            clock: Clock::new(None),
            store: w.store_root().to_path_buf(),
            worktree: w.worktree_id().clone(),
            mode,
            hit: AtomicBool::new(false),
        };
        let started_ms = faults.clock.now.load(Ordering::SeqCst);
        assert!(w.restore_step_with_faults(&target, None, &faults).is_err());
        assert!(faults.hit.load(Ordering::SeqCst));
        assert_eq!(w.state().unwrap().operation.id(), &old);
        assert!(w.needs_repair().unwrap());
        assert!(
            !f.0.join("file-00").exists(),
            "first original was backed up before loss"
        );
        for i in 1..12 {
            assert_eq!(
                fs::read(f.0.join(format!("file-{i:02}"))).unwrap(),
                b"new bytes",
                "no later path may be mutated after lease loss"
            );
        }
        assert_eq!(w.recover_with_faults(&faults.clock).unwrap(), 1);
        f.assert_files(false);
        assert_eq!(w.state().unwrap().operation.id(), &old);
        assert_renewed(&w, started_ms);
    }
}

/// The lease clock jumps past expiry exactly when the completion reads it,
/// inside the metadata transaction (after the last renewal).
struct JumpAtCompletion {
    clock: Clock,
    reads_after_metadata: std::sync::atomic::AtomicI64,
}
impl MaterializationFaults for JumpAtCompletion {
    // Leases renewed over virtual time, or taken by another owner: the lease
    // path, never a held session.
    fn held_session(&self) -> bool {
        false
    }
    fn lease_time_ms(&self) -> io::Result<i64> {
        let reads = self.reads_after_metadata.load(Ordering::SeqCst);
        if reads >= 0 {
            // First read after `BeforeMetadata`: the renewal; second: the
            // completion, six minutes later.
            self.reads_after_metadata.store(reads + 1, Ordering::SeqCst);
            if reads == 1 {
                let jumped = self.clock.now.load(Ordering::SeqCst) + 600_000;
                self.clock.now.store(jumped, Ordering::SeqCst);
            }
        }
        self.clock.lease_time_ms()
    }
    fn check(&self, point: MaterializationPoint) -> io::Result<()> {
        if point == MaterializationPoint::BeforeMetadata {
            self.reads_after_metadata.store(0, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[test]
fn a_lease_expiring_during_the_metadata_transaction_cannot_complete() {
    let f = Fixture::new();
    let (w, target) = f.prepare();
    let old = w.state().unwrap().operation.id().clone();
    let faults = JumpAtCompletion {
        clock: Clock::new(None),
        reads_after_metadata: AtomicI64::new(-1),
    };
    assert!(w.restore_step_with_faults(&target, None, &faults).is_err());
    // The batch rolled back with its completion: old metadata, journal
    // still Applying, and recovery restores the old files.
    assert_eq!(w.state().unwrap().operation.id(), &old);
    assert!(w.needs_repair().unwrap());
    assert_eq!(w.recover_with_faults(&Clock::new(None)).unwrap(), 1);
    f.assert_files(false);
    assert!(!w.needs_repair().unwrap());
}
