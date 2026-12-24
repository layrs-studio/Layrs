# layrs-store-local

Durable local storage primitives for a Layrs store root (normally `.layrs`).
This crate owns the content-addressed objects, transactional metadata, recovery
journal, locking, and consistency checks. Native client flows use the typed CAS
and the single-writer transaction boundary of `scm_v1`.

A complete Store has one format, recorded in its `FORMAT` marker, with
`src/scm_v1/schema.sql` as its checksummed SQLite baseline. A Store of another
format is refused before any change, and nothing converts it. Partial checkouts
have a Store of their own, in `projection`.

## SQLite pin

`rusqlite` is pinned to `0.32.1` with `bundled`. It shares
`libsqlite3-sys 0.30.1` with SQLx 0.8.6, avoiding two workspace crates with
`links = "sqlite3"`. The bundled runtime is checked at startup and in tests to
be SQLite 3.46.0 or newer. Changing this pin must be coordinated with SQLx.

Every writable connection verifies WAL mode, `synchronous=FULL`, foreign keys,
a non-zero busy timeout, `trusted_schema=OFF`, and the configured WAL automatic
checkpoint.

Object installation uses file `sync_all`, a post-sync hash check, atomic rename,
and parent-directory sync on platforms that support it. Windows directory
handles cannot be flushed with `FlushFileBuffers`, so Windows publication uses
`MoveFileExW` with `MOVEFILE_WRITE_THROUGH` instead.

## Locking and checks

Every session claims a process-local lock, then a shared or exclusive OS lock at
`.layrs/metadata/layrs.lock`. Shared sessions read; writes need an exclusive one.
Incompatible re-entry fails instead of silently reusing a lock.

`fsck_existing` opens only an existing Store, never creates or changes one, and
reads the database through an immutable SQLite URI so that no WAL/SHM sidecar is
created. It refuses a non-empty, uncheckpointed WAL rather than reading a stale
main database.
