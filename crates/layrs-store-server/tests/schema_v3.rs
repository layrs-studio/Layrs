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

const TABLES: &[&str] = &[
    "schema_metadata",
    "stores",
    "deployments",
    "principals",
    "workspaces",
    "workspace_memberships",
    "spaces",
    "canonical_objects",
    "chunks",
    "file_manifests",
    "file_manifest_chunks",
    "canonical_object_edges",
    "space_object_availability",
    "steps",
    "step_parents",
    "space_steps",
    "step_observations",
    "products",
    "product_step_dependencies",
    "product_dependencies",
    "evidence_descriptors",
    "policy_sets",
    "policy_set_entries",
    "repository_views",
    "repository_view_layer_heads",
    "repository_view_markers",
    "repository_view_releases",
    "current_layer_heads_projection",
    "authorization_snapshots",
    "sync_transactions",
    "current_layer_definitions",
    "layer_definition_history",
    "repository_view_history",
    "policy_root_history",
    "space_events",
    "object_plans",
    "object_plan_items",
    "upload_capabilities",
    "fetch_plans",
    "fetch_plan_claims",
    "fetch_claim_objects",
    "fetch_capabilities",
    "object_leases",
];

/// Canonical row-lock order for final Sync V3 transactions.
///
/// Within each class, callers sort by the full primary key. Advisory locks or
/// application convenience must never invert this order.
const TRANSACTION_LOCK_ORDER: &[&str] = &[
    "principals.identity_and_revocation",
    "workspace_memberships",
    "spaces.authorization_and_roots",
    "policy_set_entries",
    "repository_view_history",
    "products.layer_definitions",
    "sync_transactions.idempotency",
    "space_object_availability",
];

fn schema_contract_checksum() -> String {
    let mut material = String::new();
    material.push_str(schema::SCHEMA_VERSION);
    material.push('\0');
    material.push_str(schema::PROTOCOL_VERSION);
    for table in TABLES {
        material.push('\0');
        material.push_str(table);
    }
    for lock in TRANSACTION_LOCK_ORDER {
        material.push('\0');
        material.push_str(lock);
    }
    format!("fnv1a64:{:016x}", fnv1a64(material.as_bytes()))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[test]
fn table_contract_exactly_matches_the_baseline() {
    let actual = created_tables();
    assert_eq!(actual, TABLES);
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
    assert_eq!(schema_contract_checksum(), schema::SCHEMA_CONTRACT_FNV1A64);
    assert!(schema::METADATA_PROBE_SQL.contains("WHERE singleton_id = 1"));
    assert!(schema::METADATA_PROBE_SQL.contains("actual_catalog_fingerprint"));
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
