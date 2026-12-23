# 0029 — Store format 8: history in packs

Date: 17 November 2026. Status: decided, implemented as an opt-in draft
(`LAYRS_STORE_FORMAT=8`). `init` still creates format 5. Extends
[ADR 0028](0028-store-compact.md) and replaces its §5 on conversion.
Reviews, measurements and rejected options are in
[store-format-8.md](../plans/store-format-8.md), kept until format 8 is the
default.

## Problem

After ADR 0028 a small project is as small as with git, but its history is not.
For 1,000 Steps of a 100-file folder, a format 7 Store took 11.1 MiB, of which
SQLite 10.3 MiB: about 10 KiB per Step of rows and index entries, most of them
derived from records the packs could hold.

## Decision

Format 8 is SQLite schema v4 with packs v4. The immutable records of history go
to the packs. SQLite keeps the mutable state (Layers, Worktrees, leases,
journals), the pack catalog and the replay receipts. The schema is
`crates/layrs-store-local/tests/fixtures/scm-v4.sql`.

### History records

- An Operation or a StepObservation is a record of its batch's pack, never a
  loose file. Other pack versions refuse such a record.
- Its id is not a content address. The index key is the first 16 bytes of a
  digest derived from its kind and id, and **each read checks the id of the
  decoded record**, in canonical bytes.
- An id whose key belongs to another id is refused ("history key collision"),
  never merged.
- One registered copy per key. Two copies that differ are an error, never a
  choice.
- History records are never admitted to a Space: their entry names their Space.
- A lookup is complete: if an unreadable pack may hold the key, the answer is
  unknown and the writer refuses.

### Sequence

`rowid` ordered history. A sequence now does, from the one row of
`history_clock`:

- it is assigned under the exclusive Store lock, and the clock moves by
  compare-and-set in the transaction that registers the pack;
- sequences are dense from 1. When every pack is readable, a gap is a loss, and
  `fsck` reports it;
- consolidation copies sequences, so history cursors stay valid.

### What SQLite no longer keeps

- No object projection (`objects`, `steps`, `operations` and their child
  tables). `fsck` rebuilds what it needs in temporary tables.
- The foreign keys of those tables become explicit checks in the writer
  (`scm_v1/references.rs`), recovery included, and in `fsck`.
- **Durable horizon**: while a batch is validated, records that are not content
  are read only from packs registered before it. Otherwise its own new Steps
  would look durable, and a missing parent would pass.
- Only roots of mutable state are stored for GC. `fsck` and GC derive the roots
  of history. An incomplete inventory never allows a deletion.
- Beside an unreadable pack, a record it may hold is unknown, not missing.

### Receipts

A replay is decided by its receipt, which must not depend on a pack: receipts
stay in SQLite. The key is a tag byte and the 16 bytes of a UUID, or the text of
another id. The receipt holds a version, the outcome, four counts and an 8-byte
tag that binds it to its transaction id and digest.

### Encoding and blocks

- Trees, Steps, Views, Operations and StepObservations have one binary form. A
  record is decoded back before it is written.
- Budgets charge the expanded size, before decoding.
- The block table holds the blake3 of each block's raw bytes, and the index
  digest covers the table.
- Consolidated blocks hold up to 256 KiB, 1 MiB for Trees.
- Dictionaries and tag codes are part of the format. Any change needs a new
  draft, and a Store of another draft is refused.

### Maintenance

- A batch rewrites at most 16,384 records. A larger group waits for the detached
  maintenance, because the cost is per record and the batch holds the lock.
- An explicit `layrs maintenance` puts the packs into one, smallest first, within
  64 MiB decompressed and the same number of records. It also removes the
  projections that no Worktree or Room stands on.
- Maintenance rewrites the metadata database (`VACUUM`) once it has grown by a
  quarter. The automatic one stops at 16 MiB: the rewrite holds the exclusive
  lock.

### Conversion (not built)

`layrs store convert` will be an offline, journaled copy that keeps every id,
sequence and receipt, then a clean `fsck` of the target. It never replays
history through admission: that could refuse old histories that are valid.

## Results

Release build, 100 files, after maintenance, against `git gc`:

| Steps | Flat folder | Nested folders |
| --- | --- | --- |
| 1,000 | 668 / 800 KiB (0.84) | 888 / 1,004 KiB (0.88) |
| 2,000 | 1,184 / 1,452 KiB (0.82) | 1,460 / 1,740 KiB (0.84) |

At 99,000 files in 10 folders the packs still grow faster than git's: each Step
stores whole Trees of 9,900 entries, where git stores deltas.

## Before it becomes the default

The list is in the [open work](../plans/open-work.md#store-format-8).
