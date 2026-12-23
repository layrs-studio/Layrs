import { run } from "./lib/run.mjs";

const steps = [
  {
    label: "Static trust gates",
    command: "pnpm",
    args: ["run", "check"]
  },
  // The same command runs in CI (trust-gates.yml, static gates).
  {
    label: "Node script tests",
    command: "pnpm",
    args: ["run", "test:node"]
  },
  {
    label: "Rust workspace with mandatory PostgreSQL",
    command: "pnpm",
    args: ["run", "test:rust"]
  },
  {
    label: "Studio Desktop Tauri shell",
    command: "pnpm",
    args: ["run", "test:tauri"]
  },
  {
    label: "Desktop and Studio Web renderer UI",
    command: "pnpm",
    args: ["run", "test:e2e:renderer"]
  },
  {
    label: "Studio Desktop native UI",
    command: "pnpm",
    args: ["run", "test:desktop:ci"]
  },
  {
    label: "Studio Web",
    command: "pnpm",
    args: ["run", "test:web:ci"]
  }
];

if (process.platform !== "win32" && process.env.LAYRS_ALLOW_PLATFORM_PARTIAL !== "1") {
  throw new Error(
    "The canonical `pnpm test` gate includes the native Windows Desktop suite. " +
      "Run it on Windows, or set LAYRS_ALLOW_PLATFORM_PARTIAL=1 only for a documented platform-specific CI job."
  );
}

if (process.platform !== "win32") {
  const nativeStep = steps.findIndex((step) => step.label === "Studio Desktop native UI");
  if (nativeStep >= 0) {
    steps.splice(nativeStep, 1);
  }
}

for (const step of steps) {
  console.log(`\nLayrs test: ${step.label}`);
  await run(step.command, step.args);
}

console.log("\nLayrs test: all suites passed.");
