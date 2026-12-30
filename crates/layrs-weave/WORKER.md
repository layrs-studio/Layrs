# Lens worker

A merge runs the built-in text and code Lenses, or a Lens a project pinned, as
WASM modules in processes of their own. They run on Windows 10+ and on Linux
x86_64; the [README](README.md) says how each platform bounds the process.

Build the worker before the tests that merge with it:
`cargo build -p layrs-weave --bin layrs-lens-worker`, then
`cargo test -p layrs-weave -p layrs-client-core`.

## Host

`wasm_host::WasmHost::open(path, expected_sha256, SandboxLimits)` verifies the
worker image and holds that exact image for its lifetime. The path and expected
digest must come from trusted deployment configuration, never repository files or
remote metadata: no PATH lookup or shell is involved. This is binary pinning, not
a signature-distribution or hardware-attestation system.

`layrs-lens-wasm` compiles the text/code reconciler to `wasm32-unknown-unknown`.
Rebuild the committed module and checksum using
`node crates/layrs-lens-wasm/build-module.mjs` after installing that Rust target.
Then rebuild the worker. Wasmi 0.40 rejects every import and any start function;
no WASI, clock, randomness, environment, network or filesystem API is supplied.
Only input bytes, output bytes and bounded linear memory cross the ABI.

Each invocation uses a fresh process and instance, with an empty environment and
only its three pipes. The process limits cover the complete runtime, while Wasmi
additionally bounds fuel, linear memory, instances, tables and table elements.
Defaults: 256 MiB process memory, 32 MiB linear memory, 100 million fuel, 10
seconds, 16 MiB protocol input/output. There is no native fallback: the file
policy decides whether a trap or a quota violation keeps the file whole or
rejects, and other errors reject. The parent matches the canonical reply against
the exact input, policy and module digest.

One merge runs up to 8 invocations at once, never more than the machine has CPUs.
Each has its own process and the full limits above, so a merge commits at most 8
times the memory of one invocation. The plan is still made in path order: a result
that arrives early waits for its file, and an invocation that fails beside others
is made again alone, so that the outcome and the first error do not depend on
timing. When planning stops, every process is killed and reaped before it returns.

## Receipt

`plan_graph_merge` with `MergeMode::Sandboxed` keeps the configuration of the host
that ran; `NativeWorkspace::preview_sandboxed_merge` exposes it to the native
client, and `accept_merge` persists the Step, View, Operation and Product in one
transaction. The receipt pins the WASM module and records the enforced memory,
deadline and fuel; its policy digest also commits the worker digest, linear-memory
and wire limits. A merge without Lenses, `MergeMode::Structural`, has a receipt
that says so. A receipt validates declared identity and policy; remote trust still
depends on authenticated publication and admission, not on a claim of remotely
proving that an execution happened.
