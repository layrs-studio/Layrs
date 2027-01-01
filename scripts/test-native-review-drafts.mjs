// Device-local storage contract. No network, credentials or browser needed.
import test from "node:test";
import assert from "node:assert/strict";
import { loadUiTypeScript } from "./lib/load-ui-typescript.mjs";
import { MemoryStorage as Storage } from "./lib/memory-storage.mjs";
const { reviewDrafts: drafts, reviewDraftScope: canonical } = loadUiTypeScript("native-review-drafts.ts");
const { DRAFT_MAX_BYTES: MAX, DRAFT_TOTAL_BYTES: TOTAL } = loadUiTypeScript("native-draft-storage.ts");
const KEY = "layrs.review-comment-drafts.v1";
const plain = value => JSON.parse(JSON.stringify(value));
const now = 1800000000000;
const scope = { origin: "https://example.test", principalId: "principal:alice", spaceId: "space:one", reviewId: "review:one", version: 1 };
const input = { body: "À revoir 😀\nDeuxième ligne", path: "src/équipe.ts", line: 42, replyTo: "review-action:original" };
let sequence = 0;
/** Writes a new draft, or goes on with `own`, and returns it. */
const save = (storage, context = scope, value = input, time = now, own = null) =>
  drafts.save(storage, { id: `draft-test-item-${++sequence}`, scope: context, key: own?.key ?? `draft-test-key-${sequence}`, input: value }, own ? [own] : [], time);
const list = (storage, context = scope) => plain(drafts.read(storage, context));
const read = (storage, context) => list(storage, context)[0] ?? null;
const bodies = (storage, context) => list(storage, context).map(({ input }) => input.body).sort();
const content = storage => Object.fromEntries(storage.items);

test("two windows never erase what the other wrote", () => {
  const storage = new Storage();
  const first = save(storage);
  // The other window read the storage just before that draft was written.
  save(Object.create(storage, { length: { value: 0 } }), scope, { ...input, body: "At the same moment" });
  assert.deepEqual(bodies(storage), [input.body, "At the same moment"].sort());

  // The other goes on with the first draft, in one of its own: each replaces only that one.
  const copy = save(storage, scope, first.input, now, { ...first, id: "" });
  assert.equal(copy.key, first.key);
  assert.equal(list(storage).length, 2, "the same words are shown once");
  const longer = save(storage, scope, { ...input, body: "First window, continued" }, now, first);
  assert.deepEqual([first, copy, longer].map(draft => drafts.holds(storage, draft)), [false, true, true]);
  // Sent or deleted, the same words go from both windows, and no others: those written apart stay, even if they are alike.
  const twin = save(storage, scope, copy.input, now, { ...copy, id: "" });
  const alike = save(storage, scope, copy.input);
  drafts.forget(storage, [], copy);
  assert.deepEqual([twin, alike].map(draft => drafts.holds(storage, draft)), [false, true]);
  drafts.forget(storage, [], alike);
  assert.deepEqual(bodies(storage), ["At the same moment", "First window, continued"]);
  // What a window wrote before goes with its last words, stored or not.
  drafts.forget(storage, [longer], { ...longer, input: { ...input, body: "Refused" } });
  assert.deepEqual(bodies(storage), ["At the same moment"]);
});

test("a Unicode reply draft round-trips without any transport or automatic restoration", () => {
  const storage = new Storage();
  const saved = save(storage);
  const { writes } = storage;
  assert.deepEqual(read(storage), plain(saved));
  assert.deepEqual(plain(saved), { id: saved.id, key: saved.key, updatedAt: now, scope, input });
  assert.equal(storage.writes, writes, "reading a recovery candidate never writes or submits it");
  assert.deepEqual(plain(canonical({ ...scope, origin: "https://EXAMPLE.test:443/" })), scope);
});

