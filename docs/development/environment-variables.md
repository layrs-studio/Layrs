# Environment variables

The `LAYRS_*` variables that the code reads. An unknown or invalid value is
ignored unless said otherwise.

## Client: CLI, Desktop and local Store

| Variable | Effect | Default |
| --- | --- | --- |
| `LAYRS_STORE_FORMAT` | Format that `init` creates: `2`, `6`, `7` or `8`. Existing Stores keep theirs. | 5, also for any other value |
| `LAYRS_AUTO_MAINTENANCE` | `0` starts no detached maintenance, from the CLI or Desktop | enabled |
| `LAYRS_CAS_INLINE_MAX` | Largest pack kept in SQLite, in bytes. `0`: always a file. At most 1 MiB. | 262144 |
| `LAYRS_CAS_BATCH_DURABILITY` | `per-object` flushes each object, `coalesced` once per batch | chosen from the volume |
| `LAYRS_ROOM_WARM_BYTES` | Bytes of small files written when a virtual Room is created. `0`: every file is virtual. | 268435456 |
| `LAYRS_SERVER_ENDPOINT` | Server of the `remote` commands without `--endpoint` | none |
| `LAYRS_LENS_WORKER`, `LAYRS_LENS_WORKER_SHA256` | Worker for lens merges: absolute path and digest, both or neither | Desktop sets its own |

Diagnostics:

| Variable | Effect |
| --- | --- |
| `LAYRS_PERF=1` | Time and count of each span, on stderr at the end |
| `LAYRS_PERF_OUT=FILE` | The same, appended to a file (for a process without stderr) |
| `LAYRS_PERF_TRACE=FILE` | With `LAYRS_PERF`, the timeline of the spans of 0.1 ms or more, one JSON line per process |

`LAYRS_DESKTOP_LENS_WORKER` names the worker that a Desktop build embeds.

## Runner

| Variable | Effect |
| --- | --- |
| `LAYRS_RUNNER_TOKEN_FILE` | File holding the token (required) |
| `LAYRS_CA_FILE` | Private certificate authority of the server, PEM |
| `LAYRS_RUNNER_DOCKER_CONFIG`, `LAYRS_RUNNER_DOCKER_HOST` | Docker client configuration and engine |

## Server

An invalid value stops the server. The secrets marked (F) also accept
`<NAME>_FILE`. See the [self-hosting guide](../../deploy/selfhost/README.md).

| Variables | Use |
| --- | --- |
| `LAYRS_PUBLIC_URL`, `LAYRS_DATABASE_URL` (F), `LAYRS_CAS_ROOT`, `LAYRS_DEPLOYMENT_ID`, `LAYRS_STORE_ID`, `LAYRS_SIGNING_KEY` (F) | Required |
| `LAYRS_BOOTSTRAP_SECRET` (F) | First `initialize` only |
| `LAYRS_SERVER_ADDR`, `LAYRS_ALLOW_LOOPBACK_HTTP` | Listening address; plain HTTP on loopback only |
| `LAYRS_RUNTIME_ROLE` | PostgreSQL role of the running server |
| `LAYRS_MULTI_ORGANISATION_ENABLED`, `LAYRS_PERSONAL_PROJECTS_ENABLED` | [Project contexts](../contracts/project-contexts.md) |
| `LAYRS_LENS_TRUSTED_KEYS` | [Lens distribution](../contracts/lens-distribution-v1.md) |
| `LAYRS_CAS_MAX_TOTAL_BYTES`, `_TOTAL_OBJECTS`, `_SPACE_BYTES`, `_SPACE_OBJECTS` | Quotas |
| `LAYRS_STORAGE_{QUOTA,VOLUME}_{WARN,CRITICAL}_PERCENT`, `LAYRS_STORAGE_DATABASE_{WARN,CRITICAL}_BYTES` | [Storage alerts](../../deploy/selfhost/STORAGE-BUDGET.md) |
| `LAYRS_WEBHOOK_ALLOWED_ORIGINS`, `_PRIVATE_ORIGINS`, `_CA_FILE` | Webhook targets |

Compose and the backup script add `LAYRS_HOST`, `LAYRS_IMAGE_TAG`,
`LAYRS_BACKUP_ROOT`, `LAYRS_BACKUP_PATH` and `LAYRS_SERVER_EXECUTABLE`. The local
launcher reads `LAYRS_DEV_INSTANCE` and `LAYRS_DEV_PORT`
([local server](local-server.md)).

## Tests

Database and containers:

