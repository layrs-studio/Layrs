use super::change_index::{Presence, Stored, delete, presence};
use super::*;

/// A Store folder, removed when the test ends.
struct Store(PathBuf);

impl Drop for Store {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Store {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "layrs-derived-{}-{}-{}",
            std::process::id(),
            super::super::change_index::now(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("metadata")).unwrap();
        Self(root)
    }

    /// A Store whose cache holds `value` under "w".
    fn holding(value: &[u8]) -> Self {
        let store = Self::new();
        store.put(value).unwrap();
        store
    }

    fn put(&self, value: &[u8]) -> io::Result<()> {
        change_index::put(&self.0, &[("w", value)])
    }

    fn get(&self, max_bytes: u64) -> Stored {
        change_index::get(&self.0, "w", max_bytes)
    }

    fn holds(&self, value: &[u8]) -> bool {
        matches!(self.get(1 << 20), Stored::Present(bytes) if bytes == value)
    }

    fn malformed(&self) -> bool {
        matches!(self.get(1 << 20), Stored::Malformed)
    }

    fn present(&self) -> bool {
        matches!(presence(&self.0, "w"), Presence::Present)
    }

    fn database(&self) -> PathBuf {
        path(&self.0)
    }

    fn beside(&self, suffix: &str) -> PathBuf {
        self.0.join("metadata").join(format!("{FILE}{suffix}"))
    }

    /// Runs `sql` as another program would.
    fn tamper(&self, sql: &str) {
        let foreign = Connection::open(self.database()).unwrap();
        foreign.execute_batch(sql).unwrap();
    }
}

/// Values are zstd frames: a frame declaring more than the reader's
/// bound is never inflated, and bytes that are not a frame are a
/// malformed value.
#[test]
fn values_are_compressed_and_bounded_before_they_are_inflated() {
    let value = vec![7_u8; 100_000];
    let store = Store::holding(&value);
    let stored: Vec<u8> = Connection::open(store.database())
        .unwrap()
        .query_row(
            "SELECT bytes FROM change_index WHERE worktree = 'w'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(stored.len() < 1_000, "{}", stored.len());
    assert!(matches!(store.get(100_000), Stored::Present(bytes) if bytes == value));
    assert!(matches!(store.get(99_999), Stored::Malformed));
    store.tamper("UPDATE change_index SET bytes = x'00010203' WHERE worktree = 'w'");
    assert!(store.malformed());
}

#[test]
fn values_round_trip_until_they_are_deleted() {
    let store = Store::new();
    assert!(matches!(store.get(1 << 20), Stored::Missing));
    store.put(b"index").unwrap();
    assert!(store.present());
    assert!(store.holds(b"index"));
    // Larger than allowed: malformed, never truncated.
    assert!(matches!(store.get(4), Stored::Malformed));
    // No file besides the database is ever written.
    assert!(!store.beside("-journal").exists());
    delete(&store.0, "w");
    assert!(!store.present());
}

#[test]
fn projections_are_listed_by_recency_with_their_bases() {
    let store = Store::new();
    let projections = Projections::open(&store.0, Access::Create).unwrap();
    let seq_of = |root: &str| {
        let rows = projections.rows();
        rows.iter().find(|row| row.root == root).unwrap().seq
    };
    projections.insert("a", None, false, b"complete a").unwrap();
    projections
        .insert("b", Some(("a", seq_of("a"))), false, b"delta b")
        .unwrap();
    assert!(projections.touch("a"));
    assert!(!projections.touch("missing"));
    assert_eq!(
        projections
            .rows()
            .iter()
            .map(|row| (row.root.as_str(), row.base.as_deref()))
            .collect::<Vec<_>>(),
        [("a", None), ("b", Some("a"))]
    );
    let newest_a = Some(("a".into(), seq_of("a"), b"complete a".to_vec()));
    assert_eq!(projections.newest_complete(1 << 20, false), newest_a);
    // A complete projection naming files by position is no base for a
    // caller without positions.
    projections.insert("p", None, true, b"complete p").unwrap();
    assert_eq!(projections.newest_complete(1 << 20, false), newest_a);
    assert_eq!(
        projections.newest_complete(1 << 20, true),
        Some(("p".into(), seq_of("p"), b"complete p".to_vec()))
    );
    projections.remove("p");
    projections.remove("a");
    assert_eq!(projections.count(), 1);
}

/// A database with another schema (here a view that would never finish) is
/// never queried, and garbage is never opened: a writer replaces both.
#[test]
fn a_foreign_database_is_replaced_by_the_next_write() {
    let store = Store::holding(b"index");
    store.tamper(
        "DROP TABLE change_index; CREATE VIEW change_index (worktree, bytes) AS \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) \
         SELECT 'w', x'00' FROM n",
    );
    assert!(Projections::open(&store.0, Access::Write).is_none());
    assert!(store.malformed());
    store.put(b"again").unwrap();
    assert!(store.holds(b"again"));
    // A value that is not a blob is refused by the statement that reads it.
    store.tamper("UPDATE change_index SET bytes = 'text' WHERE worktree = 'w'");
    assert!(store.malformed());
    fs::write(store.database(), b"not a database at all, not even close").unwrap();
    assert!(!store.present());
    store.put(b"third").unwrap();
    assert!(store.present());
}

/// An empty database (another process creating it) is initialized in place;
/// one of a newer version of this cache is kept, unread.
#[test]
fn an_empty_database_is_initialized_and_a_newer_one_is_kept() {
    let store = Store::new();
    fs::write(store.database(), b"").unwrap();
    store.put(b"index").unwrap();
    assert!(store.holds(b"index"));
    store.tamper(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1));
    let newer = fs::read(store.database()).unwrap();
    assert!(store.put(b"next").is_err());
    assert!(matches!(store.get(1 << 20), Stored::Unreadable));
    assert_eq!(fs::read(store.database()).unwrap(), newer);
}

