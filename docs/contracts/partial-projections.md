# Partial checkouts, shared families and Windows placeholders

Contract of the code as it is. Users read
[PARTIAL-CHECKOUTS.md](../../deploy/selfhost/PARTIAL-CHECKOUTS.md) and the
[recovery runbook](../runbooks/worktrees-offline-recovery.md). The product
decision is [ADR 0024](../decisions/0024-editable-partial-worktrees.md), the
rules of access by path [ADR 0023](../decisions/0023-conservative-content-path-acl.md).

A partial checkout holds the paths a member may read and has chosen. It is not a
complete Store with missing objects: it has its own format, and the server
builds the published Trees.

## Rules common to every checkout

1. Metadata names a capture only after its content is durable and checked.
2. Each Worktree has its own identity, validated root and active Operation. A
   View of the Space never replaces the View of another Worktree.
3. The base of a Worktree is one exact Step. A receive in one Worktree changes
   no file of another.
4. Working files are private. No writable hard link joins a Worktree to the CAS
   or to another Worktree.
5. Selection, observed rights, verified presence, pins and local work are
   different facts. An excluded or absent file is never a deletion.
6. A missing content is reported. It is never an empty file, nor part of a
   success.
7. Accepted captures, pins, needed bases and journals are never evicted.
8. A cache is never a permission. Each download and publication checks the
   current rights, and a revocation does not claim to erase what was obtained.
9. An older reader refuses a format it does not know, before it changes
   anything.
10. File system events and mtime speed up a check. They never replace it before
    an overwrite.

## Local formats

| | Format 3 | Format 4 |
| --- | --- | --- |
| Holds | one checkout alone | one member of a shared family |
| Marker | `layrs.projection-store-format.v1` | the same, naming its family |
| Private database | `.layrs/metadata/projection.sqlite3` | the same tables and those of its claims, in the family |
| Content | in the checkout | shared by the family |

- The private database has one schema, number 12. Nothing converts another.
- **A private schema of another number is refused before any effect**, at every
  access. A newer one needs a newer Layrs. For an earlier one, publish the work
  with the Layrs that made it, then make a new partial checkout.
- A hot rollback journal is refused by ordinary access. Its recovery is an
  explicit action.

### Shared families

```text
FORMAT                                    layrs.partial-store-family.v1
metadata/{catalog.sqlite3,lifecycle.lock,catalog.lock}
objects/{chunks,manifests}/
staging/
worktrees/<blake3 of the Worktree id>/metadata/
```

- A family belongs to one Store, Space, server origin and principal. Members
  share immutable content and its quota. Captures, selection, publications and
  journals stay private.
- Conversion from format 3 is explicit and keeps the source
  (`layrs partial offline family create | convert | resume | abandon`). It
  refuses a pending publication. Imported captures keep their first identity and
  cannot be published again.
- Locks are taken in the order family, Worktree, catalog. Sessions share the
  family lock; reclamation and conversion hold it alone. No lock is held during
  a network request.
- Content is durable first, then the private transaction, then the catalog; a
  release goes the other way. A crash may keep too much, and never leaves a
  reference to missing content.
- An owner that cannot be read, or that another Layrs made, blocks every
  reclamation of the family. A claim never expires with time.
- The quota counts unique content and reservations. A Worktree holds at most
  1,024 active preparations.
- Durability against a power loss is not qualified on Windows
  (`windows_power_loss_qualified`).

## Local operations

| Bound | Value |
| --- | --- |
| Changes in one capture or patch | 1,024 |
| One file / one capture | 1 GiB / 4 GiB, in blocks of 1 MiB |
| Rebase journal | 64 MiB |
| Directory move | 1,024 files, 8 MiB of journal |
| Publication request | 24 MiB |

- A change is previewed, then applied: the apply computes it again under the
  exclusive lock, and refuses if the preview no longer matches.
- The journal is durable before the checkout changes. Files are replaced by
  renames that overwrite nothing; former bytes go to
  `.layrs/projection-quarantine`, new ones are staged in
  `.layrs/projection-staging`.
- Recovery (`partial resume-installation | resume-namespace | resume-refresh |
  resume-restore | resume-rebase`) requires the same file identities and
  content. A foreign file is kept, and the journal stays pending.
- A refresh needs a clean checkout. A rebase needs one remote head and the
  latest capture; each conflict takes base, local, remote or a deletion, and the
  result is a new capture on the remote base.
- A directory move needs every source file known and writable, and each
  destination observed absent.
