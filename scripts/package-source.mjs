import { createHash } from "node:crypto";
import { lstatSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";

// Files outside crates/ that Rust sources compile in with include_str! or
// include_bytes!. Package provenance hashes them with the Rust sources, and
// .github/workflows/native-packaging.yml runs when one changes; the test in
// scripts/verify-native-package.test.mjs keeps the three aligned.
export const compiledResources = [
  "deploy/lens-runtime.html",
  "deploy/lenses/builtin-packets.json",
  "packages/ui/src/assets/layrs-icon.svg",
  "packages/ui/src/foundation/tokens.css",
];
export const rustSourceInputs = ["crates", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml", ...compiledResources];

// Build outputs written inside the source tree. The Desktop build script copies
// the exact Lens worker here and bakes its digest into the binary.
const generatedFiles = new Set(["apps/studio-desktop/src-tauri/resources/layrs-lens-worker.exe"]);

// Hash source bytes, including uncommitted files, while excluding build outputs.
export function sourceTreeFiles(root, inputs) {
  const files = new Map();
  function visit(relative) {
    if (generatedFiles.has(relative)) return;
    const path = join(root, relative);
    const stat = lstatSync(path);
    if (stat.isSymbolicLink()) throw new Error(`Source symlink is not supported for distribution: ${relative}`);
    if (stat.isDirectory()) {
      for (const name of readdirSync(path).sort()) {
        if (["target", "node_modules", ".git", "dist", "gen", "build", "tmp"].includes(name)) continue;
        visit(`${relative}/${name}`);
      }
    } else if (stat.isFile()) {
      files.set(relative, createHash("sha256").update(readFileSync(path)).digest("hex"));
    }
  }
  for (const input of inputs) visit(input);
  return files;
}

export function sourceTreeDigest(root, inputs) {
  return digestFiles(sourceTreeFiles(root, inputs));
}

export function digestFiles(files) {
  const hash = createHash("sha256");
  for (const [relative, digest] of files) hash.update(`${relative}\0${digest}\n`);
  return hash.digest("hex");
}

// Name the paths a build touched so a refused package points at its cause.
export function sourceTreeChanges(before, after) {
  const changes = [];
  for (const [relative, digest] of after) {
    if (!before.has(relative)) changes.push(`added ${relative}`);
    else if (before.get(relative) !== digest) changes.push(`modified ${relative}`);
  }
  for (const relative of before.keys()) if (!after.has(relative)) changes.push(`removed ${relative}`);
  return changes;
}
