import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const script = new URL("./check-migrations.mjs", import.meta.url);

test("a migration and its checksum rewritten together fail against the base manifest, an appended one passes", (t) => {
  const root = mkdtempSync(join(tmpdir(), "layrs-migrations-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const migrations = join(root, "crates/layrs-store-server/migrations");
  const manifest = join(root, "scripts/migrations.lock.json");
  mkdirSync(migrations, { recursive: true });
  mkdirSync(join(root, "scripts"));
  copyFileSync(script, join(root, "scripts/check-migrations.mjs"));
  const check = (...args) => spawnSync(process.execPath, ["scripts/check-migrations.mjs", ...args], { cwd: root, encoding: "utf8" });
  const git = (...args) => assert.equal(spawnSync("git", ["-c", "user.name=test", "-c", "user.email=test@example.invalid", "-c", "core.autocrlf=false", "-c", "commit.gpgSign=false", ...args], { cwd: root }).status, 0);

  writeFileSync(join(migrations, "0001_baseline.sql"), "CREATE TABLE a (id int);\n");
  assert.equal(check("--append").status, 0);
  git("init", "--quiet");
  git("add", ".");
  git("commit", "--quiet", "-m", "base");

  // Rewrite the published migration and refresh its checksum in the same change.
  const rewritten = "CREATE TABLE a (id bigint);\n";
  writeFileSync(join(migrations, "0001_baseline.sql"), rewritten);
  const locked = JSON.parse(readFileSync(manifest, "utf8"));
  locked.migrations[0].sha256 = createHash("sha256").update(rewritten, "utf8").digest("hex");
  writeFileSync(manifest, `${JSON.stringify(locked, null, 2)}\n`);
  assert.equal(check().status, 0, "the revision's own manifest cannot see the rewrite");
  const refused = check("--base", "HEAD");
  assert.equal(refused.status, 1);
  assert.match(refused.stderr, /published manifest entry was rewritten: 0001_baseline\.sql/);

  git("checkout", "--quiet", "--", ".");
  writeFileSync(join(migrations, "0002_next.sql"), "CREATE TABLE b (id int);\n");
  assert.equal(check("--append").status, 0);
  const appended = check("--base", "HEAD");
  assert.equal(appended.status, 0, appended.stderr);
  assert.equal(check("--base", "missing-revision").status, 1);
});
