import { execFile } from "node:child_process";
import { lstat, mkdir, readdir, rename, rm, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { promisify } from "node:util";
import {
  Browser, detectBrowserPlatform, getInstalledBrowsers, install,
  type InstalledBrowser,
} from "@puppeteer/browsers";
import { createLogger, errText } from "./log.js";
import {
  browserCacheDir, compareVersions, fetchMetadata, isPidAlive, recordCheck, scheduleUpdates,
} from "./updates.js";

const STABLE_URL = "https://googlechromelabs.github.io/chrome-for-testing/last-known-good-versions.json";
const VERSION = /^\d+\.\d+\.\d+\.\d+$/;
const MANAGED = ".baybo-managed";
const exec = promisify(execFile);
const logger = createLogger("[browser-mcp:chrome]");

function platform() {
  const value = detectBrowserPlatform();
  if (!value) throw new Error("Unsupported platform for Chrome auto-install. Set browser.chrome_path.");
  return value;
}

export function chromeCacheDir(): string {
  return join(browserCacheDir(), "chrome");
}

function checkStamp(cacheDir: string): string {
  return join(cacheDir, `.stable-${platform()}`);
}

async function verify(browser: InstalledBrowser): Promise<void> {
  const { stdout } = await exec(browser.executablePath, ["--version"], { timeout: 5000 });
  if (!stdout.trim().endsWith(` ${browser.buildId}`)) {
    throw new Error(`Chrome version mismatch for ${browser.buildId}`);
  }
}

async function nativeInstalls(cacheDir: string): Promise<InstalledBrowser[]> {
  const target = platform();
  return (await getInstalledBrowsers({ cacheDir }))
    .filter((b) => b.browser === Browser.CHROME && b.platform === target && VERSION.test(b.buildId))
    .sort((a, b) => compareVersions(b.buildId, a.buildId));
}

async function newestWorking(installed: InstalledBrowser[]): Promise<InstalledBrowser | undefined> {
  for (const browser of installed) {
    try {
      // Older installers could leave an executable but truncated Chrome.
      await verify(browser);
      return browser;
    } catch (e) {
      logger.warn(`ignoring unusable Chrome ${browser.buildId}: ${errText(e)}`);
    }
  }
  return undefined;
}

export async function cachedChrome(cacheDir: string): Promise<InstalledBrowser | undefined> {
  return newestWorking(await nativeInstalls(cacheDir));
}

// Keep the executable available for watchdog relaunches even after several
// updates, including when multiple gateways use the same cache.
async function owners(browser: InstalledBrowser): Promise<number[] | undefined> {
  try {
    if (!(await lstat(browser.path)).isDirectory()) return;
    const entries = await readdir(join(browser.path, MANAGED));
    return entries.map(Number).filter((pid) => Number.isSafeInteger(pid) && pid > 0);
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== "ENOENT") throw e;
    return undefined;
  }
}

async function retireOldBuilds(installed: InstalledBrowser[], previous: InstalledBrowser) {
  for (const old of installed) {
    if (compareVersions(old.buildId, previous.buildId) >= 0) continue;
    const pids = await owners(old);
    if (pids && !pids.some(isPidAlive)) {
      await rm(old.path, { recursive: true });
      logger.info(`removed unused Chrome ${old.buildId}`);
    }
  }
}

async function refreshChrome(
  cacheDir: string,
  signal: AbortSignal,
  progress?: (version: string, percent: number) => void,
): Promise<InstalledBrowser> {
  const metadata = JSON.parse(await fetchMetadata(STABLE_URL, signal));
  const buildId = metadata?.channels?.Stable?.version;
  if (typeof buildId !== "string" || !VERSION.test(buildId)) {
    throw new Error("Invalid Chrome for Testing stable version");
  }
  const installed = await nativeInstalls(cacheDir);
  const current = await newestWorking(installed);
  if (current && compareVersions(current.buildId, buildId) >= 0) return current;

  signal.throwIfAborted();
  // A partial cache from an older installer blocks a same-version install.
  // Keep one failed copy. Repeated failures (e.g. missing system libraries)
  // must not fill the disk with another full Chrome on every retry.
  const broken = installed.find((b) => b.buildId === buildId);
  if (broken && (await lstat(broken.path)).isDirectory() && !(await owners(broken))?.some(isPidAlive)) {
    await rename(broken.path, `${broken.path}.incomplete`);
  }
  logger.info(`installing Chrome for Testing ${buildId}`);
  progress?.(buildId, 0);
  const browser = await install({
    cacheDir, browser: Browser.CHROME, platform: platform(), buildId,
    downloadProgressCallback(downloaded, total) {
      if (total > 0) progress?.(buildId, Math.floor(100 * downloaded / total));
    },
  });
  await verify(browser);
  logger.info(`Chrome ${buildId} ready at ${browser.executablePath}`);
  try {
    await mkdir(join(browser.path, MANAGED), { recursive: true });
    if (current) await retireOldBuilds(installed, current);
  } catch (e) {
    logger.warn(`Chrome cache maintenance failed: ${errText(e)}`);
  }
  return browser;
}

export async function installStableChrome(
  cacheDir: string,
  signal: AbortSignal,
  progress?: (version: string, percent: number) => void,
): Promise<InstalledBrowser> {
  const browser = await refreshChrome(cacheDir, signal, progress);
  await recordCheck(checkStamp(cacheDir));
  return browser;
}

export async function scheduleHostUpdates(cacheDir: string, active: InstalledBrowser, signal: AbortSignal) {
  try {
    const pids = await owners(active);
    if (pids) {
      const dir = join(active.path, MANAGED);
      await writeFile(join(dir, String(process.pid)), "");
      for (const pid of pids) {
        if (!isPidAlive(pid)) await rm(join(dir, String(pid)), { force: true });
      }
    }
  } catch (e) {
    logger.warn(`could not register active Chrome: ${errText(e)}`);
    return;
  }
  void scheduleUpdates(checkStamp(cacheDir), () => refreshChrome(cacheDir, signal), signal);
}
