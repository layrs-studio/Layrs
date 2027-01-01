# ADR 0010: Weaves produce Steps and Lens reconciliation is deterministic

Date: 2026-07-19

Status: accepted

## Context

The development workflow models a Weave as a mutable request and session. It
copies source Steps into a target Layer, pauses on content conflicts, and only
updates the target after every conflict is resolved. Client and server also
contain separate Lens dispatch and reconciliation implementations.

The target graph has global immutable Steps and Layers that reference one or
more heads. Reconciliation must therefore create graph history directly and
must behave identically offline, on another device, and on a self-hosted
server.

## Decision

### Accepted Weaves always produce a Step

A Weave reconciles explicitly selected source and target heads. Once request
validation, authorization, policy, and Gates accept the operation, it produces
or reuses exactly one content-addressed result Step and creates exactly one
Operation that installs its resulting Repository View. The result Step may be
clean or conflicted. CAS reuse is not a second result and does not skip the
Operation.

Content conflicts are successful reconciliation output. They do not change the
Weave into a failed or paused operation.

The following conditions reject the command before a result Step is created:

- invalid or ambiguous selectors;
- missing or unavailable objects;
- failed authorization;
- a blocking Policy or Gate;
- malformed canonical data;
- an unrecoverable store or durability failure.

These rejections are not ConflictObjects.

No-op detection happens before acceptance. If reconciliation would add no new
parent relation, tree state, head state, or other repository-visible result,
the command is rejected with `NoChanges`. It creates no Step, Operation,
Repository View, pending sync item, or Weave receipt. A distinct graph join is
not a no-op even when its tree is byte-identical to a parent.

### A Weave joins heads; replay is a different operation

A Weave creates a result Step whose parents record the reconciled heads. It
does not copy source Steps into the target Layer and does not use
`origin_layer_id` or `origin_step_id` to simulate shared ancestry.

Replay, reparent, split, fold, and other history transformations belong to the
graph-rewrite API. They may reuse the reconciliation engine but produce their
own rewrite maps and Operations.

### Merge bases are graph-derived

Merge bases are computed from the Step DAG, never from Layer lineage or copied
Step provenance. The plan records every minimal common ancestor selected as a
merge base.

If there is no merge base, reconciliation uses explicit absent bases and
records that fact. If several minimal merge bases exist, the engine must either:

- recursively reconcile them into a deterministic virtual base; or
- retain all base terms in the resulting ConflictObjects.

The native planner first reconciles them two by two, over their own merge bases
and without a Lens. It uses the result only to tell what each side changed, and
records no virtual base: the receipt and the ConflictObjects name the real ones,
from which the same result is derived again. Each conflict in it has an ID of its
own. Where two texts conflict, the result has one line with a NUL byte and that
ID: it is equal to no line of a text, nor to that of another conflict. Where
anything else does, the entry is that ID. What a side has there is then its own
change: a line that two resolutions kept, each in its place, is never taken for
one that a side removed, nor a new conflict for an older one, and two sides that
settled it each in its own way are in conflict. A base in which a conflict was
recorded is read the same way. When two sides resolved one Conflict of moved files
each in its own way, each of its paths is a Conflict.

With several merge bases, the result is then compared with each pair of sides. A
file that both keep, each at places of its own, and that the result has at none,
or twice though a base had it, becomes a Conflict at each of these places. What
two sides hold so never leaves the result without a Conflict, unless a base had
every copy and each side removed those of the other, or each wrote another file
over them.

One of several bases may have again what another one had replaced. What a side chose since
would then look like an old version, so the history is asked. The same goes for a file that
a base has in conflict, itself or a folder above it, even when it is the only base: each
side has settled it since. Where the result does not have what a side has, and did not have
in one of the bases, the file is a Conflict if a Step that some side does not hold chose
something there: wrote, removed or settled a line, a whole file, that it is not there, or
its executable bit.
Lines that touch count together, and so do equal ones that follow each other. A line that
was moved, or that is there twice, has no sure place: one that a Step of this side alone
added or removed also counts by its text, wherever it is. A Step chose what none of its
parents had. Whoever settled a conflict, of a merge or of a revert, chose between the
versions that this Conflict has, even when they kept one of them as it was; if it was on a
folder, between what each version of the folder has there. In a merge that was settled in
its own Step, as `git` has it, these versions are what the lines of its parents give. A
merge without a conflict chooses nothing. If a Step or a content is not there, the file is a
Conflict too; if one is damaged, the Weave is rejected. Only the history counts, never a
time nor a name. Two sides with one base that has no Conflict read nothing of this.

