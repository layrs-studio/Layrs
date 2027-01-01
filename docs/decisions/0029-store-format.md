# 0029 — The Store format

Date: 24 December 2026. Status: accepted. Replaces ADR 0026 (first packs) and
ADR 0028 (compact Store).

A Store is the `.layrs` folder of a project: immutable objects in packs, and a
SQLite database for what changes. There is one format, number 8. A Store of
another number is refused before any change
([ADR 0013](0013-self-hosting-and-no-legacy.md)): no earlier format was ever
released. Numbers 3 and 4 name the Stores of partial checkouts, which are
another kind of Store ([contract](../contracts/partial-projections.md)).

## Aim

A Store no larger than git's for the same project, its history included, and no
command slower than git's. Guarantees come first: an acknowledged write survives
a crash, and no byte is served without a check against its id.

## Files

```text
FORMAT                     marker: magic, format, state, Store id
objects/packs/pack-*.pack  packs
objects/<kind>/aa/bb/<id>  an object too large for a pack
staging/                   objects and packs being written
metadata/layrs.sqlite3     what changes, and the catalog of packs
metadata/derived.sqlite3   caches, rebuilt when lost
metadata/layrs.lock        the Store lock: shared to read, exclusive to write
metadata/repair-backups/   a checkout write: its new files, then the originals
```

`metadata` also holds the locks and small notes of maintenance, Rooms and the
network. Losing a note costs work, never content.

## Packs

A pack is one immutable file: header, blocks of records, index, and the length of
the index. It says nothing twice: a record is its bytes alone. A batch or a
consolidation writes it under a staging name, then gives it its own name, never
over another file: a hard link then an unlink on Unix, a rename on Windows. A
small one is an image in SQLite instead, committed with its registration, which
saves the durable creation of a file.

- **Registration.** `cas_packs` holds each pack's name and the blake3 of its
  index, written in the batch's transaction. A pack without its row is never
  present. A registered pack whose index has another digest is damage, never
  absence.
- **Blocks.** Records share a zstd block: up to 16 KiB as a batch writes them;
  after consolidation 256 KiB, and 1 MiB for Trees, similar records side by
  side. The index holds the blake3 of each block's raw bytes, which every read
  checks, so its registered digest covers every byte. A damaged byte loses its
  whole block, as a damaged base loses its deltas in git.
- **Index.** Untrusted input: its bounds, order, uniqueness and ranges are
  checked before use. The id, kind and length of a record live only there.
- **Size.** A record holds up to 1 MiB, a Tree or a history record up to 64 MiB.
  A larger object is a file of its own, registered in `loose_objects`.
- **Files.** A file of 1 byte to 1 MiB is one record, and its only chunk is named
  by its FileId: one digest is computed and stored. Its manifest and its chunk
  are rebuilt on demand, byte for byte. The network carries the chunked form
  only, because servers name chunks in the chunk domain. A Store keeps one form
  of a file.
- **Encoding.** Trees, Steps, Views, Operations and StepObservations have one
  binary form, decoded back before it is written. An id is always computed on
  the canonical JSON, never on the stored bytes. Dictionaries and tag codes are
  part of the format. Budgets charge the expanded size, before anything is
  decoded.

## Versions of a large folder

A Step that changes one file writes the whole Tree of its folder again. In a
folder of 10,000 files that is 400 KB, so consolidation stores the versions of a
folder as **deltas**, as git does.

- A delta lists what to keep, drop and add, in one pass over its **base**: a Tree
  of the same pack stored in full. A base is never a delta, so a read takes two
  records at most.
- It applies to a body of 16 KiB or more, when the delta takes at most a
  sixteenth of it. A version further away is stored in full, and the next ones
  build on it.
- The id of a rebuilt Tree is checked as any other. A damaged base loses the
  versions built on it, as in git: their reads fail and name the pack.
- Batches write whole Trees. Consolidation makes the deltas, and later copies
  one as it is, trusting the registered hash of its block. `fsck` decodes every
  Tree.

## Admission

An object belongs to a Space only when it was admitted there. The admission is a
bitmap over a pack's records, one row for each Space and pack, or a row of
`space_loose_admissions`. It is never deduced from Trees, and never removed: the
proof that a Step is closed rests on that.

- A batch is validated before its transaction commits. While it is, records that
  are not content are read only from packs registered before it (the **durable
  horizon**). Its own new Steps must not look durable, or a missing parent would
  pass.
- A large capture takes several batches: each full lot of new content (125,000
  objects or 1 GiB) is admitted before the Step that will name it, a Tree after
  all it names. A capture that stops leaves content that no Step names, and the
  next one does not store it again.
- Every reference is checked by the writer (`scm_v1/references.rs`) and by
  `fsck`: SQLite holds no row for the objects, hence no foreign key to them. Only
  the Steps a Conflict comes from may be missing: a clone brings those that its
  heads reach. Only a rename needs them, to be checked against their Trees.