/// A journal, or an empty WAL (which would switch SQLite to WAL mode) with its
/// shared-memory file, planted beside the database and linked to a file
/// outside: never seen, replayed or written.
#[test]
fn files_beside_the_database_are_never_seen_or_written() {
    let store = Store::holding(b"index");
    let outside = store.0.join("outside.txt");
    fs::write(&outside, vec![0xd9_u8; 4096]).unwrap();
    fs::hard_link(&outside, store.beside("-journal")).unwrap();
    assert!(store.holds(b"index"));
    store.put(b"journal").unwrap();
    assert_eq!(fs::read(&outside).unwrap(), vec![0xd9_u8; 4096]);
    fs::remove_file(store.beside("-journal")).unwrap();

    fs::write(store.beside("-wal"), b"").unwrap();
    fs::write(&outside, b"").unwrap();
    fs::hard_link(&outside, store.beside("-shm")).unwrap();
    assert!(store.holds(b"journal"));
    store.put(b"wal").unwrap();
    assert!(store.holds(b"wal"));
    assert_eq!(fs::read(&outside).unwrap(), b"");
    assert_eq!(fs::read(store.beside("-wal")).unwrap(), b"");
}

/// A database file with another link (a hard-link backup, or one planted) is
/// read, never written: a writer takes the name back and starts a fresh
/// database; the other link keeps its bytes.
#[test]
fn a_database_with_another_link_is_read_but_never_written() {
    let store = Store::holding(b"index");
    let elsewhere = store.0.join("elsewhere.sqlite3");
    fs::hard_link(store.database(), &elsewhere).unwrap();
    let before = fs::read(&elsewhere).unwrap();
    assert!(store.holds(b"index"));
    store.put(b"linked").unwrap();
    assert_eq!(fs::read(&elsewhere).unwrap(), before);
    assert!(store.holds(b"linked"));
}
