import { chromium, expect, type Browser, type Page, type TestInfo } from "@playwright/test";
import { spawn, spawnSync, type ChildProcessByStdio } from "node:child_process";
import type { Readable } from "node:stream";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:net";
import { dirname, resolve } from "node:path";

type JsonRecord = Record<string, unknown>;
type NativeDesktopProcess = ChildProcessByStdio<null, Readable, Readable>;

export interface NativeTauriDesktop {
  browser: Browser;
  page: Page;
  desktopUrl: string;
  instanceId: string;
  invoke<T = unknown>(command: string, args?: JsonRecord): Promise<T>;
  pause(ms?: number): Promise<void>;
  dispose(): Promise<void>;
}

export interface NativeTauriDesktopOptions {
  selectedFolder?: string;
  visual?: boolean;
  bundledLensWorker?: boolean;
}

declare global {
  interface Window {
    __TAURI__?: {
      core?: {
        invoke<T>(command: string, args?: JsonRecord): Promise<T>;
      };
    };
  }
}

const repoRoot = process.cwd();
const desktopAppDir = resolve(repoRoot, "apps/studio-desktop");
// Outside the root `target/`: cleaning that directory for a cache would prune
// the Desktop-only dependencies of a nested one.
const desktopE2eCargoTargetDir = resolve(desktopAppDir, "src-tauri", "target", "e2e");
// Every launch passes this same configuration: Cargo rebuilds the app whenever
// the configuration given to `tauri dev` changes, and CI precompiles with it.
// The app applies the per-launch title and window size from the environment.
const e2eTauriConfigPath = resolve(desktopAppDir, "src-tauri", "tauri.e2e.conf.json");
const nativeWindowSize = { width: 1920, height: 1080 };

export async function launchNativeTauriDesktop(
  testInfo: TestInfo,
  options: NativeTauriDesktopOptions = {}
): Promise<NativeTauriDesktop> {
  const debugPort = await freePort();
  const stateRoot = testInfo.outputPath("native-tauri-state");
  await mkdir(stateRoot, { recursive: true });

  const logs: string[] = [];
  const visual = options.visual ?? process.env.LAYRS_E2E_VISUAL !== "0";
  const instanceId = makeInstanceId(testInfo);
  const desktopUrl: string = JSON.parse(await readFile(e2eTauriConfigPath, "utf8")).build.devUrl;
  await stopStaleE2eDesktopProcesses();
  // The frontend port is fixed, so launches run one at a time.
  await waitForFreePort(Number(new URL(desktopUrl).port), 15_000);
  const child = spawnTauriDev(debugPort, instanceId, stateRoot, logs, options, visual);

  let browser: Browser | undefined;
  try {
    await waitForCdp(debugPort, logs, 120_000, child);
    browser = await chromium.connectOverCDP(`http://127.0.0.1:${debugPort}`, {
      slowMo: visual ? visualSlowMoMs() : 0
    });
    const page = await waitForTauriPage(browser, desktopUrl, logs, 60_000);
    await page.bringToFront();
    await expect.poll(() => hasRealTauriInvoke(page), { timeout: 30_000 }).toBe(true);

    return {
      browser,
      page,
      desktopUrl,
      instanceId,
      invoke: (command, args) =>
        page.evaluate(
          ([commandName, commandArgs]) => window.__TAURI__!.core!.invoke(commandName, commandArgs),
          [command, args ?? {}] as [string, JsonRecord]
        ),
      pause: (ms) => delay(ms ?? visualStepDelayMs()),
      dispose: async () => {
        if (visual) {
          await delay(visualHoldMs());
        }
        await attachLogs(testInfo, logs).catch(() => undefined);
        stopProcessTree(child);
        await stopStaleE2eDesktopProcesses();
        await Promise.race([browser?.close().catch(() => undefined), delay(2000)]);
      }
    };
  } catch (error) {
    await attachLogs(testInfo, logs).catch(() => undefined);
    stopProcessTree(child);
    await stopStaleE2eDesktopProcesses();
    await Promise.race([browser?.close().catch(() => undefined), delay(2000)]);
    throw error;
  }
}

