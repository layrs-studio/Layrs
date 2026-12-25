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

/// BLAKE3 of [`SCHEMA_SQL`] exactly as embedded in the binary.
pub const SCHEMA_CHECKSUM: &str =
    "1588717f0d7d621fdb7b8698925667ba89d6ee57c8f92d964bd1187481b50c8d";

/// BLAKE3 fingerprint of ordered non-internal `sqlite_schema` rows produced
/// by the baseline, including tables and explicit indexes.
pub const SCHEMA_FINGERPRINT: &str =
    "bd4dbb09a126513211633c9fcdb558656736b96dcfbafd675322605a6184c380";

/// The statements that create a fresh database.
pub const SCHEMA_SQL: &str = include_str!("schema.sql");

/// SQLite page size of a fresh database: its ~50 nearly empty tables and
/// indexes would cost 4 KiB each with SQLite's default.
pub const PAGE_SIZE: u32 = 1024;

pub const REQUIRED_TABLES: &[&str] = &[
    "meta",
    "applied_transactions",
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
    "recovery_journals",
    "recovery_paths",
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
