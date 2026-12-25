//! What the Store test suites share: roots, whole-tree snapshots, clean checks
//! and fault injectors.
#![allow(dead_code)] // Each suite uses its part of it.
use layrs_store_local::scm_v1::{
    CasFaultInjector, CasFaultPoint, FsckOptions, RecoveryFaultInjector, RecoveryFaultPoint,
    RepositoryFaultInjector, RepositoryFaultPoint, fsck_existing,
};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// How the roots of this suite are named.
const ROOT_PREFIX: &str = concat!("layrs-", env!("CARGO_CRATE_NAME"), "-");

/// A temporary path nothing uses yet. The clock alone can repeat in parallel
/// tests (100 ns ticks on Windows): the counter cannot.
pub fn unique_root(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "{ROOT_PREFIX}{label}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Removes a `unique_root`; fails while something still holds a file of it.
pub fn cleanup(root: &Path) {
    assert_eq!(root.parent(), Some(std::env::temp_dir().as_path()));
    assert!(
        root.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(ROOT_PREFIX))
    );
    fs::remove_dir_all(root).unwrap();
}

/// A `unique_root` removed with the test, but kept when it fails.
pub struct TestRoot(pub PathBuf);

impl TestRoot {
    pub fn new(label: &str) -> Self {
        Self(unique_root(label))
    }

    /// With the directory itself created.
    pub fn created(label: &str) -> Self {
        let root = Self::new(label);
        fs::create_dir(&root.0).unwrap();
        root
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn database(&self) -> PathBuf {
        self.0.join("metadata").join("layrs.sqlite3")
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

/// Leaves half-empty pages in the metadata database. Free ones go back at each
/// commit (`auto_vacuum = FULL`); only a rewrite reclaims these. Their rows
/// name nothing in the Store: `remove_fragments` before an fsck.
pub fn fragment_metadata(root: &Path) {
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    connection
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<9999)
             INSERT INTO history_identities SELECT 'actor', printf('actor:%05d', i) FROM n;
             DELETE FROM history_identities WHERE CAST(substr(identity_id, 7) AS INTEGER) % 2;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
}

pub fn remove_fragments(root: &Path) {
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    connection
        .execute_batch("DELETE FROM history_identities WHERE identity_id GLOB 'actor:[0-9]*'")
        .unwrap();
}

pub fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Every entry below `root` with its bytes, never following a link.
pub type Snapshot = BTreeMap<PathBuf, Vec<u8>>;

pub fn snapshot(root: &Path) -> Snapshot {
    fn visit(root: &Path, directory: &Path, result: &mut Snapshot) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.is_dir() {
                result.insert(relative, b"<directory>".to_vec());
                visit(root, &path, result);
            } else if metadata.is_file() {
                result.insert(relative, fs::read(path).unwrap());
            } else {
                result.insert(relative, b"<special>".to_vec());
            }
        }
    }
    let mut result = BTreeMap::new();
    visit(root, root, &mut result);
    result
}

pub fn assert_snapshot_eq(actual: &Snapshot, expected: &Snapshot) {
    assert_eq!(
        actual.keys().collect::<Vec<_>>(),
        expected.keys().collect::<Vec<_>>()
    );
    for (path, expected_bytes) in expected {
        assert_eq!(
            &actual[path],
            expected_bytes,
            "filesystem bytes changed at {}",
            path.display()
        );
    }
}

pub fn assert_fsck_clean(root: &Path) {
    let report = fsck_existing(root, FsckOptions::default()).unwrap();
    assert!(report.is_clean(), "{:#?}", report.findings);
}

/// SQLite finds the database sound, and fsck the whole Store.
pub fn assert_clean(root: &Path) {
    let connection = Connection::open(root.join("metadata/layrs.sqlite3")).unwrap();
    assert_eq!(
        connection
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap(),
        "ok"
    );
    let foreign_keys: i64 = connection
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(foreign_keys, 0);
    drop(connection);
    assert_fsck_clean(root);
}

/// Fails chosen passages through one fault point, counted from 1.
pub struct FailAt<P> {
    point: P,
    failing: RangeInclusive<u64>,
    passed: AtomicU64,
}

impl<P: Copy + Debug + PartialEq> FailAt<P> {
    pub fn passages(point: P, failing: RangeInclusive<u64>) -> Self {
        Self {
            point,
            failing,
            passed: AtomicU64::new(0),
        }
    }

    pub fn always(point: P) -> Self {
        Self::passages(point, 1..=u64::MAX)
    }

    pub fn once(point: P) -> Self {
        Self::passages(point, 1..=1)
    }

    fn pass(&self, point: P) -> Result<(), String> {
        if point == self.point
            && self
                .failing
                .contains(&(self.passed.fetch_add(1, Ordering::SeqCst) + 1))
        {
            return Err(format!("injected at {point:?}"));
        }
        Ok(())
    }
}

impl CasFaultInjector for FailAt<CasFaultPoint> {
    fn check(&self, point: CasFaultPoint) -> Result<(), String> {
        self.pass(point)
    }
}

impl RepositoryFaultInjector for FailAt<RepositoryFaultPoint> {
    fn check(&self, point: RepositoryFaultPoint) -> Result<(), String> {
        self.pass(point)
    }
}

impl RecoveryFaultInjector for FailAt<RecoveryFaultPoint> {
    fn check(&self, point: RecoveryFaultPoint) -> Result<(), String> {
        self.pass(point)
    }
}
