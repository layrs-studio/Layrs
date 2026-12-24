use layrs_store_local::scm_v1::{REQUIRED_TABLES, SCHEMA_CHECKSUM, SCHEMA_SQL, schema_checksum};
use rusqlite::{Connection, params};

fn fresh() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .unwrap();
    connection.execute_batch(SCHEMA_SQL).unwrap();
    connection
}

fn table_sql(connection: &Connection, table: &str) -> String {
    connection
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = ?1",
            [table],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn the_schema_has_its_published_checksum_and_tables() {
    assert_eq!(schema_checksum(), SCHEMA_CHECKSUM);
    let connection = fresh();
    let mut statement = connection
        .prepare(
            "SELECT name FROM sqlite_schema \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .unwrap();
    let actual: Vec<String> = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let mut expected: Vec<String> = REQUIRED_TABLES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    expected.sort();
    assert_eq!(actual, expected);
}

#[test]
fn recovery_schema_exposes_only_native_states_and_fenced_resources() {
    let connection = fresh();
    let recovery_sql = table_sql(&connection, "recovery_operations");
    for state in ["pending", "prepared", "applying", "completed", "failed"] {
        assert!(recovery_sql.contains(&format!("'{state}'")));
    }
    for obsolete in [
        "metadata_committed",
        "finalized",
        "rolling_back",
        "rolled_back",
        "needs_repair",
    ] {
        assert!(!recovery_sql.contains(obsolete));
    }
    for column in [
        "idempotency_key",
        "request_digest",
        "evidence_json",
        "attempt_count",
        "owner_token",
    ] {
        assert!(recovery_sql.contains(column));
    }

    let lease_sql = table_sql(&connection, "materialization_leases");
    for column in [
        "worktree_id",
        "resource_key",
        "recovery_operation_id",
        "owner_token",
        "generation",
        "heartbeat_at_ms",
        "expires_at_ms",
        "released_at_ms",
    ] {
        assert!(lease_sql.contains(column));
    }
    assert!(lease_sql.contains("PRIMARY KEY (worktree_id, resource_key)"));
    assert!(lease_sql.contains("REFERENCES recovery_operations(recovery_operation_id)"));
}

/// One key per transaction id, a whole digest, and a receipt of a possible
/// length.
#[test]
fn a_replay_receipt_row_refuses_every_other_shape() {
    let connection = fresh();
    let insert = |key: &[u8], digest: &[u8], receipt: &[u8]| {
        connection.execute(
            "INSERT INTO applied_transactions VALUES (?1, ?2, ?3, 0)",
            params![key, digest, receipt],
        )
    };
    let uuid = b"\0transaction:6ccbc9ff-adb0-4197-9558-03206afcf1e5".as_slice();
    insert(b"\0transaction:named", &[1; 32], &[1; 14]).unwrap();
    insert(&[1; 17], &[1; 32], &[1; 50]).unwrap();
    for (key, digest, receipt) in [
        (b"\0transaction:named".as_slice(), 32, 14),
        (b"\0".as_slice(), 32, 14),
        (b"\0transaction:with space".as_slice(), 32, 14),
        (b"\x01short".as_slice(), 32, 14),
        (b"\x02transaction:named".as_slice(), 32, 14),
        (uuid, 32, 14),
        (b"\0transaction:other".as_slice(), 31, 14),
        (b"\0transaction:other".as_slice(), 32, 13),
        (b"\0transaction:other".as_slice(), 32, 51),
    ] {
        assert!(
            insert(key, &vec![1; digest], &vec![1; receipt]).is_err(),
            "{key:?} {digest} {receipt}"
        );
    }
}

#[test]
fn each_space_has_at_most_one_initialize_operation() {
    let connection = fresh();
    for space in ["space:one", "space:two"] {
        connection
            .execute("INSERT INTO spaces VALUES (?1, '{}', 0)", [space])
            .unwrap();
    }
    let insert = |space: &str, operation: &str| {
        connection.execute(
            "INSERT INTO space_initializers VALUES (?1, ?2)",
            [space, operation],
        )
    };
    insert("space:one", "operation:one").unwrap();
    assert!(insert("space:one", "operation:again").is_err());
    assert!(insert("space:two", "operation:one").is_err());
    assert!(insert("space:missing", "operation:missing").is_err());
    insert("space:two", "operation:two").unwrap();
}
