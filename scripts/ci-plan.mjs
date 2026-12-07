// Decides which Trust gates jobs a run needs and writes the answers to
// $GITHUB_OUTPUT. Unknown or unreadable input always selects more jobs, never fewer.
//
// tested:  a push whose exact commit already passed this workflow, as a pull
//          request head does before a fast-forward merge. Only packaging runs.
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
function changedFiles() {
  try {
    if (event === 'pull_request') return git('diff', '--name-only', 'HEAD^1', 'HEAD').split('\n');
    if (event === 'push' && !/^0*$/.test(env.BEFORE_SHA ?? '')) {
      // The CI checkout holds one commit; a full local clone already has it,
      // and a depth-limited fetch there would make it shallow.
      try { git('cat-file', '-e', `${env.BEFORE_SHA}^{commit}`); }
      catch { git('fetch', '--quiet', '--depth=1', 'origin', env.BEFORE_SHA); }
      return git('diff', '--name-only', env.BEFORE_SHA, 'HEAD').split('\n');
    }
  } catch (error) {
    console.log(`Changed files unavailable (${error.message.split('\n')[0]}); running every gate`);
  }
  return undefined; // A new branch or a manual run: everything is relevant.
}

async function alreadyPassed() {
  if (event !== 'push') return false;
  const workflow = env.GITHUB_WORKFLOW_REF.split('@')[0].split('/').pop();
  const url = `${env.GITHUB_API_URL}/repos/${env.GITHUB_REPOSITORY}/actions/workflows/${workflow}/runs`
    + `?head_sha=${env.GITHUB_SHA}&status=success&per_page=100`;
  try {
    const response = await fetch(url, {
      headers: { accept: 'application/vnd.github+json', authorization: `Bearer ${env.GITHUB_TOKEN}` },
    });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const { workflow_runs: runs } = await response.json();
    const passed = runs.find(run => String(run.id) !== env.GITHUB_RUN_ID);
    if (passed) console.log(`Commit already passed in run ${passed.id} (${passed.event})`);
    return Boolean(passed);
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
