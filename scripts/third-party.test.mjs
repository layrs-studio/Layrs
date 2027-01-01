import test from "node:test";
import assert from "node:assert/strict";
import { chosen, notices } from "./third-party.mjs";

test("a licence that nobody accepted is refused, unless the library leaves the choice", () => {
  assert.deepEqual(chosen("Apache-2.0/MIT"), ["MIT"]);
  assert.deepEqual(chosen("(MIT OR Apache-2.0) AND Unicode-3.0"), ["MIT", "Unicode-3.0"]);
  assert.deepEqual(chosen("GPL-3.0 OR Apache-2.0 WITH LLVM-exception OR Zlib"), ["Zlib"]);
  for (const refused of ["", "GPL-3.0", "MIT AND GPL-3.0", "(MIT AND GPL-3.0) OR AGPL-3.0"]) assert.equal(chosen(refused), undefined, refused);
  const library = { name: "one", version: "1.0.0", license: "GPL-3.0" };
  assert.throws(() => notices([library]), /one 1\.0\.0: GPL-3\.0/);
});
