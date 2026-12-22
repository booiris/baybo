// Pre-warm the same cache used by the sidecar, including existing installs.
import { chromeCacheDir, installStableChrome } from "../src/chrome.js";

const cacheDir = process.env.BAYBO_BROWSER_CACHE_DIR || chromeCacheDir();
let last = -1;
const browser = await installStableChrome(cacheDir, new AbortController().signal, (version, percent) => {
  if (percent >= last + 10) {
    console.log(`Chrome ${version} download ${percent}%`);
    last = percent;
  }
});
console.log(`Chrome ${browser.buildId} ready at ${browser.executablePath}`);
