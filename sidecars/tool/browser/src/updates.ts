import { mkdir, stat, writeFile } from "node:fs/promises";
import https from "node:https";
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { text } from "node:stream/consumers";
import { ProxyAgent } from "proxy-agent";
import { createLogger, errText } from "./log.js";

const logger = createLogger("[browser-mcp:updates]");
const HOUR_MS = 60 * 60 * 1000;
const CHECK_INTERVAL_MS = 24 * HOUR_MS;
const METADATA_TIMEOUT_MS = 15_000;

export function browserCacheDir(): string {
  return join(process.env.XDG_CACHE_HOME || join(homedir(), ".cache"), "baybo", "browser");
}

export function isPidAlive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (e) {
    // A different user can own a running sidecar on the same host.
    return (e as NodeJS.ErrnoException).code === "EPERM";
  }
}

export async function fetchMetadata(url: string, signal: AbortSignal): Promise<string> {
  // Use the same HTTP(S)/SOCKS proxy and NO_PROXY rules as the downloader.
  return new Promise((resolve, reject) => {
    const options = {
      signal: AbortSignal.any([signal, AbortSignal.timeout(METADATA_TIMEOUT_MS)]),
      agent: new ProxyAgent(),
    };
    https.get(url, options, (response) => {
      if (response.statusCode !== 200) {
        response.destroy();
        reject(new Error(`Chrome release metadata returned HTTP ${response.statusCode}`));
        return;
      }
      resolve(text(response));
    }).on("error", reject);
  });
}

export function compareVersions(a: string, b: string): number {
  return a.localeCompare(b, "en", { numeric: true });
}

export async function recordCheck(stamp: string): Promise<void> {
  try {
    await mkdir(dirname(stamp), { recursive: true });
    await writeFile(stamp, "");
  } catch (e) {
    logger.warn(`could not record Chrome update check: ${errText(e)}`);
  }
}

// Use the remaining time across restarts. A fixed interval starting at each
// boot can postpone updates indefinitely on frequently restarted gateways.
export async function scheduleUpdates(
  stamp: string,
  refresh: () => Promise<unknown>,
  signal: AbortSignal,
  retryAfterFailure = false,
): Promise<void> {
  if (signal.aborted) return;
  let timer: NodeJS.Timeout | undefined;
  const stop = () => clearTimeout(timer);
  signal.addEventListener("abort", stop, { once: true });
  const check = async () => {
    if (signal.aborted) return;
    const last = await stat(stamp).then((s) => Math.floor(s.mtimeMs), () => 0);
    const elapsed = Date.now() - last;
    let delay = CHECK_INTERVAL_MS - elapsed;
    if (delay <= 0 || elapsed < 0) {
      try {
        signal.throwIfAborted();
        await refresh();
        signal.throwIfAborted();
        await recordCheck(stamp);
        delay = CHECK_INTERVAL_MS;
      } catch (e) {
        if (signal.aborted) return;
        logger.warn(`Chrome update failed, keeping the current browser: ${errText(e)}`);
        delay = HOUR_MS;
      }
    }
    if (!signal.aborted) timer = setTimeout(check, delay).unref();
  };
  if (retryAfterFailure) timer = setTimeout(check, HOUR_MS).unref();
  else await check();
}