test("account, origin, Space and review are independent isolation boundaries, which the versions share", () => {
  const storage = new Storage();
  save(storage);
  for (const change of [{ principalId: "principal:bob" }, { origin: "https://other.test" }, { spaceId: "space:two" }, { reviewId: "review:two" }]) {
    const other = { ...scope, ...change };
    assert.equal(read(storage, other), null);
    save(storage, other, { ...input, body: JSON.stringify(change) });
    assert.deepEqual(bodies(storage), [input.body]);
    assert.deepEqual(bodies(storage, other), [JSON.stringify(change)]);
  }
  save(storage, { ...scope, version: 2 }, { ...input, body: "Next version" });
  for (const version of [1, 2, 3]) assert.deepEqual(bodies(storage, { ...scope, version }), ["Next version", input.body].sort());
});

test("no draft goes with time, whatever the clock says", () => {
  const storage = new Storage();
  const year = 365 * 24 * 60 * 60 * 1000;
  const times = [now, now - 50 * year, now + 50 * year];
  const written = times.map(time => save(storage, scope, { ...input, body: String(time) }, time));
  save(storage, { ...scope, reviewId: "review:two" });
  assert.deepEqual(written.map(draft => drafts.holds(storage, draft)), [true, true, true]);
  assert.deepEqual(list(storage).map(({ updatedAt }) => updatedAt), times.sort((left, right) => right - left), "the last one written comes first");
});

test("only whitelisted draft fields persist, never extra session properties", () => {
  const storage = new Storage();
  const { key } = save(storage, { ...scope, token: "sentinel-scope-secret" }, { ...input, accessToken: "sentinel-input-secret", password: "sentinel-password" });
  const [stored] = Object.values(content(storage));
  assert.ok(!stored.includes("sentinel"));
  assert.deepEqual(JSON.parse(stored), { key, updatedAt: now, scope, input });
});

test("neither a line number without its file nor an answer without words is kept", () => {
  assert.deepEqual(plain(drafts.clean({ ...input, path: "" })), { ...input, path: "", line: 1 });
  assert.equal(drafts.clean({ ...input, body: "" }).replyTo, input.replyTo);
  assert.equal(drafts.clean({ ...input, body: "", path: "" }).replyTo, null);
});

test("malformed scopes cannot share or escape an authenticated context", () => {
  for (const patch of [{ origin: "http://example.test" }, { origin: "https://name:password@example.test" }, { origin: "https://example.test/other" },
    { origin: "https://example.test/?q=a" }, { origin: "https://example.test/#fragment" }, { principalId: "" }, { principalId: "principal:a/b" },
    { reviewId: "space:one" }, { spaceId: "../space" }, { version: 0 }, { version: 10002 }, { version: 1.5 }]) {
    const storage = new Storage();
    assert.throws(() => save(storage, { ...scope, ...patch }));
    assert.equal(storage.length, 0);
  }
});

test("a draft that cannot be read is left as it is and hides no other", () => {
  const storage = new Storage();
  const { id } = save(storage);
  const valid = { key: "a-valid-draft-key", updatedAt: now, scope, input };
  const unreadable = ["{", "null", ...[{ key: "short" }, { updatedAt: 8.64e15 + 1 }, { updatedAt: null }, { scope: { ...scope, spaceId: "../space" } }, { input: { ...input, line: 0 } }].map(patch => JSON.stringify({ ...valid, ...patch }))];
  unreadable.forEach((value, index) => storage.setItem(`${KEY}:unreadable-draft-${index}`, value));
  // The former format, a single item for every draft, is not read either.
  const former = JSON.stringify({ schema: KEY, entries: [{ scope, draft: { ...input, updatedAt: now, idempotencyKey: "a-former-draft-key" } }] });
  storage.setItem(KEY, former);
  assert.deepEqual(list(storage).map(({ id }) => id), [id]);
  save(storage, { ...scope, version: 2 });
  drafts.forget(storage, [], { key: "a-former-draft-key", scope, input });
  unreadable.forEach((value, index) => assert.equal(storage.getItem(`${KEY}:unreadable-draft-${index}`), value));
  assert.equal(storage.getItem(KEY), former);
  // Its window does not count on it either.
  const own = save(storage);
  storage.setItem(`${KEY}:${own.id}`, "{");
  assert.equal(drafts.holds(storage, own), false);
});

