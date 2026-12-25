use super::super::{init, open_exclusive, plant_records};
use super::*;
use layrs_core::scm::{FileId, Metadata, Space, SpaceId, StoreId, Timestamp, Worktree};
use layrs_store::scm::{EntityRecord, TransactionId, WriteBatch};
use std::path::PathBuf;

/// A Store with the Worktrees `worktree:one` and `worktree:two`.
struct Root(PathBuf);

impl Root {
    fn new(label: &str) -> Self {
        let root = Self(
            std::env::temp_dir().join(format!("layrs-recovery-{label}-{}", std::process::id())),
        );
        let store_id = StoreId::parse("store:recovery").unwrap();
        drop(init(&root.0, store_id.clone()).unwrap());
        let created = Timestamp::parse("2026-07-19T00:00:00Z").unwrap();
        let space = Space::new(
            SpaceId::parse("space:recovery").unwrap(),
            "Recovery",
            created.clone(),
            Metadata::empty(),
        )
        .unwrap();
        let worktree = |name: &str| {
            EntityRecord::Worktree(
                Worktree::new(
                    WorktreeId::parse(format!("worktree:{name}")).unwrap(),
                    store_id.clone(),
                    space.id().clone(),
                    OperationId::parse("operation:old").unwrap(),
                    format!("/checkout/{name}"),
                    format!("identity:{name}"),
                    created.clone(),
                    Metadata::empty(),
                )
                .unwrap(),
            )
        };
        let batch = WriteBatch::new(
            TransactionId::new("transaction:recovery").unwrap(),
            vec![],
            vec![
                EntityRecord::Space(space.clone()),
                worktree("one"),
                worktree("two"),
            ],
            vec![],
            vec![],
        )
        .unwrap();
        plant_records(&root.0, &batch).unwrap();
        root
    }