- Restoring an old Step keeps the current remote base and applies the current
  rights.
- A pending publication blocks captures and installations.

## Server

All routes are under `/v3/spaces/:space`.

| Route | Use |
| --- | --- |
| `POST /projection` | authorized Tree by pages (`layrs.projection-page.v1`), 100,000 entries and 64 MiB at most |
| `POST /projection/access` | rights on 1 to 200 sorted paths (`layrs.projection-access.v1`): an observation, not a permission |
| `POST /path-patches` | small patch, `layrs.path-patch.v1`, content inline, 16 MiB |
| `POST /path-patches/scoped`, `GET …/:session`, `PUT …/files/:n/chunks/:n`, `POST …/finalize` | patch in blocks, `layrs.path-patch.v2` |
| `GET` and `POST /scoped-reviews`, `GET …/:review`, `POST …/actions`, `GET …/integration-status`, `POST …/integrate` | reviews limited to paths |

### Patches

- A patch holds 1 to 1,024 changes, sorted, unique, none under another. A path
  has at most 4,096 bytes and 128 levels. `.git` and `.layrs` are reserved. A
  target is an ordinary file.
- The digest of a v2 request (domain `layrs-scoped-path-patch-request-v2`)
  covers the intent (`advance` or `candidate`), the capture, the Layer, the base
  Step and Tree, the View and its generation, the policy and its epoch, the
  changes and one manifest per new file.
- The server rebuilds only the changed Trees. It never sends or alters a
  sibling the member cannot read. The rebuild is bounded: 16,384 Trees, 200,000
  entries, 64 MiB of metadata.
- A session is bound to the principal, Space, client and idempotency key. A
  block counts as sent only after its full hash was checked in this session,
  even if the server already holds it: knowing an id gives no right to its
  bytes.
- A stale View or epoch ends the session with a durable rejection. A replay reads
  the receipt first.
- Reserved bytes stay in the quota until a verified GC.

### Rights by path

`layrs.space-policy-rules.v3` adds `pathPolicies` to v1 and v2, which keep their
meaning. Each entry names principals, and its `read` and `write` rules match an
exact path or a subtree. Write requires read, and a refusal wins. Reading also
needs `object.plan_fetch` and `object.fetch`, writing `transaction.apply`. An
admitted policy has no effect until the PolicyRoot changes.

### Reviews limited to paths

- A candidate comes from the digest of a v2 patch, and has one review. A Step
  alone never selects a review.
- Proposing needs `review.write` and write access to each path. Reading needs
  `review.read` and read access to each path; a decision also needs its own
  action.
- A member with restricted rights sees the text of others only if the author had
  the same read rules. When the rules of the author are unknown, the text is
  hidden.
- Integration takes a review id and an idempotency key. Under the Space lock it
  checks the candidate, View, policy, approvals and exact Proof again, and
  writes its receipt in the same transaction.
- Approval and Proof are bound to the whole View. They are stale after any
  change of the View; a Proof is reusable if the Step, recipe and policy are the
  same.
- Full history, unfiltered comments and raw CI logs stay refused to a restricted
  member. Do not remove that guard to extend these reads.

## Windows placeholders (CFAPI)

`crates/layrs-vfs` serves virtual Rooms (`room new --virtual`) and complete-Store
VFS Worktrees (`layrs vfs`). A partial checkout never uses it.

- Local NTFS volume on Windows only. No other platform is qualified, and a
  placeholder is not a sandbox.
- Names are created at once (`ALWAYS_FULL`); content arrives when a file is
  read. A byte that cannot be served fails the read and is never a zero.
- At most 100,000 names and 32 MiB of catalog. A path is ASCII, up to 1,024 bytes
  and 64 levels, without `~`, device names, trailing dot or space, `.git` or
  `.layrs`.
- At most 8 requests at a time, in blocks of 256 KiB aligned on 4 KiB.
- An interrupted population is never read as deletions. Disconnecting the
  provider deletes no user file.
- Files up to 64 KiB are written and converted at creation, within
  `LAYRS_ROOM_WARM_BYTES` (see
  [environment variables](../development/environment-variables.md)).

## Removed: placeholders for partial checkouts

A provider that would have served partial checkouts through placeholders was
written in stages and removed in December 2026. No product path ever created
its mounts. Its only command, `layrs partial provider status --ticket FILE` on
Windows, is retired. A database it may have written has another private schema,
and is refused as said above. Its design is reachable through the
[archive](../archive.md).
