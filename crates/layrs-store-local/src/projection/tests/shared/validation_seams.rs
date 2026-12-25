//! Narrow preparation seams: parsed data and schema/identity checks alone never
//! grant filesystem, history, or readiness authority.
use super::*;

fn assert_invalid<T>(result: Result<T>, expected: &str) {
    match result {
        Err(ProjectionStoreError::Invalid(message)) => {
            assert!(
                message.contains(expected),
                "expected {expected}, got {message}"
            );
        }
        Err(error) => panic!("expected {expected}, got {error}"),
        Ok(_) => panic!("expected {expected}, validation succeeded"),
    }
}

fn canonical_marker_fixture() -> Vec<u8> {
    // Pure parse data: no directory is created or authenticated for these IDs.
    layrs_core::scm::canonical_json(&serde_json::json!({
        "schemaVersion": "layrs.projection-store-format.v1",
        "magic": "LAYRS_NATIVE_STORE",
        "formatVersion": 3,
        "minReaderVersion": 3,
        "identity": identity(),
        "checkoutRoot": "unopened-parser-fixture",
        "checkoutIdentity": "fs:v1:0000000000000001:0000000000000002",
        "storeIdentity": "fs:v1:0000000000000001:0000000000000003",
        "metadataIdentity": "fs:v1:0000000000000001:0000000000000004",
        "initialSnapshotDigest": "0".repeat(64),
    }))
    .unwrap()
}

fn db_path(store: &ProjectionStore) -> PathBuf {
    store
        .marker
        .metadata_path(store.checkout_root())
        .join("projection.sqlite3")
}

fn assert_unchanged(path: &Path, before: &[u8]) {
    let after = fs::read(path).unwrap();
    assert!(
        before == after,
        "{} changed: {}:{} -> {}:{}",
        path.display(),
        before.len(),
        blake3::hash(before),
        after.len(),
        blake3::hash(&after)
    );
}

#[test]
fn pure_marker_parser_accepts_canonical_data_at_exact_bound_without_io_authority() {
    let bytes = canonical_marker_fixture();
    let mut marker = format::parse_marker_bytes(&bytes).unwrap();
    assert_eq!(marker.identity, identity());
    assert_eq!(marker.bytes().unwrap(), bytes);
    // The parser intentionally does not interpret or open the root. Oversized
    // path data remains subject to later filesystem binding requirements.
    marker.checkout_root.clear();
    let overhead = marker.bytes().unwrap().len();
    marker.checkout_root = "x".repeat(64 * 1024 - overhead);
    let bounded = marker.bytes().unwrap();
    assert_eq!(bounded.len(), 64 * 1024);
    assert_eq!(format::parse_marker_bytes(&bounded).unwrap(), marker);
    marker.checkout_root.push('x');
    let oversized = marker.bytes().unwrap();
    assert_eq!(oversized.len(), 64 * 1024 + 1);
    assert_invalid(
        format::parse_marker_bytes(&oversized),
        "projection FORMAT too large",
    );
    // Size rejection precedes JSON parsing, even for oversized malformed input.
    assert_invalid(
        format::parse_marker_bytes(&vec![0xff; 64 * 1024 + 1]),
        "projection FORMAT too large",
    );
}

