use layrs_core::scm::*;
use layrs_store::scm::*;
use layrs_store_local::scm_v1::{
    self, NativeScmRepository, checkout::CheckoutReader, compaction::*, worktree_audit::*,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

mod common;
use common::{TestRoot, fragment_metadata, remove_fragments};

/// A checkout with its Store, as its registered Worktree proves it.
struct Fixture {
    store: PathBuf,
    checkout: TestRoot,
}
impl Fixture {
    fn new() -> Self {
        let checkout = TestRoot::created("checkout");
        let store = checkout.0.join(".layrs");
        let id = StoreId::parse("store:compaction").unwrap();
        drop(scm_v1::init(&store, id.clone()).unwrap());
        register_worktree(&store, id, &checkout.0);
        Self { store, checkout }
    }
    fn audit(&self) -> AuditedWorktreeStore {
        audit_worktree_store(&self.checkout.0).unwrap()
    }
    fn database(&self) -> PathBuf {
        self.store.join("metadata/layrs.sqlite3")
    }
    fn fragment(&self) {
        let _guard = scm_v1::open_exclusive(&self.store).unwrap();
        fragment_metadata(&self.store);
    }
}

/// Initializes a Space whose only Worktree is `checkout`.
fn register_worktree(store: &Path, store_id: StoreId, checkout: &Path) {
    let time = Timestamp::parse("2026-07-20T00:00:00Z").unwrap();
    let space = SpaceId::parse("space:compaction").unwrap();
    let worktree = WorktreeId::parse("worktree:compaction").unwrap();
    let state = WorktreeViewState::new(worktree.clone(), None, None, None, WorktreeStatus::Ready);
    let view = RepositoryView::new(space.clone(), vec![], vec![], vec![], vec![state]).unwrap();
    let operation = Operation::new(
        OperationId::parse("operation:initial").unwrap(),
        space.clone(),
        vec![],
        view.id().clone(),
        OperationKind::Initialize,
        "initial",
        vec![],
        None,
        None,
        time.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let identity = CheckoutReader::open(checkout, None).unwrap().identity();
    let worktree = Worktree::new(
        worktree,
        store_id,
        space.clone(),
        operation.id().clone(),
        checkout.to_str().unwrap(),
        identity,
        time.clone(),
        Metadata::empty(),
    )
    .unwrap();
    let view_id = view.id().clone();
    let head = operation.id().clone();
    let batch = WriteBatch::new(
        TransactionId::new("transaction:initial").unwrap(),
        vec![CanonicalObject::RepositoryView(view)],
        vec![
            EntityRecord::Space(
                Space::new(space.clone(), "Compaction", time, Metadata::empty()).unwrap(),
            ),
            EntityRecord::Operation(operation),
            EntityRecord::Worktree(worktree),
        ],
        vec![SpaceObjectAdmission::new(
            space.clone(),
            StoreObjectId::RepositoryView(view_id.clone()),
        )],
        vec![
            StoreMutation::RepositoryView(
                RepositoryViewCas::new(space.clone(), 0, None, view_id).unwrap(),
            ),
            StoreMutation::OperationHeads(
                OperationHeadsCas::new(space, vec![], head.clone(), vec![head]).unwrap(),
            ),
        ],
    )
    .unwrap();
    NativeScmRepository::new(store).apply_batch(&batch).unwrap();
}
struct Stop(CompactionFaultPoint);
impl CompactionFaults for Stop {
    fn check(&self, point: CompactionFaultPoint) -> CompactionResult<()> {
        if point == self.0 {
            Err("injected stop".into())
        } else {
            Ok(())
        }
    }
}

#[test]
fn physical_compaction_reclaims_pages_without_changing_rows_and_retains_backup() {
    let f = Fixture::new();
    f.fragment();
    let before = fs::read(f.database()).unwrap();
    let report = f.audit().compact_metadata().unwrap();
    println!(
        "physical SQLite compaction: {} -> {} bytes; {} rows retained",
        report.before_bytes, report.after_bytes, report.retained_rows
    );
    assert!(report.after_bytes < report.before_bytes);
    assert_eq!(
        fs::read(report.backup_directory.join("before.sqlite3")).unwrap(),
        before
    );
    assert!(!report.history_deleted);
    // Cursors are history sequences, which compaction keeps.
    assert!(!report.restart_history_traversal);
    remove_fragments(&f.store);
    assert!(
        scm_v1::fsck_existing(&f.store, scm_v1::FsckOptions::default())
            .unwrap()
            .is_clean()
    );
}

#[test]
fn interruptions_preserve_original_or_verified_replacement_and_resume() {
    for point in [
        CompactionFaultPoint::CandidateReady,
        CompactionFaultPoint::JournalDurable,
        CompactionFaultPoint::DatabasePublished,
        CompactionFaultPoint::CompletionDurable,
    ] {
        let f = Fixture::new();
        f.fragment();
        let before = fs::read(f.database()).unwrap();
        assert!(
            f.audit()
                .compact_metadata_with_faults(&Stop(point))
                .is_err()
        );
        if point == CompactionFaultPoint::CandidateReady {
            assert_eq!(fs::read(f.database()).unwrap(), before);
            drop(scm_v1::open(&f.store).unwrap());
            f.audit().compact_metadata().unwrap();
        } else {
            assert!(scm_v1::open(&f.store).is_err());
            assert!(scm_v1::open_exclusive(&f.store).is_err());
            assert!(scm_v1::open_audit(&f.store).is_err());
            let report = f.audit().resume_metadata_compaction().unwrap();
            assert_eq!(
                fs::read(report.backup_directory.join("before.sqlite3")).unwrap(),
                before
            );
            drop(scm_v1::open(&f.store).unwrap());
        }
        remove_fragments(&f.store);
        assert!(
            scm_v1::fsck_existing(&f.store, scm_v1::FsckOptions::default())
                .unwrap()
                .is_clean()
        );
    }
}

#[test]
fn reads_writes_and_leases_refuse_compaction_without_mutation() {
    let f = Fixture::new();
    let before = fs::read(f.database()).unwrap();
    let audit = f.audit();
    let read = scm_v1::open(&f.store).unwrap();
    assert!(audit.compact_metadata().is_err());
    drop(read);
    let write = scm_v1::open_exclusive(&f.store).unwrap();
    assert!(audit.compact_metadata().is_err());
    drop(write);
    assert_eq!(fs::read(f.database()).unwrap(), before);
    let db = rusqlite::Connection::open(f.database()).unwrap();
    db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
    db.execute(
        "INSERT INTO recovery_journals
         VALUES('recovery:fixture','worktree:fixture','digest','operation:old',
                '/checkout','identity',NULL,'applying','owner',1,2,1)",
        [],
    )
    .unwrap();
    drop(db);
    let before = fs::read(f.database()).unwrap();
    assert!(audit.compact_metadata().is_err());
    assert_eq!(fs::read(f.database()).unwrap(), before);
    assert!(!f.store.join("metadata/metadata-compaction.json").exists());
}

#[test]
#[ignore = "subprocess helper invoked by cross_process_reader_blocks_compaction"]
fn compaction_lock_child() {
    use std::io::{Read, Write};
    let root = std::env::var_os("LAYRS_COMPACTION_CHILD_ROOT").expect("parent fixture");
    let _reader = scm_v1::open(root).unwrap();
    println!("COMPACTION_READER_READY");
    std::io::stdout().flush().unwrap();
    std::io::stdin().read_exact(&mut [0_u8]).unwrap();
}

#[test]
fn cross_process_reader_blocks_compaction() {
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Command, Stdio},
    };
    let f = Fixture::new();
    let before = fs::read(f.database()).unwrap();
    let audit = f.audit();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "compaction_lock_child",
            "--nocapture",
        ])
        .env("LAYRS_COMPACTION_CHILD_ROOT", &f.store)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    loop {
        let mut line = String::new();
        assert!(output.read_line(&mut line).unwrap() > 0);
        if line.contains("COMPACTION_READER_READY") {
            break;
        }
    }
    let result = audit.compact_metadata();
    child.stdin.take().unwrap().write_all(b"x").unwrap();
    assert!(child.wait().unwrap().success());
    assert!(result.is_err());
    assert_eq!(fs::read(f.database()).unwrap(), before);
    audit.compact_metadata().unwrap();
}

