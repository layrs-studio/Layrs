# Council log

Code comments cite design reviews as "council s13 Q4" or "council s16 r2":
`sN` is a review session, `rM` one of its rounds, and a letter or `Q` one of its
questions. This page keeps, for each session, the decisions that still bind the
code and why they were taken. The first five sessions predate this numbering
and are written `r1` to `r5` alone.

Longer texts: ADR [0025](0025-rooms.md) (Rooms), [0026](0026-cas-packs.md)
(packs), [0027](0027-fichiers-de-toute-taille.md) (files of any size),
[0028](0028-store-compact.md) (formats 6 and 7), [0029](0029-store-format-8.md)
(format 8). What was decided but not built is in the
[open work](../plans/open-work.md).

## r1 to r5: Rooms, batches and packs

- **r1**: a virtual Room is populated by batches, one per directory. One call
  per file costs a filter round trip each.
- **r1**: the host of a virtual Room releases its handles before it answers
  Stop. Otherwise the caller races the host.
- **r1**: a batch of CAS objects is durable when the batch ends, before the
  metadata commit (user decision). One flush per object made small files slow.
  `LAYRS_CAS_BATCH_DURABILITY=per-object` keeps the former behaviour.
- **r1**: on local NTFS a batch writes its data, then flushes one final marker.
  The NTFS journal keeps the order of what came before.
- **r2**: small objects are grouped in packs. A file system entry per object
  costs more than its content.
- **r4**: checkout projections are kept in a cache keyed by root Tree and
  checked at each read. Commands then need not read a Step's Trees again.
- **r5 D1**: placeholders are probed in parallel before a drop. The probes are
  independent and hydrate nothing.
- **r5 D2**: a checkout into an empty folder has its own path and journal
  (`layrs.fresh-checkout.v1`). An attempt that never committed is renamed to
  `.<name>.layrs-abandoned-<tag>`, never deleted: it may hold user files.
- **r5 D3**: one lease covers a whole checkout. The checkout lock and the single
  pending journal per Worktree already serialize its transitions.
- **r5 D4**: a capture that only records content reads the folder once, like
  `git add`. Before a deletion two equal passes are needed, or a first pass
  equal to the base: a change during a single pass would be lost.
- **r5**: a folder that cannot be renamed is never deleted in place; the drop
  fails and the Room is kept. A handle is still open inside.
- **r5, user decision**: a virtual Room is hybrid. Files up to 64 KiB are
  written then converted, within a budget (`LAYRS_ROOM_WARM_BYTES`), because a
  placeholder costs more to open than a small file.

## s2 to s5: checkout transactions

- **s2 r1 (B2)**: the metadata and the completed journal commit in one
  transaction. A crash leaves the old state with a journal to recover, or the
  new state with nothing to do.
- **s2 r2**: the attempt's folder is created durably before the journal is
  applying. Recovery needs it.
- **s2 r3**: a completion reads the lease clock inside the transaction. Waiting
  for the lock must not make an expired lease look valid.
- **s2 r3**: a share that reports NTFS is remote and keeps the directory syncs.
  Its journal order is not ours to assume.
- **s3 D1**: the change index leaves out what the projection already says and
  binds itself to that projection's digest. A mismatch rebuilds the projection
  from the Trees, never the hashes from the files.
- **s3 D2**: a writer on an exclusively locked Store may use
  `synchronous=NORMAL` when it ends in a checked checkpoint. A power loss
  before it equals one before the commit (s5 r1): no other session may.
- **s3 D4**: a small file of a virtual Room is closed right after its
  conversion. The antivirus scans at the close, so the closes run in parallel.
- **s4 Q1**: files are staged before the journal, which is written directly
  `applying` (`layrs.checkout-write.v2`). A binary that knows only v1 leaves it
  pending instead of misreading it.
- **s4 Q2**: one read session serves an uninterrupted phase, and is released
  before anything writes. Each session checks the Store again.
- **s4**: length and mtime alone never prove a file unchanged before it is
  replaced. A tool may restore both.
- **s5 r2**: recovery and `room drop` sweep attempt folders that no journal
  names. A process stopped before its journal leaves one.
- **s5 r2**: all parallel walks together stay within half the limit on open
  files.

## s6 to s9: consolidation and pack reads

- **s6 r1**: packs are merged by size tier, each next pack at most twice the
  group's total. Each byte is rewritten a logarithmic number of times, and a
  small pack does not block the tiers above it.
- **s6 r2, r3**: a merge inside a batch is bounded in stored bytes (64 MiB) and
  in decompressed bytes (256 MiB). It holds the exclusive lock.
- **s6 r1, r2**: a damaged pack keeps its row and bitmaps, is named in
  `metadata/consolidation-skipped`, and does not stop the sound ones. A
  malformed bitmap is never rewritten into a narrower answer.
- **s6 r3**: two general failures in a row pause consolidation; only what the
  bytes prove names a pack as damaged. A scanner holding a file is not damage.
- **s6 r3**: notes under `metadata/` are read without following links and
  replaced, never written through.
