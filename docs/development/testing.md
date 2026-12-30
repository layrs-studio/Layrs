# Development And Testing

For the current server and Web, run `npm run dev` with Node.js 22+ and Docker
Desktop in Linux container mode. The default URL is `https://localhost:19443`;
the launcher prints the actual URL and credential-file path. It builds the
applications in containers. Stop with `npm run dev:down`, preserving data.
See the [local server guide](local-server.md).

For source development and the checks below, install the pinned toolchain
(`rust-toolchain.toml`), Node.js and pnpm 9.15.0, then run
`pnpm install --frozen-lockfile`. Start Desktop with `pnpm dev:studio-desktop`.

## Canonical Trust Gate

On Windows, run every required test with:

```powershell
pnpm test
```

This deliberately runs all of the following:

1. migration checksums, Rust format and Clippy with warnings denied;
2. every TypeScript workspace check, both Studio production builds and the
   Node script tests, the Lens schema among them;
3. the whole Rust workspace against mandatory disposable PostgreSQL;
4. Studio Desktop Tauri shell tests;
5. both renderer projects, real native Desktop and real Studio Web.

The shared-client and limited-access recipes are explicit extra modes; their
coverage is not implied by the default command. See the [matrix](test-matrix.md).

`pnpm test` does not silently skip the Windows-native suite on another OS. CI
uses explicit platform jobs: Linux proves static/PostgreSQL/Web behavior and
Windows proves the native Tauri app.

## Static Gates

```powershell
pnpm check
pnpm format:check
pnpm lint:rust
pnpm check:typescript
pnpm build:apps
```

`pnpm check` runs every command above. Clippy warnings are failures, not
background noise.

## Local Durability And CLI

These are the highest-priority focused tests:

```powershell
pnpm test:core
cargo test -p layrs-cli --test local_data_safety -- --test-threads=1
```

They cover init, diff, Step creation, pending publish, Layer switching,
compaction and no-loss behavior. A failing temporary Local Space should remain
on disk for inspection. The feature matrix lives in
[`test-matrix.md`](test-matrix.md).

## Rust And PostgreSQL

```powershell
pnpm test:rust
pnpm test:postgres
pnpm test:tauri
```

`test:rust` starts an isolated `postgres:16.14-alpine3.23` container when no
database URL is supplied, then runs the whole Rust workspace and the ignored
PostgreSQL tests that `scripts/test-native-postgres.mjs` runs. `test:postgres`
runs only `layrs-server` and those tests.

On Linux, the test of the desktop keyring runs in a session of its own and never
opens yours. It needs `dbus`, `gnome-keyring` and `libsecret-1-0`:

```sh
cargo test -p layrs-client-core --test secret_store -- --ignored
```

To provide a database instead, it must be disposable and explicit:

```powershell
$env:LAYRS_TEST_DATABASE_URL = "postgres://layrs:layrs@127.0.0.1:55432/layrs_test"
$env:LAYRS_TEST_DATABASE_ISOLATED = "1"
pnpm test:postgres
```

Without the isolation acknowledgement, the command fails before mutation.
Use `RUST_TEST_THREADS=1` until all temp-path-sensitive tests are parallel-safe.

## TypeScript And Builds

```powershell
pnpm check:typescript
pnpm build:apps
```

`pnpm test:node` runs the Node script tests, among them the published Lens
schema against the shared fixtures.

## Migration Integrity

Published migrations are append-only and protected by
`scripts/migrations.lock.json`.

```powershell
pnpm check:migrations
pnpm migrations:append
```

`check:migrations` fails if a known migration changed or disappeared, or if a
new migration is not recorded. `migrations:append` adds only higher sequence
numbers and refuses to replace an existing checksum. This accepts a legitimate
new migration without permitting a historical rewrite.

CI also runs `node scripts/check-migrations.mjs --base <revision>` against the
base of the change: the pull request base, or the commit main held before a
push. The manifest that base published must stay an exact prefix of the
proposed one, so a migration and its checksum cannot be rewritten together.
No CI job yet upgrades a database populated by the previous release; the
server tests apply the current migrations to a fresh database.

