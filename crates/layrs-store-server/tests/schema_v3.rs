#[path = "../src/v3/schema.rs"]
mod schema;

use std::collections::BTreeSet;

fn ddl_without_line_comments() -> String {
    schema::BASELINE_SQL
        .lines()
        .map(|line| line.split_once("--").map_or(line, |(sql, _)| sql))
        .collect::<Vec<_>>()
        .join("\n")
}

fn created_tables() -> Vec<String> {
    ddl_without_line_comments()
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("CREATE TABLE ")
                .and_then(|tail| tail.split_whitespace().next())
                .map(ToOwned::to_owned)
        })
        .collect()
}

#[test]
fn baseline_is_the_first_of_contiguous_migrations() {
    // Fresh-only applies to the baseline. Later native V3 extensions are
    // append-only migrations, never conversion of V1/V2 stores.
    let mut names: Vec<_> = std::fs::read_dir("migrations")
        .expect("migration directory")
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".sql"))
        .collect();
    names.sort();
    assert_eq!(
        names.first().map(String::as_str),
        Some(schema::BASELINE_MIGRATION)
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| name.contains("baseline"))
            .count(),
        1
    );
    for (index, name) in names.iter().enumerate() {
        assert!(
            name.starts_with(&format!("{:04}_", index + 1)),
            "noncontiguous native migration {name}"
        );
    }
}

#[test]
fn table_contract_exactly_matches_the_baseline() {
    let actual = created_tables();
    assert_eq!(actual, schema::TABLES);
    assert_eq!(actual.iter().collect::<BTreeSet<_>>().len(), actual.len());
    assert_eq!(actual.len(), 43);
}

#[test]
fn metadata_pins_schema_protocol_baseline_and_contract_checksum() {
    let sql = schema::BASELINE_SQL;
    assert!(sql.contains(schema::SCHEMA_VERSION));
    assert!(sql.contains(schema::PROTOCOL_VERSION));
    assert!(sql.contains(schema::BASELINE_MIGRATION));
    assert!(sql.contains(schema::SCHEMA_CONTRACT_FNV1A64));
    assert!(sql.contains("catalog_fingerprint"));
    assert!(sql.contains("layrs_schema_catalog_fingerprint()"));
    assert_eq!(
        schema::baseline_sql_checksum(),
        schema::BASELINE_SQL_FNV1A64
    );
    assert_eq!(
        schema::schema_contract_checksum(),
        schema::SCHEMA_CONTRACT_FNV1A64
    );
    assert!(schema::METADATA_PROBE_SQL.contains("WHERE singleton_id = 1"));
    assert!(schema::METADATA_PROBE_SQL.contains("actual_catalog_fingerprint"));
    assert_eq!(schema::TRANSACTION_LOCK_ORDER.len(), 8);
}

#[test]
fn metadata_probe_fails_closed_for_missing_legacy_and_future_versions() {
    assert_eq!(
        schema::verify_metadata(None),
        Err(schema::SchemaCompatibilityError::MissingMetadata)
    );

    let good = schema::SchemaMetadata {
        schema_version: schema::SCHEMA_VERSION,
        protocol_version: schema::PROTOCOL_VERSION,
        baseline_migration: schema::BASELINE_MIGRATION,
        schema_contract_checksum: schema::SCHEMA_CONTRACT_FNV1A64,
        catalog_fingerprint: schema::EXPECTED_CATALOG_FINGERPRINT,
        actual_catalog_fingerprint: schema::EXPECTED_CATALOG_FINGERPRINT,
    };
    assert_eq!(schema::verify_metadata(Some(good)), Ok(()));

    let legacy = schema::SchemaMetadata {
        schema_version: "layrs.server-store.v2",
        ..good
    };
    assert!(matches!(
        schema::verify_metadata(Some(legacy)),
        Err(schema::SchemaCompatibilityError::UnsupportedSchemaVersion { .. })
    ));

    let future = schema::SchemaMetadata {
        protocol_version: "layrs.sync.v4",
        ..good
    };
    assert!(matches!(
        schema::verify_metadata(Some(future)),
        Err(schema::SchemaCompatibilityError::UnsupportedProtocolVersion { .. })
    ));

    let drift = schema::SchemaMetadata {
        actual_catalog_fingerprint: "md5:00000000000000000000000000000000",
        ..good
    };
    assert!(matches!(
        schema::verify_metadata(Some(drift)),
        Err(schema::SchemaCompatibilityError::RuntimeCatalogFingerprintMismatch { .. })
    ));
}

#[test]
fn baseline_transaction_is_ordered_and_atomic() {
    let sql = ddl_without_line_comments();
    let begin = sql.find("BEGIN;").expect("BEGIN");
    let lock = sql.find("pg_advisory_xact_lock").expect("baseline lock");
    let metadata = sql.find("CREATE TABLE schema_metadata").expect("metadata");
    let commit = sql.rfind("COMMIT;").expect("COMMIT");
    assert!(begin < lock && lock < metadata && metadata < commit);
}