| Variable | Use |
| --- | --- |
| `LAYRS_TEST_DATABASE_URL`, `LAYRS_TEST_DATABASE_ISOLATED=1` | A disposable database, and the statement that it is one |
| `LAYRS_V3_TEST_DATABASE_URL` | Database of `v3_pg_services` |
| `LAYRS_TEST_POSTGRES_IMAGE`, `LAYRS_TEST_RUNNER_IMAGE` | Other images |
| `LAYRS_TEST_DOCKER_CONFIG`, `LAYRS_TEST_DOCKER_HOST` | Docker of the drills |
| `LAYRS_TEST_PG_CONTAINER` | Container of the backup drill |
| `LAYRS_TEST_NATIVE_PACKAGE` | Extracted package, for `test-postgres-disk-full.mjs` |
| `LAYRS_TEST_HTTPS_PORT`, `LAYRS_UPGRADE_LINUX_IMAGE` | `test-selfhost.mjs`, `test-native-upgrade-linux.mjs` |
| `LAYRS_LINUX_*` | Caches and toolchain of the Linux drills |

Volumes and limits:

| Variable | Use |
| --- | --- |
| `LAYRS_VFS_TEST_PARENT` | Existing disposable folder on local NTFS, for the ignored virtual Room tests |
| `LAYRS_TEST_SECOND_VOLUME` | Folder on another volume |
| `LAYRS_TEST_TMPFS_ROOT` | Small volume, set by `test-linux-disk-full.mjs` |
| `LAYRS_TEST_ACQUISITION_MS`, `LAYRS_TEST_HISTORY_LIMIT` | Shorter wait and history bound, debug builds only |

`native_clients_v3` runs only one recipe when one of these is set:
`LAYRS_TEST_CONTENT_ACL_ONLY`, `_DURABLE_DOWNLOAD_ONLY`,
`_EMPTY_PROJECT_CLONE_ONLY`, `_FETCH_PAGINATION_ONLY`, `_POLICY_ONLY`,
`_SERVER_RESTART_ONLY`, `_STREAMING_VOLUME_ONLY`, `_SYNC_VOLUMES_ONLY`,
`_TRANSFER_RESTART_ONLY`, `_UNCHANGED_ONLY`. Its reports and sizes:
`LAYRS_TEST_SCOPED_MIB` (`100` or `1024`),
`LAYRS_TEST_PUBLICATION_MEASUREMENT_FILE`,
`LAYRS_TEST_CLIENT_MEASUREMENT_FILE`, `LAYRS_TEST_SYNC_VOLUME_COUNTS`,
`LAYRS_TEST_SYNC_VOLUMES_REPORT`, `LAYRS_TEST_STREAMING_VOLUME_{MIB,REPORT,RESTORE}`.
`LAYRS_TEST_EMPTY_TREE_EXPORT_ONLY` does the same for the runner drill.

Interfaces and Git bridge:

| Variable | Use |
| --- | --- |
| `LAYRS_NATIVE_SHARED_CLIENTS=1`, `LAYRS_NATIVE_WEB_RESTRICTED=1` | Extra Web recipes ([matrix](test-matrix.md)) |
| `LAYRS_NATIVE_WEB_BROWSER_CHANNEL=msedge` | Edge instead of Chromium |
| `LAYRS_NATIVE_CLI`, `LAYRS_NATIVE_UI_FIXTURE` | CLI and TLS fixture of `test-native-cli-remote.mjs` |
| `LAYRS_E2E_VISUAL`, `_HEADLESS`, `_SLOW_MO_MS`, `_HOLD_MS`, `_STEP_DELAY_MS` | How a native Desktop test runs |
| `LAYRS_DESKTOP_TEST_BROWSER` | Browser of the Desktop module tests |
| `LAYRS_ALLOW_PLATFORM_PARTIAL=1` | `pnpm test` outside Windows, for a documented CI job |
| `LAYRS_GIT_PILOT_SOURCE`, `LAYRS_BRIDGE_MEASURE_PATH`, `LAYRS_BRIDGE_KEEP_FIXTURE=1` | Existing repository to import, its report, and its kept output |

The others (`LAYRS_*_CHILD_*`, `LAYRS_*_PROCESS_*`, `LAYRS_*_SPILL_*`,
`LAYRS_COMPLETE_VFS_*`, `LAYRS_NATIVE_WEB_URL`, `LAYRS_TEST_UI_*`...) pass values
from a test to the process it starts. Do not set them by hand.
`LAYRS_NATIVE_STORE` is the mark of a Store, not a variable.