#[test]
fn altered_candidate_backup_and_journal_refuse_resume_preserving_live_database() {
    let f = Fixture::new();
    f.fragment();
    let before = fs::read(f.database()).unwrap();
    assert!(
        f.audit()
            .compact_metadata_with_faults(&Stop(CompactionFaultPoint::JournalDurable))
            .is_err()
    );
    let active = f.store.join("metadata/metadata-compaction.json");
    let original_journal = fs::read(&active).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&original_journal).unwrap();
    let directory = PathBuf::from(record["report"]["backupDirectory"].as_str().unwrap());
    for path in [
        directory.join("compacted.sqlite3"),
        directory.join("before.sqlite3"),
        active.clone(),
    ] {
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"altered").unwrap();
        assert!(f.audit().resume_metadata_compaction().is_err());
        assert_eq!(fs::read(f.database()).unwrap(), before);
        assert!(scm_v1::open(&f.store).is_err());
        fs::write(&path, original).unwrap();
    }
    f.audit().resume_metadata_compaction().unwrap();
}

/// Flips one bit of a file of the compaction at `point`.
struct Alter<'a> {
    point: CompactionFaultPoint,
    fixture: &'a Fixture,
    backup_file: Option<&'static str>,
}
impl CompactionFaults for Alter<'_> {
    fn check(&self, point: CompactionFaultPoint) -> CompactionResult<()> {
        if point != self.point {
            return Ok(());
        }
        let path = match self.backup_file {
            None => self.fixture.database(),
            Some(name) => {
                let backups = self.fixture.store.join("metadata/repair-backups");
                let directory = fs::read_dir(backups)?.next().unwrap()?;
                directory.path().join(name)
            }
        };
        let mut bytes = fs::read(&path)?;
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        Ok(fs::write(path, bytes)?)
    }
}

#[test]
fn a_file_altered_after_its_check_stops_the_compaction() {
    for (point, backup_file) in [
        (CompactionFaultPoint::JournalDurable, Some("before.sqlite3")),
        (
            CompactionFaultPoint::JournalDurable,
            Some("compacted.sqlite3"),
        ),
        (CompactionFaultPoint::DatabasePublished, None),
    ] {
        let fixture = &Fixture::new();
        fixture.fragment();
        let before = fs::read(fixture.database()).unwrap();
        let faults = Alter {
            point,
            fixture,
            backup_file,
        };
        assert!(
            fixture
                .audit()
                .compact_metadata_with_faults(&faults)
                .is_err()
        );
        if backup_file.is_some() {
            assert_eq!(fs::read(fixture.database()).unwrap(), before);
        }
        // The journal still fences the Store, and no resume accepts the file.
        assert!(scm_v1::open(&fixture.store).is_err());
        assert!(fixture.audit().resume_metadata_compaction().is_err());
    }
}
