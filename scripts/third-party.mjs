// Writes THIRD-PARTY.txt, which goes with every distributed artifact: the licences of the
// libraries in the programs and in the pages. With --check, refuses a file that is not up
// to date. A licence that is not `accepted` is refused. That list is
// kept by hand: to add one is a decision.
import { spawnSync } from "node:child_process";
import { readFileSync, readdirSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

// In the order of preference, where a library leaves the choice, with words of its text.
const accepted = new Map([
  ["MIT", /Permission is hereby granted, free of charge, to any person obtaining/],
  ["ISC", /Permission to use, copy, modify, and(\/or)? distribute this software/],
  ["Apache-2.0", /Apache License,? Version 2\.0/i],
  ["BSD-2-Clause", /Redistributions in binary form must reproduce/],
  ["BSD-3-Clause", /Neither the name.* of .* may be used to endorse/],
  ["Zlib", /The origin of this software must not be misrepresented/],
  ["Unicode-3.0", /UNICODE LICENSE V3/],
  ["CDLA-Permissive-2.0", /Community Data License Agreement/],
  ["OFL-1.1", /SIL OPEN FONT LICENSE/],
  // Asks for the place of the source: each library is listed with its own. If one is ever
  // changed for Layrs, its changed files have to be published.
  ["MPL-2.0", /Mozilla Public License,? Version 2\.0/i],
]);

const programs = [
  { manifest: "Cargo.toml", names: ["layrs-cli", "layrs-server", "layrs-runner", "layrs-weave"] },
  { manifest: "apps/studio-desktop/src-tauri/Cargo.toml", names: ["layrs-studio-desktop"] },
];
const platforms = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"];

/// The accepted licences that an expression asks for, or undefined. `A/B` is an old `A OR B`.
export function chosen(expression) {
  const words = expression.replaceAll("/", " OR ").match(/[()]|[^\s()]+/g) ?? [];
  const order = [...accepted.keys()];
  const rank = (ids) => Math.max(...ids.map((id) => order.indexOf(id)));
  const one = () => {
    let word = words.shift();
    if (word === "(") {
      const inside = any();
      words.shift();
      return inside;
    }
    while (words[0] === "WITH") word += ` ${words.shift()} ${words.shift()}`;
    return accepted.has(word) ? [word] : undefined;
  };
  const all = () => {
    let ids = one();
    while (words[0] === "AND") {
      words.shift();
      const next = one();
      ids = ids && next && [...ids, ...next];
    }
    return ids;
  };
  const any = () => {
    let best = all();
    while (words[0] === "OR") {
      words.shift();
      const next = all();
      if (next && (!best || rank(next) < rank(best))) best = next;
    }
    return best;
  };
  return any();
}

/// The texts of the licence files of a package, those of sources copied in it too.
function textsIn(folder) {
  const files = readdirSync(folder, { recursive: true, withFileTypes: true });
  const isText = (file) => file.isFile() && /^(licen[cs]e|copying|notice|ofl)/i.test(file.name) && !/\.(rs|py|js|html)$/.test(file.name);
  const paths = files.filter(isText).map((file) => join(file.parentPath, file.name)).filter((path) => !path.slice(folder.length).includes("node_modules"));
  return paths.sort().map((path) => ({ isOwn: dirname(path) === folder, text: readFileSync(path, "utf8").replaceAll("\r\n", "\n").trim() }));
}

function output(root, command, argv) {
  const result = spawnSync(command, argv, { cwd: root, encoding: "utf8", maxBuffer: 256 * 1024 * 1024, shell: process.platform === "win32" });
  if (result.error || result.status !== 0) throw new Error(`${command} ${argv[0]} failed: ${result.error?.message ?? result.stderr}`);
  return JSON.parse(result.stdout);
}

function crates(root) {
  const found = new Map();
  for (const { manifest, names } of programs) {
    for (const platform of platforms) {
      const metadata = output(root, "cargo", ["metadata", "--locked", "--format-version", "1", "--manifest-path", manifest, "--filter-platform", platform]);
      const packages = new Map(metadata.packages.map((one) => [one.id, one]));
      const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
      const pending = metadata.workspace_members.filter((id) => names.includes(packages.get(id).name));
      const seen = new Set();
      while (pending.length) {
        const id = pending.pop();
        if (seen.has(id)) continue;
        seen.add(id);
        const { name, version, source, license, authors, manifest_path } = packages.get(id);
        if (source) found.set(`${name} ${version}`, { name, version, license, by: authors.join(", "), url: `https://crates.io/crates/${name}/${version}`, folder: dirname(manifest_path) });
        // Neither what only builds or tests a program.
        pending.push(...nodes.get(id).deps.filter((dep) => dep.dep_kinds.some(({ kind }) => kind === null)).map((dep) => dep.pkg));
      }
    }
  }
  return [...found.values()];
}

function modules(root) {
  const licences = output(root, "pnpm", ["licenses", "list", "--prod", "--json"]);
  return Object.values(licences).flat().flatMap(({ name, versions, paths, license, author }) =>
    versions.map((version, at) => ({ name, version, license, by: author ?? "", url: `https://www.npmjs.com/package/${name}/v/${version}`, folder: paths[at] })));
}

/// The notices of `libraries`: each text once, after the libraries that it is of.
export function notices(libraries) {
  const refused = libraries.filter(({ license }) => !chosen(license ?? ""));
  if (refused.length) throw new Error(`Licences to decide on:\n${refused.map(({ name, version, license }) => `  ${name} ${version}: ${license}`).join("\n")}`);
  const texts = new Map();
  const add = (text, line) => {
    const key = text.replace(/\s+/g, " ");
    if (!texts.has(key)) texts.set(key, { text, lines: new Set() });
    texts.get(key).lines.add(line);
  };
  for (const { name, version, license, by, url, folder } of libraries) {
    const files = textsIn(folder);
    const line = `${name} ${version} (${url})`;
    for (const { text } of files.filter(({ isOwn }) => !isOwn)) add(text, `${line}, in a part of it`);
    for (const id of chosen(license)) {
      const own = files.filter(({ isOwn, text }) => isOwn && accepted.get(id).test(text.replace(/\s+/g, " ")));
      for (const { text } of own) add(text, line);
      if (!own.length) add(`This library comes without a text of its licence, ${id}: see those of the others under it.`, `${line}${by && `, by ${by}`}`);
    }
  }
  const parts = [...texts.values()].map(({ text, lines }) => `${[...lines].sort().join("\n")}\n\n${text}\n`);
  return `Layrs contains these libraries, each under the licence that follows it.\n\n${parts.sort().join(`\n${"-".repeat(80)}\n\n`)}`;
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");
  const file = join(root, "THIRD-PARTY.txt");
  const text = notices([...crates(root), ...modules(root)]);
  if (!process.argv.includes("--check")) writeFileSync(file, text);
  else if (readFileSync(file, "utf8").replaceAll("\r\n", "\n") !== text) throw new Error("THIRD-PARTY.txt is not up to date: run `node scripts/third-party.mjs` and read what changed");
}
