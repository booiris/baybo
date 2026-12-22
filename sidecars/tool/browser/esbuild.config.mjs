// CDDM loads workers and issue descriptions relative to its published
// entry. Copy that tree verbatim and give the wrapper one ESM entrypoint.
import { build } from "esbuild";
import { cpSync, existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const cddmSrc = dirname(fileURLToPath(import.meta.resolve("chrome-devtools-mcp")));
const distDir = resolve(here, "dist");
const cddmDist = resolve(distDir, "cddm/src");

// Inline Mozilla's Readability.js source so `read_page.ts` can inject
// it into Chrome via `evaluate_script` without a network round-trip.
// See `src/read_page.ts` for the injection wrapper.
const readabilityPath = resolve(
  here,
  "node_modules/@mozilla/readability/Readability.js",
);
if (!existsSync(readabilityPath)) {
  console.error(
    "@mozilla/readability/Readability.js missing — run `pnpm install --filter @baybo/tool-browser` first",
  );
  process.exit(1);
}
const readabilitySource = readFileSync(readabilityPath, "utf8");

mkdirSync(distDir, { recursive: true });
rmSync(resolve(distDir, "cddm"), { recursive: true, force: true });
mkdirSync(cddmDist, { recursive: true });
cpSync(cddmSrc, cddmDist, { recursive: true });
writeFileSync(resolve(distDir, "cddm/package.json"), '{"type":"module"}\n');
writeFileSync(resolve(distDir, "cddm/index.js"), `
import "./src/utils/polyfill.js";
export { McpServer } from "./src/index.js";
export { BrowserManager } from "./src/BrowserManager.js";
export { ServerConfig } from "./src/config/ServerConfig.js";
`);

const bayboResolveCddm = {
  name: "baybo-resolve-cddm",
  setup(build) {
    build.onResolve({ filter: /^chrome-devtools-mcp$/ }, () => ({
      path: "./cddm/index.js",
      external: true,
    }));
  },
};

const start = Date.now();
const result = await build({
  entryPoints: ["src/server.ts"],
  bundle: true,
  format: "esm",
  platform: "node",
  target: "node22",
  outfile: "dist/bundle.mjs",
  minify: true,
  sourcemap: false,
  // The MCP SDK is a small pure-ESM lib — let esbuild inline it. CDDM
  // is materialised next to the bundle as a separate dir tree, hence
  // the resolver plugin above.
  external: [],
  define: {
    // Build-time constant referenced by `src/read_page.ts`. Wrapped in
    // a string-literal so the source becomes a JS expression at bundle
    // time, then ends up as a string runtime value.
    __READABILITY_SOURCE__: JSON.stringify(readabilitySource),
  },
  banner: {
    js: [
      `import { createRequire as __bayboCreateRequire } from "node:module";`,
      `import { fileURLToPath as __bayboFileURLToPath } from "node:url";`,
      `import { dirname as __bayboDirname } from "node:path";`,
      `const require = __bayboCreateRequire(import.meta.url);`,
      `const __filename = __bayboFileURLToPath(import.meta.url);`,
      `const __dirname = __bayboDirname(__filename);`,
    ].join("\n"),
  },
  plugins: [bayboResolveCddm],
  logLevel: "info",
});
// Emit importable test modules outside the bundle and its auxiliary assets.
const TEST_MODULES = ["watchdog", "page_budget", "net_hints", "tool_notes", "chrome", "updates", "docker"];
const testResults = await Promise.all(
  TEST_MODULES.map((name) =>
    build({
      entryPoints: [`src/${name}.ts`],
      bundle: true,
      format: "esm",
      platform: "node",
      target: "node22",
      packages: "external",
      outfile: `dist/test/${name}.mjs`,
      minify: false,
      sourcemap: false,
      logLevel: "warning",
      plugins: [bayboResolveCddm],
    }),
  ),
);

const testWarnings = testResults.reduce((n, r) => n + r.warnings.length, 0);
const testErrors = testResults.reduce((n, r) => n + r.errors.length, 0);
const ms = Date.now() - start;
console.log(
  `bundled in ${ms}ms (${result.warnings.length + testWarnings} warnings, ` +
    `${result.errors.length + testErrors} errors)`,
);
if (result.errors.length > 0 || testErrors > 0) {
  process.exit(1);
}