#[test]
fn pure_marker_parser_preserves_canonical_semantic_and_serde_refusals() {
    let bytes = canonical_marker_fixture();
    let mut spaced = bytes.clone();
    spaced.push(b'\n');
    assert_invalid(
        format::parse_marker_bytes(&spaced),
        "projection FORMAT is not canonical",
    );
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_invalid(
        format::parse_marker_bytes(&serde_json::to_vec_pretty(&value).unwrap()),
        "projection FORMAT is not canonical",
    );
    let mut changed = value.clone();
    changed["minReaderVersion"] = serde_json::json!(99);
    assert_invalid(
        format::parse_marker_bytes(&layrs_core::scm::canonical_json(&changed).unwrap()),
        "unsupported projection FORMAT",
    );
    let mut changed = value.clone();
    changed["identity"]["origin"] = serde_json::json!("https://example.test/path");
    assert_invalid(
        format::parse_marker_bytes(&layrs_core::scm::canonical_json(&changed).unwrap()),
        "exact origin",
    );
    let mut changed = value;
    changed["unexpected"] = serde_json::json!(true);
    assert_invalid(
        format::parse_marker_bytes(&layrs_core::scm::canonical_json(&changed).unwrap()),
        "unknown field",
    );
    let mut duplicate = br#"{"magic":"LAYRS_NATIVE_STORE","#.to_vec();
    duplicate.extend_from_slice(&bytes[1..]);
    assert_invalid(format::parse_marker_bytes(&duplicate), "duplicate field");
    for malformed in [b"".as_slice(), b"{", b"null", &[0xff]] {
        assert!(format::parse_marker_bytes(malformed).is_err());
    }
}

#[test]
fn marker_reader_keeps_existing_size_and_canonical_errors() {
    let f = Fixture::new();
    let store =
        ProjectionStore::create_selected(&f.0, identity(), snapshot(), ProjectionSelection::All)
            .unwrap();
    let path = store.checkout_root().join(".layrs/FORMAT");
    let bytes = fs::read(&path).unwrap();
    assert_eq!(
        format::parse_marker_bytes(&bytes).unwrap(),
        format::read_marker(store.checkout_root()).unwrap()
    );
    let mut spaced = bytes;
    spaced.push(b'\n');
    fs::write(&path, &spaced).unwrap();
    assert_invalid(
        format::read_marker(store.checkout_root()),
        "projection FORMAT is not canonical",
    );
    fs::write(&path, vec![b'x'; 64 * 1024 + 1]).unwrap();
    assert_invalid(
        format::read_marker(store.checkout_root()),
        "projection FORMAT too large",
    );
}

fn valid_readonly_prefix(store: &ProjectionStore) {
    let path = db_path(store);
    let before = fs::read(&path).unwrap();
    let c = database::connect(&path, false).unwrap();
    assert_eq!(
        c.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))
            .unwrap(),
        database::SCHEMA_VERSION
    );
    database::validate_schema_identity(&c, &store.marker).unwrap();
    database::validate(&c, &store.marker).unwrap();
    assert_eq!(
        format::parse_marker_bytes(&store.marker.bytes().unwrap()).unwrap(),
        store.marker
    );
    drop(c);
    assert_unchanged(&path, &before);
}

#[test]
fn schema_identity_prefix_accepts_a_checkout_alone_and_a_member_without_writes() {
    let alone_fixture = Fixture::new();
    let alone = ProjectionStore::create_selected(
        &alone_fixture.0,
        identity(),
        snapshot(),
        ProjectionSelection::All,
    )
    .unwrap();
    valid_readonly_prefix(&alone);
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "schema-prefix", false);
    valid_readonly_prefix(&store);
}

#[test]
fn schema_identity_prefix_preserves_fingerprint_and_schema_budgets() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "schema-refusals", false);
    let mut c = database::connect(&db_path(&store), true).unwrap();
    for mutation in ["fingerprint", "schema-count", "schema-bytes"] {
        let tx = c.transaction().unwrap();
        match mutation {
            "fingerprint" => tx
                .execute_batch("CREATE TABLE unexpected(value BLOB) STRICT;")
                .unwrap(),
            "schema-count" => {
                for number in 0..65 {
                    tx.execute_batch(&format!("CREATE TABLE extra_{number}(value BLOB) STRICT;"))
                        .unwrap();
                }
            }
            "schema-bytes" => tx
                .execute_batch(&format!(
                    "CREATE TABLE extra_large(value TEXT DEFAULT '{}') STRICT;",
                    "x".repeat(64 * 1024)
                ))
                .unwrap(),
            _ => unreachable!(),
        }
        let expected = if mutation.starts_with("schema-") {
            "projection schema exceeds validation budget"
        } else {
            "projection schema mismatch: the private database is incomplete or altered"
        };
        let changes: u64 = tx
            .query_row("SELECT total_changes()", [], |r| r.get(0))
            .unwrap();
        assert_invalid(
            database::validate_schema_identity(&tx, &store.marker),
            expected,
        );
        assert_invalid(database::validate(&tx, &store.marker), expected);
        assert_eq!(
            tx.query_row("SELECT total_changes()", [], |r| r.get::<_, u64>(0))
                .unwrap(),
            changes
        );
        tx.rollback().unwrap();
        database::validate(&c, &store.marker).unwrap();
    }
}