- Admission reads the batch and the records it names, not the history: a new Step
  costs the same however long the history is, and a merge the way to its base.
  Damage in old history is the business of `fsck`. Only beside a pack that cannot
  be read does a write go through the whole history.

## History

Operations and StepObservations are records of their batch's pack. Their ids are
not content addresses, hence their own rules:

- The index key is the first 16 bytes of a digest of the kind and id. Each read
  checks the id of the decoded record. An id whose key another id holds is
  refused, never merged. Ids are random, so that takes a deliberate forgery:
  2^64 work, for a refusal.
- One registered copy per key. Two copies that differ are an error, never a
  choice.
- A **sequence** orders history. It is assigned under the exclusive lock from the
  one row of `history_clock`, which moves by compare-and-set in the transaction
  that registers the pack. Sequences are dense from 1: a gap is a loss, and
  `fsck` reports it. Consolidation copies them, so cursors stay valid.
- A replay is decided by its **receipt**, which stays in SQLite so that it does
  not depend on a pack. A tag binds it to its transaction id and digest.

SQLite repeats three facts of the records, which a writer needs even beside a
pack that cannot be read: the Products, the first Operation of each Space, and
the actors and devices named so far. All else is derived from the records when
it is asked for.

## A pack that cannot be read

- What it may hold is **unknown**, not missing. `cas_pack_keys` keeps a filter of
  each pack's keys, so a key it excludes is truly absent.
- Readers answer what a readable copy proves. Writers act only on that. An
  admission proves that an object was admitted, not that a copy is readable.
- A damaged copy never blocks a write that carries the same content: a sound one
  joins it in a new pack, or takes the place of a file of its own.
- A full capture stores lost content again: the folder may hold the last copy.
  For the same reason an operation that rewrites the folder reads every file
  first, and a virtual Room is not dropped.

## Consolidation

- A batch merges small packs when a group fits its bounds: 64 MiB stored, 256 MiB
  decompressed, 16,384 records. It holds the lock, so a larger group waits for
  maintenance. Packs merge by size tier, each byte a logarithmic number of times.
- Maintenance runs detached when it is due (`LAYRS_AUTO_MAINTENANCE=0` disables
  it), and rewrites a pack of more records only once the others hold half as
  many. It builds outside the exclusive lock, one pass at a time.
- `layrs maintenance` first puts every pack into one, up to 64 MiB decompressed.
  That total bounds its time, its memory and the second copy on disk, so records
  are not counted: a clone or an import is one pack of a whole history. A larger
  pack, or a lone one, joins when it holds no delta yet and the wide Trees that
  may become one are more than a quarter of it. 10,000 files over 400 Steps go
  from 60 MB to 7 MB in one second; without such Trees a large pack would shrink
  by 5%. When those Trees have nothing in common, the pass finds it out by
  building the pack, and writes nothing. It also removes the projections nothing
  stands on.
- Up to 64 MiB decompressed, the versions of a file are written side by side in
  large blocks. A File does not know its path: the ones that start with the same
  64 bytes go together, which on this repository's sources saves nearly as much
  as grouping by path. It only places records; no reader depends on it. A larger
  pack keeps small blocks: a checkout reads one version of each file, but would
  decompress them all (164 MB of memory instead of 47 MB for 209 MB of contents).
- The new pack is published, then one transaction registers it, remaps the
  admissions as they are then, and retires the old ones. The admitted set never
  shrinks. Retired files are removed later, under the exclusive lock.
- A damaged pack is named in `metadata/consolidation-skipped`, keeps its file and
  rows, and does not stop the others.
- Maintenance rewrites the database (`VACUUM`) once it has grown by a quarter.
  The automatic one stops at 16 MiB, because the rewrite holds the exclusive
  lock.

## Durability

- A batch writes all its data, syncs it once, then publishes, then commits. A
  crash can leave a pack that nothing names, never a name without its content.
- SQLite opens through a guarded VFS (`scm_v1/guarded_vfs.rs`) that sees only the
  database and its `-wal`: a journal planted beside them is never replayed, and a
  link is never followed.
- Pack files stay open only during a bulk read, 16 per catalog and 32 per
  process: an open file cannot be removed on Windows.
- `metadata/derived.sqlite3` is not synced. Each value carries its own checksum
  and binding, and a damaged one is rebuilt.

## Rejected

- **A row per file in SQLite.** Even with binary ids it costs 2.5 times all of
  `.git`.
- **Larger blocks for Trees instead of deltas.** The same size takes 64 MiB
  blocks, and 38 ms to read one Tree.
- **zstd with the former version as a prefix.** Simpler, but its size depends on
  where in the folder a name is added.
- **One zstd frame per object.** 186 KiB of content where blocks take 37.
- **Full 32-byte history keys.** A quarter of a pack's size at 2,000 Steps, to
  turn a refusal that needs 2^64 work into an answer.
- **A second copy of the ids beside the records**, so that a scrub can name an
  object without the index. It costs more than all of git's pack; reachability
  names the object.
- **A converter from the earlier formats.** Publish or export the project with
  the Layrs that created it, then clone or import it.