export async function makeNativeSpaceFolder(
  testInfo: TestInfo,
  files: Array<{ path: string; body: string }>
): Promise<string> {
  const root = testInfo.outputPath("native-space");
  for (const file of files) {
    const target = resolve(root, file.path);
    await mkdir(dirname(target), { recursive: true });
    await writeFile(target, file.body, "utf8");
  }
  return root;
}

async function hasRealTauriInvoke(page: Page): Promise<boolean> {
  try {
    return await page.evaluate(() => Boolean(window.__TAURI__?.core?.invoke));
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    if (message.includes("Execution context was destroyed") || message.includes("Cannot find context")) {
      return false;
    }
    throw error;
  }
}

function spawnTauriDev(
  debugPort: number,
  instanceId: string,
  stateRoot: string,
  logs: string[],
  options: NativeTauriDesktopOptions,
  visual: boolean
): NativeDesktopProcess {
  const isolatedAppEnv =
    process.platform === "win32"
      ? {
          APPDATA: resolve(stateRoot, "AppData", "Roaming"),
          LOCALAPPDATA: resolve(stateRoot, "AppData", "Local")
        }
      : {
          HOME: resolve(stateRoot, "Home"),
          XDG_CONFIG_HOME: resolve(stateRoot, "xdg-config")
        };
  const env: NodeJS.ProcessEnv = {
    ...process.env,
    ...isolatedAppEnv,
    ...(options.selectedFolder ? { LAYRS_E2E_SELECTED_FOLDER: options.selectedFolder } : {}),
    CARGO_TARGET_DIR: desktopE2eCargoTargetDir,
    LAYRS_E2E_INSTANCE_ID: instanceId,
    LAYRS_E2E_WINDOW_SIZE: `${nativeWindowSize.width}x${nativeWindowSize.height}`,
    WEBVIEW2_USER_DATA_FOLDER: resolve(stateRoot, "WebView2"),
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${debugPort} --remote-allow-origins=*`
  };
  if (!visual) {
    env.CI = "true";
  } else if (!process.env.CI) {
    delete env.CI;
  }

  if (options.bundledLensWorker) {
    delete env.LAYRS_LENS_WORKER;
    delete env.LAYRS_LENS_WORKER_SHA256;
  }
  const child = spawn(
    process.platform === "win32" ? "cmd.exe" : "pnpm",
    process.platform === "win32"
      ? ["/d", "/s", "/c", "node_modules\\.bin\\tauri.CMD", "dev", "--no-watch", "--config", e2eTauriConfigPath]
      : ["tauri", "dev", "--no-watch", "--config", e2eTauriConfigPath],
    {
      cwd: desktopAppDir,
      env,
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: !visual
    }
  );

  child.stdout.on("data", (chunk) => pushLog(logs, chunk));
  child.stderr.on("data", (chunk) => pushLog(logs, chunk));
  child.on("exit", (code, signal) => pushLog(logs, `tauri dev exited with ${signal ?? code}`));
  pushLog(logs, `native e2e instance ${instanceId} cdp=${debugPort}\n`);

  return child;
}

async function waitForCdp(debugPort: number, logs: string[], timeoutMs: number, child: NativeDesktopProcess) {
  const deadline = Date.now() + timeoutMs;
  const url = `http://127.0.0.1:${debugPort}/json/version`;
  while (Date.now() < deadline) {
    if (child.exitCode !== null || child.signalCode !== null) throw new Error(`Tauri exited before WebView started.\n${logs.slice(-80).join("")}`);
    try {
      const response = await fetch(url);
      if (response.ok) {
        return;
      }
    } catch {
      // WebView2 has not opened the debug port yet.
    }
    await delay(500);
  }

  throw new Error(`Timed out waiting for WebView2 CDP on ${url}.\n${logs.slice(-80).join("")}`);
}

async function waitForTauriPage(
  browser: Browser,
  desktopUrl: string,
  logs: string[],
  timeoutMs: number
): Promise<Page> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const pages = browser.contexts().flatMap((context) => context.pages());
    const page = pages.find((candidate) => candidate.url().startsWith(desktopUrl));
    if (page) {
      await page.waitForLoadState("domcontentloaded", { timeout: 30_000 }).catch(() => undefined);
      return page;
    }
    await delay(250);
  }

  const observed=browser.contexts().flatMap(context=>context.pages()).map(page=>page.url());
  throw new Error(`Timed out waiting for a Tauri WebView page at ${desktopUrl}. Observed page URLs: ${JSON.stringify(observed)}.\n${logs.slice(-80).join("")}`);
}