More than two sides are merged as two at a time, in the order of their IDs: two of them may
have settled between them what the ancestor of all does not have. What is in conflict on the
way is one Conflict of them all, which names their ancestors and not what was merged on the
way. There, the history is read with one base too: this base may have what someone wrote and
another took back, when one of the sides wrote the same alone. An order of lines that two
sides chose alike may count once, as in `git`: when someone who had it from one of them
changes it, the result has the new order or is a Conflict, by the order of the IDs.

A Conflict of moved files that a side still has is merged whole. When the other
side changed a part of it, the Weave is rejected until it is resolved.

A folder merges entry by entry. A path that a side changes from a file to a
folder, or back, is one Conflict, even if the other side only deletes in it.

The engine must not choose one base using iteration, timestamp, Layer name, or
database row order. Ambiguity that the configured algorithm cannot represent
rejects the Weave before it mutates repository references.

### Texts merge by lines

A file that several sides changed is merged by lines if it is a text: if it has no
NUL byte, whatever its name and its length. Only a Lens that the project has for
it, asked when there are one base and two sides, takes its place, unless it has no
answer: the file is more than a Lens may read, or its execution failed. What one
side changed is taken, what both changed alike is taken once, and lines that both
changed, or two different additions at one place, are a block of the conflict. So
are changes that touch, and two blocks with three lines or fewer between them are
one. Any other line that both wrote alike is out of the block, which then has no
base to go back to: that line may replace a part of it. The order of the sides
changes nothing.
Two sides that add the same path merge as over an empty base. A conflict of more than
two sides is one of the whole file.

The `similar` library finds the lines that changed, with the algorithm of Myers.
It is a published library with a permissive licence, at an exact version:
another one could merge the same texts differently. Its limit of time is not
used, for the same reason. Where more than 10,000 of the lines that both files
have would be removed or added, as when 6,000 lines are turned over, all that
differs is one change instead. The result is nearly always the one of `git
merge-file`; where lines repeat, several merges are right, and the two may
choose differently.

This merge belongs to the merge algorithm, as the one of folders does. It is not
a Lens execution: the receipt has none for it, its policy digest covers the
sources of the merge, and the ConflictObject has no pin. A preview, a Weave, a
replay and a revert all make the same one.

A conflict has no blocks when its texts are not UTF-8, when it would have more
than 4,096 of them, when what its readers must check passes 64 MiB for one merge
(the versions that its blocks come from, and the parts that they and the merged
text make), or when the sides do not have the same executable bit and the bases do
not have one either, which would tell the one that changed. A file that several
sides changed, each in its own way, is a conflict too, and never a failure, when
its versions do not fit in the budget of the merge or have together more than
16,777,216 line ends.

### Preview is pure

Weave preview reads immutable Steps and CAS objects and returns a proposed
result model. It does not:

- create an active session;
- move a Layer head;
- write Worktree files;
- create pending sync work;
- reserve a mutable conflict identifier;
- become required input to the subsequent apply.

Apply recomputes or validates the preview against exact input Step IDs and Lens
pins. A stale preview is harmless.

### There is no modal source of truth

The authoritative Weave result is its result Step and immutable Weave receipt.
There is no repository-wide `active_weave`, and no `continue` is required.

The receipt records:

- source and target heads before the operation;
- selected merge bases;
- result Step;
- clean or conflicted derived outcome;
- exact Lens executions;
- the Operation and optional Gate snapshot;
- initial conflict IDs reachable from the result.

`source`, `target`, `existing`, and `incoming` are execution-local roles in the
receipt. Each role maps to an explicit canonical `termId`; role names never
determine term order, side identity, resolution choice, or content hashes.

The receipt's set-like collections — source heads, target heads, merge bases,
conflict IDs, Lens executions, and role mappings — are duplicate-free and
sorted by canonical identifier bytes. Only arrays documented as execution
sequences may preserve order.

The Weave receipt ID is lowercase BLAKE3 over the ASCII domain separator
`layrs-weave-receipt-v1`, one NUL byte, and RFC 8785 canonical JSON bytes of the
receipt with `weaveId` omitted. Lens execution IDs use domain
`layrs-lens-execution-v1` over their complete identity projection — path, exact
pin and implementation digest, explicit term-role set, deterministic profile
ID, result, and optional conflict ID — with `executionId` omitted.

A real merge base has `baseId == stepId`. A virtual base ID is BLAKE3 over
`layrs-virtual-base-v1`, one NUL byte, and RFC 8785 canonical bytes of its
ASCII-sorted source Step IDs, exact algorithm ID/version, and result Tree or
object. The deterministic profile ID uses the same construction with domain
`layrs-determinism-profile-v1` and the profile object without `profileId`.

A resolution UI may persist drafts, cursor positions, or preferred tools, but
those are disposable Worktree state rather than repository history.

### Lens selection and execution are exact

The shared reconciliation engine selects a Lens from canonical path, media type,
and configured policy. Every semantic execution records an exact `LensPin`:

- Lens ID;
- semantic version;
- manifest digest;
- reconcile implementation digest.

The implementation digest must match the validated manifest entrypoint. A Lens
family name or mutable `latest` reference is insufficient.

Built-in and external Lenses use the same result contract. Client and server
must call the shared engine rather than maintain separate match statements with
different behavior.

### Lens output is deterministic and bounded

For identical canonical input, exact Lens pin, resolution policy, and resource
profile, a Lens must produce byte-identical canonical output.

The host provides no ambient network, wall clock, randomness, locale, current
directory, host path, or undeclared environment input. Ordered output is
canonicalized before hashing. The host enforces:

- maximum input bytes;
- maximum output bytes;
- maximum memory;
- execution deadline;
- fuel or equivalent instruction budget when supported;
- maximum conflict blocks, segments, paths, and recursion depth.

The immutable receipt captures the complete deterministic profile actually
used: canonicalization and hash algorithms, merge algorithm and version, base
selection/virtual-base algorithm and version, host policy ID/version/digest,
ambient-capability policy, complete resolution policy, and every
resource/count/depth limit. Changing any profile field creates a distinct
`profileId` and therefore a distinct Lens execution identity.

The resolution policy is not an implicit host default. It records its exact
ID, version, digest, duplicate-free ASCII-sorted allowed method set, prohibition
of automatic side selection, `Absent` semantics, combine ordering, manual-input
policy, rename policy, and an explicit action for each unsupported Lens,
unavailable Lens, timeout, quota violation, trap, invalid output, invalid
signature, and digest mismatch. Every one of these fields participates in the
`layrs-determinism-profile-v1` identity projection. The recorded failure action
is either structural fallback or rejection; execution may not silently choose
a side or substitute a machine-local default.

A timeout, quota violation, unavailable implementation, invalid signature,
digest mismatch, trap, or invalid output does not lose either side. It produces
a structurally resolvable conflict when safe to do so. Security, authorization,
or canonical-data violations reject the command instead of being hidden as a
content conflict. The native host records structural fallback, which for a text
is the merge by lines, for quota violations, traps and invalid output, which
repeat for the same input, and rejection for a timeout, which depends on the
machine: the merge changes nothing and can be run again.

### Structural fallback remains resolvable

A Lens may auto-merge content or expose semantic blocks. Regardless of it, the
core can persist the bases and sides as a ConflictObject and offers applicable
whole-value choices.

Fallback never means interpreting unknown bytes as text, injecting markers
into binary data, converting `Absent` to an empty file, or silently selecting a
preferred side.

### Atomic application

The result Step, trees, ConflictObjects, Repository View, Operation, Weave
receipt, and conditional Layer-head update are committed as one logical
operation protected by the recovery journal. Worktree materialization occurs
through the materialization lease protocol.

If the expected heads changed concurrently, Layrs preserves both outcomes as
heads or retries from the new explicit inputs. It never overwrites another
device's accepted head.

### Receipt consistency is exact

The receipt outcome is derived from the result Step closure. `clean` requires
an empty `conflictIds` set; `conflicted` requires the duplicate-free, sorted,
complete set of every ConflictObject transitively reachable from the result
Tree. Missing or extra IDs reject the receipt.

A Lens execution with result `auto_resolved` has no conflict ID. Results
`conflicted` and `structural_fallback` identify a reachable ConflictObject.
Every recorded Lens-derived ConflictObject has exactly one matching execution
with the same pin and implementation digest. Structural core conflicts that did
not execute a Lens have no fabricated Lens execution. Every Lens execution's
`determinismProfileId` equals the enclosing receipt profile's `profileId`, and
both IDs must verify against the profile's canonical derivation.

## Consequences

- The current `layrs-weave` append planner is replaced by a pure graph and
  reconciliation engine.
- Client, CLI, Desktop, server, and Web consume one canonical result contract.
- Server Weave sessions, replay-copy tables, and mutable conflict-resolution
  status are not part of the new baseline schema.
- Gates run before the accepted result is installed; content conflicts are not
  Gate blockers unless a later operation, Marker, or Release policy says so.
- Weave receipt data is audit metadata, not the identity of the result Step.
- Conflict resolution is described by ADR 0009 and creates descendant Steps.

## Rejected alternatives

- **Pause before creating a Step:** prevents durable and synchronizable
  conflicted history.
- **Copy source Steps into the target Layer:** duplicates identities and hides
  the real DAG.
- **Use Layer ancestry as merge ancestry:** Layer workflow relationships are not
  Step graph relationships.
- **Persist preview sessions:** introduces stale mutable plans and global modal
  state.
- **Allow best-effort unpinned Lens execution:** cannot be reproduced or audited.
- **Let unsupported Lenses make conflicts unresolvable:** violates source-control
  safety.
