// Mandatory native service integration; an ordinary cargo test skips these tests.
import { spawnSync } from 'node:child_process';

if (!process.env.LAYRS_TEST_DATABASE_URL || process.env.LAYRS_TEST_DATABASE_ISOLATED !== '1') {
  throw new Error('Set an isolated PostgreSQL administrator test endpoint and LAYRS_TEST_DATABASE_ISOLATED=1');
}
// Every ignored test of these binaries runs, so a new one needs no entry here.
const suites = [
  'native_identity', 'native_invitations', 'native_catalog', 'native_contexts',
  'native_storage_budget', 'native_retention', 'native_sync_v3', 'organisation_mode',
  'organisation_teams', 'v3_pg_quotas', 'v3_pg_services', 'native_clients_v3',
];
// A helper that a test starts as a child process returns early when it is
// selected alone, and proves nothing.
const helpers = ['durable_download_child', 'server_restart_child', 'publication_restart_child'];
// CI runs the slow two-client scenario in a job of its own: `--part=clients`
// runs only it, `--part=services` every other suite, no flag runs all of them.
const part = process.argv.find(arg => arg.startsWith('--part='))?.slice('--part='.length);
if (part !== undefined && part !== 'clients' && part !== 'services') {
  throw new Error(`Unknown --part=${part}; use clients or services`);
}
const selected = suites.filter(suite =>
  part === undefined || (suite === 'native_clients_v3') === (part === 'clients'));
if (Object.keys(process.env).some(name => name.startsWith('LAYRS_TEST_') && name.endsWith('_ONLY'))) {
  throw new Error('Remove targeted LAYRS_TEST_*_ONLY modes before full native PostgreSQL qualification');
}
const cargo = ['--locked', ...process.argv.includes('--offline') ? ['--offline'] : []];
// The native TLS scenario executes the actual supervised WASM worker. A clean
// checkout must build it explicitly rather than rely on a previous local run.
const worker = spawnSync('cargo', ['build', ...cargo, '-p', 'layrs-weave', '--bin', 'layrs-lens-worker'],
  { windowsHide: true, stdio: 'inherit' });
if (worker.error || worker.status !== 0) process.exit(worker.status ?? 1);
// One build for every binary; they then run one after the other. Credentials
// remain environment-only.
const result = spawnSync('cargo', [
  'test', ...cargo, '-p', 'layrs-server', '-p', 'layrs-store-server',
  ...selected.flatMap(suite => ['--test', suite]),
  '--', '--ignored', '--exact', ...helpers.flatMap(name => ['--skip', name]), '--nocapture', '--test-threads=1',
], {
  encoding: 'utf8', windowsHide: true, maxBuffer: 32 * 1024 * 1024,
  stdio: ['ignore', 'pipe', 'inherit'],
});
process.stdout.write(result.stdout ?? '');
if (result.error || result.status !== 0) process.exit(result.status ?? 1);
const summaries = [...result.stdout.matchAll(/test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored;/g)];
const passed = summaries.map(([, count]) => Number(count));
if (summaries.length !== selected.length || passed.includes(0)) {
  throw new Error(`Mandatory PostgreSQL tests: ${passed.filter(Boolean).length} of ${selected.length} binaries ran at least one`);
}
console.log(`${passed.reduce((total, count) => total + count)} native PostgreSQL integration tests executed`);
