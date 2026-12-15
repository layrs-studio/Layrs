import test from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, readdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { compiledResources, sourceTreeDigest } from "./package-source.mjs";

const verifier = fileURLToPath(new URL("./verify-native-package.mjs", import.meta.url));
test("package verification rejects corruption, unexpected entries and traversal", () => {
  const root = mkdtempSync(join(tmpdir(), "layrs-package-check-"));
  try {
    const bytes = Buffer.from("a binary candidate\0\xff");
    const file = { path: "layrs", bytes: bytes.length, sha256: createHash("sha256").update(bytes).digest("hex") };
    const manifest = { schema: "layrs.native-distribution.v1", target: "fixture", profile: "dev", signature: "unsigned", files: [file] };
    const save = () => writeFileSync(join(root, "manifest.json"), JSON.stringify(manifest));
    const verify = () => spawnSync(process.execPath, [verifier, root], { encoding: "utf8" });
    save(); writeFileSync(join(root, "layrs"), bytes);
    assert.equal(verify().status, 0);
    writeFileSync(join(root, "layrs"), Buffer.alloc(bytes.length));
    assert.match(verify().stderr, /Checksum mismatch/);
    writeFileSync(join(root, "layrs"), bytes);
    writeFileSync(join(root, "injected"), "unexpected");
    assert.match(verify().stderr, /Unexpected package entry/);
    rmSync(join(root, "injected"));
    for (const path of ["../outside", "..\\outside", "C:outside", "..", "manifest.json"]) {
      file.path = path; save();
      assert.match(verify().stderr, /Unsafe or duplicate/);
    }
    file.path = "layrs"; manifest.files.push({ ...file }); save();
    assert.match(verify().stderr, /Unsafe or duplicate/);
  } finally { rmSync(root, { recursive: true, force: true }); }
});

test("source provenance changes with source bytes, not generated output", () => {
  const root = mkdtempSync(join(tmpdir(), "layrs-source-check-"));
  try {
    writeFileSync(join(root, "source.rs"), "first");
    const before = sourceTreeDigest(root, ["source.rs"]);
    writeFileSync(join(root, "unrelated.log"), "build diagnostics");
    assert.equal(sourceTreeDigest(root, ["source.rs"]), before);
    writeFileSync(join(root, "source.rs"), "other");
    assert.notEqual(sourceTreeDigest(root, ["source.rs"]), before);
  } finally { rmSync(root, { recursive: true, force: true }); }
});

// Drops #[cfg(test)] modules: what they include never reaches a binary.
function withoutTestModules(source) {
  let kept = "", index = 0;
  for (const match of source.matchAll(/#\[cfg\(test\)\]\s*mod\s+\w+\s*\{/g)) {
    if (match.index < index) continue;
    kept += source.slice(index, match.index);
    let depth = 1;
    index = match.index + match[0].length;
    while (depth > 0 && index < source.length) depth += { "{": 1, "}": -1 }[source[index++]] ?? 0;
  }
  return kept + source.slice(index);
}

test("files compiled in from outside crates are hashed for provenance and trigger native packaging", () => {
  const root = fileURLToPath(new URL("..", import.meta.url));
  const compiled = new Set();
  // Every include_str!/include_bytes! outside test code that leaves crates/.
  (function visit(directory) {
    for (const entry of readdirSync(directory, { withFileTypes: true })) {
      const path = join(directory, entry.name);
      if (entry.isDirectory()) {
        if (!["target", "tests"].includes(entry.name)) visit(path);
      } else if (entry.name.endsWith(".rs") && entry.name !== "tests.rs") {
        for (const [, included] of withoutTestModules(readFileSync(path, "utf8")).matchAll(/include_(?:str|bytes)!\(\s*"([^"]+)"/g)) {
          const file = relative(root, resolve(dirname(path), included)).replaceAll("\\", "/");
          if (!file.startsWith("crates/")) compiled.add(file);
        }
      }
    }
  })(join(root, "crates"));
  assert.deepEqual([...compiled].sort(), [...compiledResources].sort());
  const workflow = readFileSync(join(root, ".github/workflows/native-packaging.yml"), "utf8");
  for (const file of compiledResources) assert.ok(workflow.includes(`"${file}"`), `native-packaging.yml does not run when ${file} changes`);
});