#[test]
fn schema_identity_prefix_refuses_other_private_bindings_and_oversized_identity() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "identity-prefix", false);
    let path = db_path(&store);
    let before = fs::read(&path).unwrap();
    let c = database::connect(&path, false).unwrap();
    for native_binding_only in [false, true] {
        let mut other = store.marker.clone();
        if native_binding_only {
            other.metadata_identity.push_str("-different-object");
            assert_eq!(other.identity, store.marker.identity);
        } else {
            other.identity.worktree_id = WorktreeId::parse("worktree:other").unwrap();
        }
        assert_invalid(
            database::validate_schema_identity(&c, &other),
            "projection identity differs from FORMAT",
        );
        assert_invalid(
            database::validate(&c, &other),
            "projection identity differs from FORMAT",
        );
    }
    drop(c);
    assert_unchanged(&path, &before);
    let mut c = database::connect(&path, true).unwrap();
    let tx = c.transaction().unwrap();
    tx.execute(
        "UPDATE projection_meta SET identity=?1 WHERE singleton=1",
        [vec![b'x'; 64 * 1024 + 1]],
    )
    .unwrap();
    assert_invalid(
        database::validate_schema_identity(&tx, &store.marker),
        "projection identity exceeds limit",
    );
    assert_invalid(
        database::validate(&tx, &store.marker),
        "projection identity exceeds limit",
    );
    tx.rollback().unwrap();
    database::validate(&c, &store.marker).unwrap();
}

#[test]
fn schema_identity_prefix_ignores_data_that_complete_validation_checks_in_order() {
    let f = Fixture::new();
    let family = family(&f);
    let store = member(&f, &family, "validation-order", false);
    let mut c = database::connect(&db_path(&store), true).unwrap();
    // Deliberately introduce an FK failure to test validation ordering. This
    // test-only connection never commits the altered rows.
    c.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
    let tx = c.transaction().unwrap();
    let initial = store.marker.initial_snapshot_digest.clone();
    let selection_digest: String = tx
        .query_row(
            "SELECT digest FROM projection_selections WHERE generation=0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let bad = "f".repeat(64);
    for table in ["projection_snapshots", "projection_selections"] {
        tx.execute(
            &format!("UPDATE {table} SET digest=?1 WHERE generation=0"),
            [&bad],
        )
        .unwrap();
    }
    tx.execute(
        "UPDATE projection_head SET generation=999 WHERE singleton=1",
        [],
    )
    .unwrap();
    database::validate_schema_identity(&tx, &store.marker).unwrap();
    for (expected, repair, value) in [
        (
            "initial projection differs from FORMAT",
            "UPDATE projection_snapshots SET digest=?1 WHERE generation=0",
            initial.as_str(),
        ),
        (
            "selection digest mismatch",
            "UPDATE projection_selections SET digest=?1 WHERE generation=0",
            &selection_digest,
        ),
        (
            "projection foreign key corruption",
            "UPDATE projection_head SET generation=CAST(?1 AS INTEGER) WHERE singleton=1",
            "0",
        ),
    ] {
        assert_invalid(database::validate(&tx, &store.marker), expected);
        tx.execute(repair, [value]).unwrap();
    }
    database::validate(&tx, &store.marker).unwrap();
    tx.rollback().unwrap();
}
