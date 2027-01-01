import test from "node:test";
import assert from "node:assert/strict";
import { loadUiTypeScript } from "./lib/load-ui-typescript.mjs";
import { MemoryStorage as Storage } from "./lib/memory-storage.mjs";
const proposal = loadUiTypeScript("native-review-proposal-drafts.ts");
const comments = loadUiTypeScript("native-review-drafts.ts");
const { proposalDrafts: drafts, proposalRequest: request } = proposal;
const now = 1800000000000;
const scope = { origin: "https://example.test", principalId: "principal:alice", spaceId: "space:one", reviewId: null, expectedVersion: 0 };
const input = { title: "Proposition éclair", layerId: "layer:main", stepId: `blake3:${"a".repeat(64)}`, participants: "principal:alice,principal:bob" };
let sequence = 0;
const plain = value => JSON.parse(JSON.stringify(value));
/** Writes a new draft and returns it. */
const save = (storage, context = scope, value = input) => drafts.save(storage, { id: `proposal-test-item-${++sequence}`, scope: context, key: `proposal-test-key-${sequence}`, input: value }, [], now);
const list = (storage, context = scope) => plain(drafts.read(storage, context));
const read = (storage, context) => list(storage, context)[0] ?? null;

test("proposal title, exact Layer/Step and participants survive reopening without automatic publication", () => {
  const storage = new Storage(); const saved = save(storage);
  const { writes } = storage;
  const reopened = read(storage);
  assert.deepEqual(reopened, plain(saved));
  assert.deepEqual([reopened.scope, reopened.input], [scope, input]);
  assert.equal(storage.writes, writes);
  assert.deepEqual(plain(request(scope, reopened.input)), {
    layerId: input.layerId, proposedStepId: input.stepId, title: input.title, participants: ["principal:alice", "principal:bob"], expectedVersion: 0,
  });
});

test("account, server, Space and review target isolate proposal drafts", () => {
  const storage = new Storage(); save(storage);
  for (const patch of [{ principalId: "principal:bob" }, { origin: "https://other.test" }, { spaceId: "space:two" }, { reviewId: "review:one", expectedVersion: 1 }, { reviewId: "review:two", expectedVersion: 1 }]) {
    const other = { ...scope, ...patch };
    assert.equal(read(storage, other), null); save(storage, other, { ...input, title: JSON.stringify(patch) });
    assert.equal(read(storage).input.title, input.title);
  }
});

test("a draft written for another version of the review is listed with the version it follows", () => {
  const storage = new Storage();
  const old = { ...scope, reviewId: "review:one", expectedVersion: 1 };
  const latest = { ...old, expectedVersion: 2 };
  const saved = save(storage, old);
  save(storage, latest, { ...input, title: "Written for the later version" });
  for (const context of [old, latest]) assert.deepEqual(list(storage, context).map(({ scope }) => scope.expectedVersion).sort(), [1, 2]);
  assert.deepEqual(list(storage, latest).find(({ id }) => id === saved.id), plain(saved));
});

test("partial input can be saved, but submission validates exact IDs and bounded participants", () => {
  const storage = new Storage(); save(storage, scope, { title: "WIP", layerId: "lay", stepId: "blake", participants: "princip" });
  const partial = read(storage);
  assert.equal(partial.input.layerId, "lay");
  assert.throws(() => request(scope, partial.input));
  const long = new Storage(); save(long, scope, { ...input, participants: "principal:1234,".repeat(2100) });
  assert.equal(read(long).input.participants.split(",").length, 2100, "what was saved can be read");
  for (const patch of [{ participants: Array.from({ length: 101 }, (_, n) => `principal:p${n}`).join(",") }, { title: "é".repeat(513) }, { stepId: "HEAD" }, { participants: "principal:alice, not-a-principal" }]) assert.throws(() => request(scope, { ...input, ...patch }));
});

test("proposals and comments share the storage without mixing", () => {
  const storage = new Storage();
  const commentScope = { ...scope, reviewId: "review:one", version: 1 };
  comments.reviewDrafts.save(storage, { id: "comment-test-item-1", scope: commentScope, key: "comment-test-key-1", input: { body: "Separate comment", path: "", line: 1, replyTo: null } }, [], now);
  save(storage);
  assert.equal(list(storage).length, 1);
  assert.equal(comments.reviewDrafts.read(storage, commentScope)[0].input.body, "Separate comment");
});

test("invalid target bindings cannot turn an update into a new review", () => {
  for (const patch of [{ reviewId: null, expectedVersion: 1 }, { reviewId: "review:one", expectedVersion: 0 }, { reviewId: "review:one", expectedVersion: 10001 }, { reviewId: "../other", expectedVersion: 1 }]) {
    assert.throws(() => save(new Storage(), { ...scope, ...patch }));
    assert.throws(() => request({ ...scope, ...patch }, input));
  }
});
