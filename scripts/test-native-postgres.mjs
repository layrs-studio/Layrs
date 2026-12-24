// Mandatory native service integration; an ordinary cargo test skips these tests.
import { spawnSync } from 'node:child_process';

if (!process.env.LAYRS_TEST_DATABASE_URL || process.env.LAYRS_TEST_DATABASE_ISOLATED !== '1') {
  throw new Error('Set an isolated PostgreSQL administrator test endpoint and LAYRS_TEST_DATABASE_ISOLATED=1');
}
// The tests of each binary, by exact name: a helper that a test starts as a
// child process returns early when it is selected alone, and proves nothing.
const suites = {
  native_identity: ['native_bootstrap_sessions_revocation_and_recovery'],
  native_invitations: ['invitations_are_nominative_atomic_expiring_and_never_regrant_on_replay'],
  native_catalog: ['catalog_lists_only_openable_spaces_and_capabilities_follow_handler_checks'],
  native_contexts: [
    'company_organisation_and_personal_options_are_independent',
    'legacy_workspaces_keep_their_memberships_and_project_authority',
  ],
  native_storage_budget: ['administrator_capacity_http_and_monitor_exit_codes'],
  native_retention: ['retention_observes_catalogue_missing_and_prepared_files_without_mutation'],
  native_sync_v3: [
    'real_service_provision_upload_advance_replay_concurrency_fetch_and_revoke',
    'a_short_path_history_page_over_large_trees_stays_within_its_limit',
  ],
  organisation_mode: ['reversible_mode_preserves_projects_roles_and_personal_access'],
  organisation_teams: ['directory_membership_updates_all_assigned_projects_without_changing_legacy_teams'],
  v3_pg_quotas: ['concurrent_quota_reservations_retry_corruption_and_generated_objects'],
  v3_pg_services: ['postgres_plan_upload_is_idempotent_epoch_bound_and_non_oracular'],
  native_clients_v3: [
    'two_native_clients_publish_clone_receive_divergence_and_local_operations',
    'a_killed_server_process_loses_no_publication_and_resumes_a_download',
  ],
};
// CI runs the slow two-client scenario in a job of its own: `--part=clients`
// runs only it, `--part=services` every other suite, no flag runs all of them.
const part = process.argv.find(arg => arg.startsWith('--part='))?.slice('--part='.length);
if (part !== undefined && part !== 'clients' && part !== 'services') {
  throw new Error(`Unknown --part=${part}; use clients or services`);
}
const selected = Object.keys(suites).filter(suite =>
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
const tests = selected.flatMap(suite => suites[suite]);
const result = spawnSync('cargo', [
  'test', ...cargo, '-p', 'layrs-server', '-p', 'layrs-store-server',
  ...selected.flatMap(suite => ['--test', suite]),
  '--', '--exact', ...tests, '--ignored', '--nocapture', '--test-threads=1',
], {
  encoding: 'utf8', windowsHide: true, maxBuffer: 32 * 1024 * 1024,
  stdio: ['ignore', 'pipe', 'inherit'],
});
process.stdout.write(result.stdout ?? '');
if (result.error || result.status !== 0) process.exit(result.status ?? 1);
const summaries = [...result.stdout.matchAll(/test result: ok\. (\d+) passed; (\d+) failed; (\d+) ignored;/g)];
const passed = summaries.reduce((total, [, count]) => total + Number(count), 0);
if (summaries.length !== selected.length || passed !== tests.length) {
  throw new Error(`Mandatory PostgreSQL tests: ${passed} of ${tests.length} passed in ${summaries.length} of ${selected.length} binaries`);
}
console.log(`${tests.length} native PostgreSQL integration tests executed; none skipped`);