- **s7 Q1**: the pack of a small batch is an image in SQLite, committed with
  its registration, and is checked exactly like a file. It saves the durable
  creation of a file.
- **s7 Q3**: an informational `status` does not read its base again after the
  scan, like `git status`. It decides no deletion.
- **s8 r1**: only format 6 and later may skip the content barrier. A format 5
  batch may reuse a pack whose batch never reached its barrier.
- **s8 r1**: inline packs merge among themselves, from 8 of them. Small batches
  must not rewrite the pack files every few commands.
- **s8 r2**: an inline image that cannot be read damages its own pack only. Each
  image is read alone, in the snapshot that lists them.
- **s8 r2, s37**: an inline merge has the byte budgets of a merge of files,
  stored and decompressed, but no record bound. Packs of many small records
  would never merge.
- **s8 r3**: a registered pack name keeps its file, whatever its damaged row
  declares. A wrong row must never cost the file.
- **s9 r1, r3**: pack files stay open only during a bulk read, 16 per catalog
  and 32 per process. An open file cannot be removed on Windows.
- **s9 r2, r3**: a projection removed as wrong is forgotten, and no read that
  began before can remember it again.

## s10 to s12: Rooms and caches

- **s10 Q1**: a small materialization holds the exclusive Store from its journal
  to its commit, within 64 paths and 16 MiB. It saves the lease renewals; past
  the bounds the lease path applies.
- **s10 Q2**: a merge neither captures nor touches the project's working
  changes, like git. Only the paths it writes must hold their base content.
- **s10 Q4**: `room drop` trusts the change index, as git trusts its own.
  `--full` reads every file.
- **s10 Q5**: Rooms are physical by default, and `--virtual` asks for
  placeholders. Builds and editors open many small files.
- **s11 r1**: a merge that would replace a folder holding untracked entries
  refuses before any journal, as git does.
- **s11 r2**: a conflicting merge needs the folder equal to its base. Resolving
  or undoing it could not tell the user's changes apart.
- **s11 r3**: an empty untracked folder in the replaced folder refuses it too.
  Only the parents of removed tracked paths are removed.
- **s12 r1**: derived caches share `metadata/derived.sqlite3`, whose commits are
  not synced. A lost or damaged cache is rebuilt, and opening one file is
  cheaper than several under an antivirus.
- **s12 r2**: a replaced projection is written complete, never as a delta. The
  base it would read may be the value it replaces.
- **s12 r3**: a damaged or foreign cache is replaced by the next writer, never
  repaired in place; one that is only busy is kept.

## s13 to s16: small captures and safe opening

- **s13 Q1**: a pack up to 256 KiB is stored inline (`LAYRS_CAS_INLINE_MAX`),
  and a merged one past 64 KiB is a file. Merged history must not accumulate in
  the database.
- **s13 Q2**: an admitted manifest proves its File closed, read from the
  admission bitmaps. Building the manifest's id proved nothing more.
- **s13 Q3**: a capture that only records does not list its folders a second
  time, like git. A capture that decides a deletion does.
- **s13 Q4**: `room merge` merges the last captured Step, as git merges a
  branch's last commit. `--capture` captures first.
- **s13 Q5**: from format 7 a small file is one `whole` record whose chunk is
  named by its FileId. One digest is computed and stored instead of two.
- **s13 Q7**: SQLite opens Store databases through a guarded VFS
  (`scm_v1/guarded_vfs.rs`). A journal planted beside a database is never
  replayed.
- **s14 r1**: a batch that admits manifests it does not carry takes the exact
  verification path. So does any File whose manifest an unreadable pack may
  hold (s14 r2).
- **s15 r1**: every writer opens with `SQLITE_OPEN_NOFOLLOW` and checks the
  database and its `-wal` before the open. SQLite alone would follow or change
  a linked `-wal`.
- **s15 r1, r2**: a database shared by a hard-link backup gets its own file, and
  keeps its mode, before it is written. The backup stays intact.
- **s13 Q5, s16 r2**: the network carries v1 files only (`refuse_whole`).
  Servers name chunks in the chunk domain.
- **s16 r1 to r3**: a Store keeps one form of a File, including through
  receives, rewrites and resolutions. Two forms would store it twice.
- **s16 r3**: a checkout is routed by one list, `supported_format`. A copy of
  that list had refused format 7.

## s17 to s19: unreadable packs and maintenance

- **s17 B1a**: an unreadable pack does not close the Store. Readers answer what
  a readable copy proves, writers act only on that (`with_positive_evidence`),
  and a full capture stores lost content again.
- **s17 B1b**: each pack has a `cas_pack_keys` row, a filter of its keys. A key
  it excludes is absent even if the pack is unreadable.
- **s17 B1c**: `fsck` checks that row against the index. A wrong row would turn
  a lost pack into a false "absent".
- **s17 B2a**: a batch consolidates only when a group fits its budgets.
  Otherwise every batch would reopen the CAS to find nothing.
- **s17 B2b**: `layrs maintenance` builds its pack outside the exclusive lock,
  one pass at a time (`metadata/maintenance.lock`). Registration remaps the
  admissions as they are then.