async function waitForFreePort(port: number, timeoutMs: number) {
  const deadline = Date.now() + timeoutMs;
  while (!(await portIsFree(port))) {
    if (Date.now() > deadline) {
      throw new Error(`Port ${port} of the Desktop e2e frontend is in use; stop the process listening on it.`);
    }
    await delay(250);
  }
}

function portIsFree(port: number): Promise<boolean> {
  return new Promise((resolveFree) => {
    const server = createServer();
    server.once("error", () => resolveFree(false));
    server.listen(port, "127.0.0.1", () => server.close(() => resolveFree(true)));
  });
}

function makeInstanceId(testInfo: TestInfo): string {
  const safeTitle = testInfo.titlePath.join("-").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
  const entropy = Math.random().toString(36).slice(2, 8);
  return `${process.pid}-${testInfo.workerIndex}-${testInfo.retry}-${safeTitle.slice(0, 48)}-${entropy}`;
}

async function freePort(): Promise<number> {
  return new Promise((resolvePort, rejectPort) => {
    const server = createServer();
    server.once("error", rejectPort);
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      if (!address || typeof address === "string") {
        server.close(() => rejectPort(new Error("Could not allocate a TCP port.")));
        return;
      }
      const port = address.port;
      server.close(() => resolvePort(port));
    });
  });
}

function stopProcessTree(child: NativeDesktopProcess) {
  if (child.killed) {
    return;
  }

  if (process.platform === "win32" && child.pid) {
    spawnSync("taskkill.exe", ["/PID", String(child.pid), "/T", "/F"], {
      stdio: "ignore",
      windowsHide: true
    });
    return;
  }

  child.kill("SIGTERM");
}

async function stopStaleE2eDesktopProcesses() {
  if (process.platform !== "win32") {
    return;
  }

  spawnSync(
    "powershell.exe",
    [
      "-NoProfile",
      "-Command",
      "Get-Process -Name layrs-studio-desktop -ErrorAction SilentlyContinue | Where-Object { $_.Path -like '*src-tauri*target*e2e*' } | Stop-Process -Force"
    ],
    {
      stdio: "ignore",
      windowsHide: true
    }
  );
  await delay(800);
}

async function attachLogs(testInfo: TestInfo, logs: string[]) {
  if (logs.length === 0) {
    return;
  }
  await testInfo.attach("tauri-dev.log", {
    body: logs.join(""),
    contentType: "text/plain"
  });
}

function pushLog(logs: string[], chunk: unknown) {
  logs.push(Buffer.isBuffer(chunk) ? chunk.toString("utf8") : String(chunk));
  if (logs.length > 500) {
    logs.splice(0, logs.length - 500);
  }
}

function delay(ms: number) {
  return new Promise<void>((resolveDelay) => setTimeout(resolveDelay, ms));
}

function visualSlowMoMs() {
  return numberEnv("LAYRS_E2E_SLOW_MO_MS", 250);
}

function visualStepDelayMs() {
  return numberEnv("LAYRS_E2E_STEP_DELAY_MS", 650);
}

function visualHoldMs() {
  return numberEnv("LAYRS_E2E_HOLD_MS", 2_000);
}

function numberEnv(name: string, fallback: number) {
  const value = Number.parseInt(process.env[name] ?? "", 10);
  return Number.isFinite(value) && value >= 0 ? value : fallback;
}
