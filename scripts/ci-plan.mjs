// Decides which Trust gates jobs a run needs and writes the answers to
// $GITHUB_OUTPUT. Unknown or unreadable input always selects more jobs, never fewer.
//
// tested:  a push whose exact commit already passed a run of this workflow
//          that skipped no job, as a pull request head does before a
//          fast-forward merge. Only packaging runs.
// rust:    the Rust-only jobs read the change. A change confined to the apps
//          and the browser end-to-end tests skips them.
// package: build the Windows installer: on pushes and manual runs, or when a
//          pull request touches what packaging alone reads.
import { execFileSync } from 'node:child_process';
import { appendFileSync } from 'node:fs';

const env = process.env;
const event = env.GITHUB_EVENT_NAME;
const git = (...args) => execFileSync('git', args, { encoding: 'utf8' }).trim();

// The pull request checkout is the merge commit; its first parent is the base.
// A rename lists both paths: the old one may be the only input a gate reads.
function changedFiles() {
  try {
    if (event === 'pull_request') return git('diff', '--no-renames', '--name-only', 'HEAD^1', 'HEAD').split('\n');
    if (event === 'push' && !/^0*$/.test(env.BEFORE_SHA ?? '')) {
      // The CI checkout holds one commit; a full local clone already has it,
      // and a depth-limited fetch there would make it shallow.
      try { git('cat-file', '-e', `${env.BEFORE_SHA}^{commit}`); }
      catch { git('fetch', '--quiet', '--depth=1', 'origin', env.BEFORE_SHA); }
      return git('diff', '--no-renames', '--name-only', env.BEFORE_SHA, 'HEAD').split('\n');
    }
  } catch (error) {
    console.log(`Changed files unavailable (${error.message.split('\n')[0]}); running every gate`);
  }
  return undefined; // A new branch or a manual run: everything is relevant.
}

async function github(path) {
  const response = await fetch(`${env.GITHUB_API_URL}/repos/${env.GITHUB_REPOSITORY}/${path}`, {
    headers: { accept: 'application/vnd.github+json', authorization: `Bearer ${env.GITHUB_TOKEN}` },
  });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return response.json();
}

// A run that skipped a job (an apps-only pull request skips the Rust jobs)
// proves nothing about the gates it skipped, so only complete runs count.
async function alreadyPassed() {
  if (event !== 'push') return false;
  const workflow = env.GITHUB_WORKFLOW_REF.split('@')[0].split('/').pop();
  try {
    const { workflow_runs: runs } = await github(
      `actions/workflows/${workflow}/runs?head_sha=${env.GITHUB_SHA}&status=success&per_page=100`);
    for (const run of runs.filter(run => String(run.id) !== env.GITHUB_RUN_ID)) {
      const { jobs } = await github(`actions/runs/${run.id}/jobs?per_page=100`);
      if (jobs.length > 0 && jobs.every(job => job.conclusion === 'success')) {
        console.log(`Commit already passed every gate in run ${run.id} (${run.event})`);
        return true;
      }
    }
    return false;
  } catch (error) {
    console.log(`Run history unavailable (${error.message}); running every gate`);
    return false;
  }
}

const files = changedFiles()?.filter(file => file !== '' && !file.endsWith('.md'));
// The root Cargo workspace reads no file under apps/ or tests/e2e/.
const rust = files === undefined || files.some(file => !/^(apps|tests\/e2e)\//.test(file));
const packagingInput = /^(apps\/studio-desktop\/|scripts\/package-|\.github\/workflows\/|Cargo\.lock$)/;
const packaging = event !== 'pull_request' || files === undefined || files.some(file => packagingInput.test(file));
const tested = await alreadyPassed();

const outputs = { tested, rust, package: packaging };
console.log(JSON.stringify({ event, changedFiles: files?.length ?? 'all', ...outputs }));
if (env.GITHUB_OUTPUT) {
  appendFileSync(env.GITHUB_OUTPUT, Object.entries(outputs).map(([key, value]) => `${key}=${value}\n`).join(''));
}
