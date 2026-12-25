//! The immutable SQLite baseline of the native SCM Store.
//!
//! This is deliberately not a migration chain. A database either has this
//! exact baseline or is refused; changing it requires a new schema version.
//! Any future conversion must be explicit and offline, outside this module.
//!
//! SQLite holds what changes and what must be answered beside an unreadable
//! pack. Immutable objects and history are pack records, admitted per Space
//! by the pack bitmaps, and have no row of their own.

pub const SCHEMA_MAGIC: &str = "layrs.native-scm.sqlite";
pub const SCHEMA_VERSION: u32 = 4;
pub const BASELINE_NAME: &str = "native_scm_v4_baseline";

/// BLAKE3 of [`SCHEMA_SQL`] exactly as embedded in the binary.
pub const SCHEMA_CHECKSUM: &str =
    "fd144e289812cbae13a1d045074f128b33ddedac24cb9cc2eb4b65c3d8315ebf";

/// BLAKE3 fingerprint of ordered non-internal `sqlite_schema` rows produced
/// by the baseline, including tables and explicit indexes.
pub const SCHEMA_FINGERPRINT: &str =
    "388ee4a986a8c576c96684e51c18bb0119d73445fb8b4a87eeff5844ef4cf82e";

/// The statements that create a fresh database.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// SQLite page size of a fresh database: its ~50 nearly empty tables and
/// indexes would cost 4 KiB each with SQLite's default.
pub const PAGE_SIZE: u32 = 1024;

pub const REQUIRED_TABLES: &[&str] = &[
    "meta",
    "migrations",
    "applied_transactions",
    "stores",
    "spaces",
    "layers",
    "layer_parents",
    "products",
    "cas_packs",
    "cas_pack_inline",
    "cas_pack_keys",
    "space_pack_admissions",
    "loose_objects",
    "space_loose_admissions",
    "worktrees",
    "markers",
    "marker_proofs",
    "releases",
    "release_proofs",
    "release_publications",
    "current_repository_views",
    "operation_heads",
    "recovery_operations",
    "recovery_paths",
    "materialization_leases",
    "sync_cursors",
    "object_pins",
    "gc_roots",
    "history_clock",
    "space_initializers",
    "history_identities",
];

pub fn schema_checksum() -> String {
    blake3::hash(SCHEMA_SQL.as_bytes()).to_hex().to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn baseline_identity_is_pinned() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch(super::SCHEMA_SQL).unwrap();
        let fingerprint = super::super::sqlite::schema_fingerprint(&connection).unwrap();
        let checksum = super::schema_checksum();
        assert_eq!(
            (checksum.as_str(), fingerprint.as_str()),
            (super::SCHEMA_CHECKSUM, super::SCHEMA_FINGERPRINT)
        );
    }
}