    /// One session of the journal: what it committed is on disk after it.
    fn journal<T>(&self, work: impl FnOnce(&mut NativeRecovery<'_>) -> T) -> T {
        let mut store = open_exclusive(&self.0).unwrap();
        work(&mut NativeRecovery::new(&mut store).unwrap())
    }

    fn sql(&self) -> Connection {
        Connection::open(self.0.join("metadata/layrs.sqlite3")).unwrap()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plan(id: &str, worktree: &str) -> RecoveryPlan {
    let path = |name: &str, evidence| RecoveryPath {
        path: name.into(),
        evidence,
    };
    RecoveryPlan {
        id: RecoveryId::parse(format!("recovery:{id}")).unwrap(),
        worktree_id: WorktreeId::parse(format!("worktree:{worktree}")).unwrap(),
        batch_digest: "blake3:batch".into(),
        old_operation: OperationId::parse("operation:old").unwrap(),
        new_operation: OperationId::parse("operation:new").unwrap(),
        checkout_root: format!("/checkout/{worktree}"),
        filesystem_identity: format!("identity:{worktree}"),
        attempt_folder: Some(format!("attempt-{id}")),
        paths: vec![
            path(
                "link",
                PathEvidence {
                    before: Some(CheckoutProjectionContent::Symlink {
                        target: "src/main.rs".into(),
                    }),
                    after: None,
                    staged: None,
                },
            ),
            path(
                "src/main.rs",
                PathEvidence {
                    before: None,
                    after: Some(CheckoutProjectionContent::File {
                        file_id: FileId::from_bytes(b"fn main() {}"),
                        byte_length: 12,
                        executable: true,
                    }),
                    staged: Some(StagedFile {
                        identity: "file:7".into(),
                        length: 12,
                        modified: Some(1_784_419_200_123_456_789),
                    }),
                },
            ),
        ],
    }
}

fn fenced<T: fmt::Debug>(result: RecoveryResult<T>) -> bool {
    matches!(result, Err(RecoveryError::Fenced(_)))
}

#[test]
fn a_journal_is_read_back_whole_until_it_completes() {
    let root = Root::new("whole");
    let plan = plan("whole", "one");
    let worktree = &plan.worktree_id;
    let unfinished = || root.journal(|journal| journal.unfinished(worktree).unwrap());
    assert_eq!(unfinished(), None);
    root.journal(|journal| journal.create(&plan, 10).unwrap());
    let mut record = RecoveryRecord {
        plan: plan.clone(),
        owner: None,
    };
    assert_eq!(unfinished().as_ref(), Some(&record));
    let lease = root.journal(|journal| journal.claim(&plan.id, "owner", 20).unwrap());
    record.owner = Some("owner".into());
    assert_eq!(unfinished().as_ref(), Some(&record));
    root.journal(|journal| journal.complete(&lease, 30).unwrap());
    assert_eq!(unfinished(), None);
    // The journal stays; its paths do not.
    let (journals, paths): (u64, u64) = root
        .sql()
        .query_row(
            "SELECT (SELECT count(*) FROM recovery_journals WHERE state='completed'),
                    (SELECT count(*) FROM recovery_paths)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((journals, paths), (1, 0));
    assert!(fenced(
        root.journal(|journal| { journal.claim(&plan.id, "owner", 40) })
    ));
}

#[test]
fn a_worktree_has_one_unfinished_journal() {
    let root = Root::new("one");
    root.journal(|journal| {
        let lease = journal
            .create_and_claim(&plan("first", "one"), "owner", 10)
            .unwrap();
        assert!(journal.create(&plan("second", "one"), 11).is_err());
        journal.create(&plan("other", "two"), 11).unwrap();
        journal.complete(&lease, 12).unwrap();
        journal.create(&plan("second", "one"), 13).unwrap();
    });
}

#[test]
fn a_live_lease_fences_every_other_owner_and_a_claim_every_earlier_lease() {
    let root = Root::new("fence");
    root.journal(|journal| {
        let plan = plan("fence", "one");
        let first = journal.create_and_claim(&plan, "owner", 0).unwrap();
        assert_eq!((first.generation, first.expires_at_ms), (1, LEASE_MS));
        assert!(fenced(journal.claim(&plan.id, "other", LEASE_MS - 1)));
        // An expired lease is over, even when nobody took it.
        assert!(fenced(journal.renew(&first, LEASE_MS)));
        assert!(fenced(journal.complete(&first, LEASE_MS)));
        let second = journal.claim(&plan.id, "other", LEASE_MS).unwrap();
        assert_eq!(second.generation, 2);
        // The owner's name alone gives no right: its generation does.
        let third = journal.claim(&plan.id, "other", LEASE_MS + 1).unwrap();
        assert_eq!(third.generation, 3);
        for stale in [&first, &second] {
            assert!(fenced(journal.renew(stale, LEASE_MS + 2)));
            assert!(fenced(journal.complete(stale, LEASE_MS + 2)));
        }
        let renewed = journal.renew(&third, LEASE_MS + 2).unwrap();
        assert_eq!(renewed.expires_at_ms, 2 * LEASE_MS + 2);
        journal.complete(&renewed, LEASE_MS + 3).unwrap();
    });
}

#[test]
fn a_clock_set_back_neither_ends_nor_shortens_a_lease() {
    let root = Root::new("clock");
    root.journal(|journal| {
        let lease = journal
            .create_and_claim(&plan("clock", "one"), "owner", 1_000)
            .unwrap();
        let renewed = journal.renew(&lease, 10).unwrap();
        assert_eq!(renewed.expires_at_ms, lease.expires_at_ms);
        assert!(fenced(journal.claim(&lease.recovery_id, "other", 10)));
        journal.complete(&renewed, 10).unwrap();
    });
}

/// The metadata batch of a checkout write completes its journal in its own
/// transaction.
#[test]
fn a_completion_commits_or_rolls_back_with_its_batch() {
    let root = Root::new("batch");
    let plan = plan("batch", "one");
    let lease = root.journal(|journal| journal.create_and_claim(&plan, "owner", 0).unwrap());
    let connection = root.sql();
    let pending = || is_unfinished(&connection, &plan.worktree_id).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(fenced(complete(&connection, &lease, LEASE_MS)));
    complete(&connection, &lease, 1).unwrap();
    assert!(!pending());
    connection.execute_batch("ROLLBACK").unwrap();
    assert!(pending());
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    complete(&connection, &lease, 1).unwrap();
    connection.execute_batch("COMMIT").unwrap();
    assert!(!pending());
}

#[test]
fn a_lease_is_extended_only_for_the_batch_of_its_journal() {
    let root = Root::new("extend");
    let plan = plan("extend", "one");
    let lease = root.journal(|journal| journal.create_and_claim(&plan, "owner", 0).unwrap());
    let connection = root.sql();
    let extend = |lease: &RecoveryLease, worktree: &str, digest: &str, locked_at_ms| {
        let worktree = WorktreeId::parse(worktree).unwrap();
        extend_for_batch(&connection, lease, &worktree, digest, locked_at_ms, 50).unwrap()
    };
    let stale = RecoveryLease {
        generation: 0,
        ..lease.clone()
    };
    assert!(!extend(&stale, "worktree:one", "blake3:batch", 1));
    assert!(!extend(&lease, "worktree:two", "blake3:batch", 1));
    assert!(!extend(&lease, "worktree:one", "blake3:other", 1));
    assert!(!extend(&lease, "worktree:one", "blake3:batch", LEASE_MS));
    assert!(extend(&lease, "worktree:one", "blake3:batch", 1));
    assert!(fenced(complete(&connection, &lease, LEASE_MS + 50)));
    complete(&connection, &lease, LEASE_MS + 49).unwrap();
}

#[test]
fn a_recovery_id_is_a_short_ascii_token() {
    assert!(RecoveryId::parse("recovery:blake3:00:attempt:1").is_ok());
    for invalid in ["operation:one", "recovery:a b", "recovery:é"] {
        assert!(RecoveryId::parse(invalid).is_err(), "{invalid}");
    }
    assert!(RecoveryId::parse(format!("recovery:{}", "a".repeat(247))).is_err());
}

/// Only a session that ends with a checked checkpoint writes with NORMAL; the
/// journal's own, like every other writer, flushes at each commit.
#[test]
fn only_checked_sessions_write_with_normal_synchronous() {
    let root = Root::new("synchronous");
    let synchronous = |connection: &Connection| -> u32 {
        connection
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .unwrap()
    };
    let mut store = open_exclusive(&root.0).unwrap();
    assert_eq!(synchronous(&store.begin_write_connection().unwrap()), 2);
    assert_eq!(synchronous(&store.begin_session_writer().unwrap()), 1);
    let recovery = NativeRecovery::new(&mut store).unwrap();
    assert_eq!(synchronous(&recovery.connection), 2);
}