## Playwright UI Tests

```powershell
pnpm test:desktop
pnpm test:desktop:ci
pnpm test:web:ci
pnpm test:e2e:renderer
```

Desktop-native tests open the real Tauri app and drive the visible UI through
WebView2 CDP. Renderer mocks are allowed only for non-critical presentation;
source-control workflows require the native app.

CI-mode Playwright has zero retries. Each target writes to its own
`test-results/<target>` and `playwright-report/<target>` directory. Failed
traces, screenshots and videos are retained as CI artifacts for 14 days.

## Long Drills

These run by hand, on disposable data. Keep their reports outside the
repository. The variables are described in
[environment variables](environment-variables.md).

### Large files over HTTPS

Publishes, clones and receives one large file between two native clients and a
real server.

```powershell
cargo test --offline -p layrs-server --test native_clients_v3 --no-run
$env:LAYRS_TEST_DATABASE_URL = "<private URL of a disposable database>"
node scripts/test-native-streaming-volume.mjs --binary <test executable> --report <new file>.jsonl --sizes 100,1024
```

- `--sizes` takes `100`, `1024` or both, in MiB. `--timeout-minutes` is 90 by
  default and 180 at most. `--restore` adds the restore of the first Step;
  without it that phase is reported as `skipped`.
- The report must not exist. The output of the test goes to `<report>.log`, up
  to 16 MiB. The report names the SHA-256 of the executable.
- Content is unique in each block of 1 MiB. The phases are: capture, publish,
  clone, check of bytes and FileId, receive without change (no new Operation),
  edit of one block, capture, publish, receive.
- Each phase is written and synced when it starts and ends. After a brutal stop
  the last phase stays `running`: that run proves nothing past it.
- Memory is sampled every 50 ms for the one process that holds the server and
  the clients. PostgreSQL and the cache of the system are not counted, and macOS
  has no counters.

Reference, debug build, 20 September 2026: 100 MiB in 143 s with a peak of
54.7 MiB of resident memory, 1 GiB in 1,093 s with 59.6 MiB. Memory must not
follow the size of the file. These times are not a budget.

### PostgreSQL with a full disk

`node scripts/test-postgres-disk-full.mjs` fills the volume of its own container
during a publication, then frees it and retries. It needs an extracted native
package (`LAYRS_TEST_NATIVE_PACKAGE`) and Docker (`LAYRS_TEST_DOCKER_CONFIG`,
`LAYRS_TEST_DOCKER_HOST`). The data are on a tmpfs of 256 MiB: never restart the
container to recover, that would destroy them.

## CI Jobs

`Plan` selects the jobs each run needs (`scripts/ci-plan.mjs`); the others run
in parallel.

- `Linux / static gates`: static checks, Node script tests, Rust doctests.
- `Linux / Rust workspace`: all workspace Rust tests that need no database.
- `Linux / native PostgreSQL`: native install, then the server tests of
  `scripts/test-native-postgres.mjs`, the two TLS clients in a job of their own.
- `Linux / disk-full and GC drills`: real disk-full refusal and GC recovery.
- `Linux / Studio Web`: renderer suites and real native Studio Web tests.
- `Windows / Tauri shell`: Desktop typecheck, Tauri shell tests, packaged WASM
  guest audit.
- `Windows / Desktop installer`: the release MSI candidate, built on pushes and
  on pull requests that touch packaging.
- `Windows / native Desktop UI`: real native Desktop UI tests.

Actions are pinned by commit SHA. The test PostgreSQL image is pinned in
`scripts/test-postgres.mjs`; override it with `LAYRS_TEST_POSTGRES_IMAGE`.

## Testing Priorities

1. No local data loss.
2. Correct shared behavior through `layrs-client-core`.
3. CLI black-box parity.
4. Server permissions and sync on real PostgreSQL.
5. UI behavior and accessibility.