- **s17 B2c**: the CLI starts due maintenance as a detached process, like git.
  `LAYRS_AUTO_MAINTENANCE=0` disables it.
- **s18 r1**: an admission proves that an object was admitted, not that a copy
  is readable. Beside an unreadable pack a writer needs a readable copy, and
  what the pack may hold is unknown, not absent.
- **s18 r2**: beside an unreadable pack, an operation that rewrites the folder
  first reads every file and stores what the Store cannot prove. The folder may
  hold the last copy.
- **s18 r3**: a virtual Room is not dropped while a pack is unreadable. Its
  capture keeps files by reference and cannot store them again.
- **s18 r3**: a durable Step stays closed by induction. Its history is not the
  batch's to prove.
- **s19 r1**: automatic maintenance pauses after repeated failures, an explicit
  one still runs, and the next exclusive session removes a crashed pass's
  temporary pack.
- **s19 r2**: a pass removes only the file it created and keeps the lock until
  its outcome is recorded. An absent lock file means that no pass is building.
- **s19 r3**: a pass whose scans run out is `Abandoned`, and the next one goes on
  without the damaged packs. It tries the maintenance lock a few times before
  `Busy`: another process may only be probing it.

## s20 to s23: large folders and long histories

- **s20**: a capture builds only the folders that changed. Its cost follows the
  change, not the checkout.
- **s20**: `status` decides from its own view (`scm_v1/status_view.rs`) in clear
  cases, and its answer never differs from the full comparison. A view ends
  with a blake3 (s21 r1): damage is a miss, never a proof.
- **s20**: packs version 3 hold a Tree of up to 64 MiB in a block of its own. A
  wide folder was a loose uncompressed file.
- **s20**: one bound, `MAX_CHECKOUT_ENTRIES` (4,000,000), covers checkouts, Tree
  walks and projections. It bounds memory and is not a format limit.
- **s21 (user decision)**: a clean fast-forward writes files without journal or
  fsync, like git ([ADR 0025](0025-rooms.md)). It is written inside the batch's
  transaction, after validation (r1), so a stale batch moves no file.
- **s21 r2, r3**: each original is moved aside, sealed, then hashed; one that
  changed goes back, and one that cannot is named and never removed.
- **s21 r2**: a fast-forward removes the folders it empties, as git does.
- **s21 r1 to r3**: a refused `init` removes only its own Store, through pinned
  handles.
- **s22**: a capture records its next index while it is accepted. The index
  counts only once its Tree is admitted (s23 r3): the acceptance may fail.
- **s23**: admission reads no history, only the batch and the records it names
  (`bounded.rs`). A write costs the same however long the history is, and
  damage in old history is the business of `fsck`.
- **s23**: beside an unreadable pack, and for Weave Products, the complete
  resolver stays. Merge bases need the Step DAG.
- **s23**: a write updates only the GC roots it changes.

## s24 to s37: history out of SQLite (format 8)

The rules are in [ADR 0029](0029-store-format-8.md), the reviews in
[store-format-8.md](../plans/store-format-8.md).

- **s24**: consolidation groups similar records before it compresses
  (`copy_clustered`). Versions of one folder compress against each other.
- **s25**: the canonical records are the only source; format 8 keeps no object
  projection. `fsck` derives what it needs.
- **s25**: a batch reads non-content records only from earlier registrations
  (the durable horizon). Its own Steps must not look durable.
- **s26 r1**: every reference is checked explicitly (`scm_v1/references.rs`).
  The foreign keys that did it are gone.
- **s26**: beside an unreadable pack, a missing record is unknown, per record.
- **s27**: sequences of history come from a dense clock, moved by
  compare-and-set in the transaction that registers the pack. A gap then means
  a loss.
- **s27**: one registered copy per history key, and two different copies are an
  error. Nothing may choose between them.
- **s28**: a history record is checked against the id its key names, in
  canonical bytes. A history id is not a content address.
- **s29**: a compact receipt carries a tag over its transaction id and digest.
  A receipt under another id must not answer.
- **s30**: a record has one stored form, decoded back before it is written, and
  each block's blake3 is in the pack index.
- **s31 r2, r3**: a block is checked once per buffer, and a bad block is
  reported for the block even if its content records pass.
- **s32, s33**: budgets charge the expanded size, before anything is decoded.
  Dictionaries and tag codes are part of the format: a change needs a new
  draft.
- **s34**: Trees share larger blocks (1 MiB) than other records (256 KiB). A
  cold read of one file decompresses its whole block.
- **s35**: automatic maintenance rewrites the metadata only up to 16 MiB, and
  after a quarter more data. The rewrite holds the exclusive lock.
- **s36**: an explicit `layrs maintenance` repacks every small pack and removes
  the projections that no Worktree or Room stands on, as `git gc` does.
- **s36**: a history key keeps 16 bytes. It names one record, and each read
  checks the decoded id.
- **s37**: an id whose key another id holds is refused, never merged.
- **s37**: a derived projection gets its sequence from a clock row that only
  grows. A trim beside other writers then removes only what it read.