test("a draft whose item is written otherwise is read, held and removed like any other", () => {
  const storage = new Storage();
  const item = `${KEY}:a-window.a-draft`;
  const text = JSON.stringify({ input, scope, updatedAt: now, other: true, key: "a-valid-draft-key" }, null, 2);
  for (const go of [(storage, draft) => drafts.forget(storage, [], draft), (storage, draft) => drafts.save(storage, { ...draft, id: "a-window.the-next" }, [draft], now)]) {
    storage.setItem(item, text);
    const [draft] = list(storage);
    assert.equal(draft.input.body, input.body);
    assert.equal(drafts.holds(storage, draft), true);
    go(storage, draft);
    assert.equal(storage.getItem(item), null);
  }
});

test("UTF-8 entry limit counts bytes and failure preserves the previous draft", () => {
  const storage = new Storage();
  save(storage);
  const before = content(storage);
  assert.throws(() => save(storage, scope, { ...input, body: "é".repeat(MAX / 2) }));
  assert.throws(() => save(storage, scope, { ...input, path: "x".repeat(4097) }));
  assert.throws(() => save(storage, scope, { ...input, line: 2000001 }));
  assert.deepEqual(content(storage), before);
});

test("the total byte budget refuses growth without evicting other drafts", () => {
  const storage = new Storage();
  const text = letter => ({ ...input, body: letter.repeat(60000) });
  const saved = [1, 2, 3].map(version => save(storage, { ...scope, version }, text("x")));
  // The place of the former words is room for those that follow them.
  save(storage, { ...scope, version: 4 }, text("x"), now, save(storage, { ...scope, version: 4 }, { ...input, body: "x".repeat(30000) }));
  const before = content(storage);
  assert.throws(() => save(storage, { ...scope, version: 5 }, text("x")));
  assert.deepEqual(content(storage), before);
  // A draft that another window deleted leaves no room once it is taken.
  drafts.forget(storage, [saved[0]]);
  const last = save(storage, scope, text("y"));
  assert.throws(() => save(storage, scope, { ...input, body: "z".repeat(30000) }, now, saved[0]));
  // Two windows that write at the same moment can pass the limit: each goes on with its draft, as long as it does not grow.
  save(Object.create(storage, { length: { value: 0 } }), scope, text("w"));
  const continued = save(storage, scope, text("z"), now, last);
  assert.throws(() => save(storage, scope, { ...input, body: "z".repeat(60001) }, now, continued));
  assert.equal(list(storage).length, 5);
});

test("unavailable browser storage propagates a recoverable failure without deleting data", () => {
  const storage = new Storage();
  save(storage);
  const before = content(storage);
  storage.setItem = () => { throw new Error("QuotaExceededError"); };
  assert.throws(() => save(storage, scope, { ...input, body: "new unsaved text" }), /QuotaExceededError/);
  assert.deepEqual(content(storage), before);
  assert.equal(read(storage).input.body, input.body);
});

test("the former words only go once those that take their place are read again", () => {
  const storage = new Storage();
  const former = save(storage);
  const before = content(storage);
  storage.setItem = () => {};
  assert.throws(() => save(storage, scope, { ...input, body: "Never written" }, now, former));
  assert.deepEqual(content(storage), before);
});

test("words that are stored are not refused because the former ones stay", () => {
  const storage = new Storage();
  const former = save(storage);
  storage.removeItem = () => { throw new Error("SecurityError"); };
  const longer = save(storage, scope, { ...input, body: "Continued" }, now, former);
  assert.deepEqual([former, longer].map(draft => drafts.holds(storage, draft)), [true, true]);
});
