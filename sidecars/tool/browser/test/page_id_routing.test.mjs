// Boots dist/bundle.mjs, sends MCP initialize + tools/list over stdio,
// and checks that pageIdRouting is wired through:
//   1. CDDM page-scoped tools (e.g. navigate_page) expose `pageId`
//   2. CDDM non-page-scoped tools (e.g. list_pages) do NOT
//   3. our injected `read_page` tool exposes its own `pageId`
//
// Why this is a black-box stdio test rather than a unit import:
// `dist/bundle.mjs` is the sidecar entrypoint, not a library — it has
// no exports we can reach into. The actual flag plumbing lives in
// CDDM's `registerTool` (ToolHandler.js), so the only way to
// confirm the schema flip happened is to ask the running server for
// its tool list. CDDM registers tools synchronously without launching
// Chrome (browser launch is deferred to first `tools/call`), so the
// test stays fast (~200ms) and Chrome-free.

import { spawn } from "node:child_process";
import { setTimeout as sleep } from "node:timers/promises";
import { existsSync, mkdtempSync, rmSync } from "node:fs";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

import assert from "node:assert/strict";
import { test } from "node:test";

const here = dirname(fileURLToPath(import.meta.url));
const bundlePath = resolve(here, "..", "dist", "bundle.mjs");

if (!existsSync(bundlePath)) {
    throw new Error(
        `bundle missing at ${bundlePath} — package.json's test script runs ` +
            `\`node esbuild.config.mjs\` before tests; rebuild and retry.`,
    );
}

function startSidecar(t, env = {}) {
    const profileDir = mkdtempSync(join(tmpdir(), "baybo-browser-test-"));
    const child = spawn(process.execPath, [bundlePath], {
        stdio: ["pipe", "pipe", "pipe"],
        env: {
            ...process.env,
            BAYBO_BROWSER_CHROME_PATH: process.execPath,
            BAYBO_BROWSER_PROFILE_DIR: profileDir,
            XDG_CACHE_HOME: profileDir,
            // Don't let the test inherit the operator's docker config;
            // the host-headless fast path is what we're exercising.
            BAYBO_BROWSER_DOCKER_ENABLE: "",
            BAYBO_BROWSER_DOCKER_CDP_URL: "",
            ...env,
        },
    });
    t.after(async () => {
        if (child.exitCode === null && child.signalCode === null) {
            const exited = waitForExit(child);
            child.stdin.end();
            await exited;
        }
        rmSync(profileDir, { recursive: true, force: true });
    });
    let stderrBuf = "";
    child.stderr.on("data", (chunk) => {
        // Sidecar logs to stderr; drain so the pipe doesn't fill up. The
        // boot summary is the only place several load-bearing CDDM flags
        // are observable without a live browser, so keep it.
        stderrBuf += chunk.toString("utf8");
    });

    let stdoutBuf = "";
    const queued = [];
    let pending = null;
    child.stdout.on("data", (chunk) => {
        stdoutBuf += chunk.toString("utf8");
        let nl;
        while ((nl = stdoutBuf.indexOf("\n")) !== -1) {
            const line = stdoutBuf.slice(0, nl).trim();
            stdoutBuf = stdoutBuf.slice(nl + 1);
            if (!line) continue;
            const msg = JSON.parse(line);
            if (pending) {
                const r = pending;
                pending = null;
                r(msg);
            } else {
                queued.push(msg);
            }
        }
    });

    function send(msg) {
        child.stdin.write(JSON.stringify(msg) + "\n");
    }
    function nextResponse() {
        return new Promise((resolve, reject) => {
            const t = setTimeout(
                () => reject(new Error("timed out waiting for sidecar response")),
                env.BAYBO_TEST_CHROME_PATH ? 30_000 : 10_000,
            );
            const wrap = (m) => {
                clearTimeout(t);
                resolve(m);
            };
            if (queued.length > 0) wrap(queued.shift());
            else pending = wrap;
        });
    }

    return { child, send, nextResponse, stderr: () => stderrBuf };
}

// Production cleanup may use its full 25-second shutdown deadline.
const SIDECAR_EXIT_TIMEOUT_MS = 30_000;

function waitForExit(child, timeoutMs = SIDECAR_EXIT_TIMEOUT_MS) {
    return new Promise((resolve, reject) => {
        const timeout = setTimeout(
            () => reject(new Error("timed out waiting for sidecar exit")),
            timeoutMs,
        );
        child.once("exit", (code, signal) => {
            clearTimeout(timeout);
            resolve({ code, signal });
        });
    });
}

async function initialize(send, nextResponse) {
    send({
        jsonrpc: "2.0",
        id: 1,
        method: "initialize",
        params: {
            protocolVersion: "2024-11-05",
            capabilities: {},
            clientInfo: { name: "baybo-browser-test", version: "0.0.1" },
        },
    });
    const initResp = await nextResponse();
    assert.equal(initResp.id, 1);
    assert.ok(initResp.result, "initialize returned a result");

    send({ jsonrpc: "2.0", method: "notifications/initialized" });
}

test("pageIdRouting is on; pageId surfaces on the right tools", async (t) => {
    const { send, nextResponse } = startSidecar(t);

    await initialize(send, nextResponse);
    send({ jsonrpc: "2.0", id: 2, method: "tools/list" });
    const listResp = await nextResponse();
    assert.equal(listResp.id, 2);
    const tools = listResp.result.tools;

    function get(name) {
        const t = tools.find((x) => x.name === name);
        assert.ok(t, `${name} present in tools/list`);
        return t;
    }

    // Page-scoped CDDM tool: the routing flag injects pageId into its schema.
    const navigate = get("navigate_page");
    assert.ok(
        navigate.inputSchema?.properties?.pageId,
        "navigate_page exposes pageId (pageIdRouting=on)",
    );

    // Non-page-scoped CDDM tool: pageId must NOT be added.
    const listPages = get("list_pages");
    assert.equal(
        listPages.inputSchema?.properties?.pageId,
        undefined,
        "list_pages stays pageId-free (it's not pageScoped — tool reflects all open pages)",
    );

    for (const name of ["click", "fill", "new_page", "close_page", "take_snapshot", "take_screenshot"]) get(name);
    for (const name of ["screencast_start", "screencast_stop", "set_logpoints", "emulate", "lighthouse_audit"]) {
        assert.equal(tools.some((tool) => tool.name === name), false, name);
    }
    assert.ok(navigate.inputSchema.required.includes("pageId"));
    const evalScript = get("evaluate_script");
    assert.ok(
        evalScript.inputSchema?.properties?.pageId,
        "evaluate_script exposes pageId (script.js spreads pageIdSchema when routing is on)",
    );

    const readPage = get("read_page");
    assert.ok(
        readPage.inputSchema?.properties?.pageId,
        "read_page exposes pageId for multi-agent routing",
    );
    assert.equal(
        readPage.inputSchema.properties.pageId.type,
        "number",
        "read_page.pageId typed as number to match CDDM's pageId convention",
    );
    assert.deepEqual(
        readPage.inputSchema.required,
        ["pageId"],
        "read_page.pageId is required",
    );
});

// The tab cap is fully dependent on `experimentalStructuredContent`:
// CDDM's ToolHandler attaches `structuredContent` only when that arg is
// set, and the flag is off by default when CDDM is driven
// programmatically (only its own CLI passes it). Without it,
// `listOpenPages` throws on every call, `makeRoomForOne` swallows that
// and returns "nothing evicted", and the cap silently becomes a no-op —
// the exact leak it was added to fix, with every unit test still green
// because they inject fakes. The boot summary is the cheapest place to
// observe the real value without launching Chrome.
test("the CDDM flags the tab cap depends on are actually passed", async (t) => {
    const { send, nextResponse, stderr } = startSidecar(t);

    await initialize(send, nextResponse);
    // tools/list round-trips after the boot summary is emitted, so its
    // response is the signal that stderr has the line.
    send({ jsonrpc: "2.0", id: 2, method: "tools/list" });
    await nextResponse();

    const log = stderr();
    assert.match(
        log,
        /structured_content=on/,
        "experimentalStructuredContent must be passed to CDDM or the page budget can never read a page list",
    );
    assert.match(log, /page_id_routing=on/);
    assert.match(log, /max_pages=\d+/, "the effective tab cap is reported at boot");
});

test("closed parent pipes shut down the sidecar without orphaning it", async (t) => {
    const { child, send, nextResponse } = startSidecar(t);

    await initialize(send, nextResponse);
    send({ jsonrpc: "2.0", id: 2, method: "tools/list" });
    await nextResponse();

    const exited = waitForExit(child);
    child.stdout.destroy();
    child.stderr.destroy();
    child.stdin.end();
    assert.deepEqual(await exited, { code: 0, signal: null });
});


// Pins the upstream behaviour the flag above exists for. CDDM is vendored
// and its internals are not a contract, so this reads the shipped source
// rather than driving its classes — a constructor signature change should
// not fail this test, but silently making `structuredContent`
// unconditional (or renaming the arg) should, because then our flag has
// stopped being what makes the tab cap work.
test("CDDM still gates structuredContent on the arg the sidecar passes", async () => {
    const handlerSrc = resolve(here, "../dist/cddm/src/ToolHandler.js");
    const src = await readFile(handlerSrc, "utf8");
    assert.match(
        src,
        /if\s*\(\s*this\.#config\.resolved\.experimentalStructuredContent\s*\)/,
        "CDDM attaches structuredContent only under this guard; if it changed, re-check whether " +
            "the sidecar still needs experimentalStructuredContent for the page budget to see a page list",
    );
});

// This stays browser-free to verify startup is deferred until first use.
test("the browser is deferred to the first tool call", async (t) => {
    const { send, nextResponse, stderr } = startSidecar(t);

    await initialize(send, nextResponse);

    // The full tool list remains available before browser startup.
    send({ jsonrpc: "2.0", id: 2, method: "tools/list" });
    const listResp = await nextResponse();
    assert.ok(
        listResp.result.tools.some((x) => x.name === "navigate_page"),
        "tools/list must be complete before any browser exists",
    );

    const bootLog = stderr();
    assert.match(
        bootLog,
        /browser_start=deferred/,
        "the boot summary must say the browser was not started",
    );
    assert.doesNotMatch(
        bootLog,
        /chrome-devtools-mcp ready: mode=/,
        "the browser-target summary belongs to the start, not the boot",
    );

    // Park the first call until args name the final browser target.
    send({
        jsonrpc: "2.0",
        id: 3,
        method: "tools/call",
        params: { name: "list_pages", arguments: {} },
    });
    const callResp = await nextResponse();
    assert.equal(callResp.id, 3);
    assert.equal(callResp.result.isError, true, "the parked call is reported as an error");
    assert.match(
        callResp.result.content[0].text,
        /launched on first use, not at gateway boot/,
        "the model is told why, and to retry",
    );
});

test("a missing host pin reports the error and retries without downloading Chrome", async (t) => {
    const { send, nextResponse, stderr } = startSidecar(t, {
        BAYBO_BROWSER_CHROME_PATH: join(bundlePath, "missing"),
    });
    await initialize(send, nextResponse);
    async function call(id) {
        send({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "list_pages", arguments: {} } });
        return (await nextResponse()).result.content[0].text;
    }
    assert.match(await call(2), /launched on first use/);
    assert.match(await call(3), /Configured Chrome does not exist/);
    assert.match(await call(4), /Configured Chrome does not exist/);
    assert.doesNotMatch(stderr(), /installing Chrome|using cached Chrome/);
});

const testChrome = process.env.BAYBO_TEST_CHROME_PATH;
for (const mode of ["host", "cdp_url"]) {
    test(`live Chrome honors the deferred ${mode} target and page routing`, {
        skip: !testChrome,
        timeout: 45_000,
    }, async (t) => {
        const dir = mkdtempSync(join(tmpdir(), "baybo-live-chrome-"));
        const workDir = join(dir, "work");
        const tempDir = join(dir, "tmp");
        await mkdir(workDir);
        await mkdir(tempDir);
        const html = join(workDir, "article.html");
        const url = pathToFileURL(html).href;
        const marker = join(dir, "launched");
        const wrapper = join(dir, "chrome");
        await writeFile(html, "<title>Sample article</title><article><h1>Sample article</h1><p>" +
            "This is a local test of browser navigation and text extraction. ".repeat(12) +
            "</p></article>");
        await writeFile(wrapper, '#!/bin/sh\ntouch "$MARKER"\nexec "$BAYBO_TEST_CHROME_PATH" "$@"\n', { mode: 0o700 });
        let cdpUrl = "";
        let external;
        try {
            if (mode === "cdp_url") {
                external = spawn(testChrome, [
                    "--no-sandbox", "--headless", "--disable-background-networking",
                    "--no-first-run", "--remote-debugging-port=0", `--user-data-dir=${dir}/profile`,
                    "about:blank",
                ], { stdio: "ignore" });
                const portFile = join(dir, "profile", "DevToolsActivePort");
                for (let i = 0; i < 100 && !existsSync(portFile); i++) await sleep(100);
                const port = (await readFile(portFile, "utf8")).split("\n")[0];
                cdpUrl = `http://127.0.0.1:${port}`;
            }
            const { child, send, nextResponse, stderr } = startSidecar(t, {
                BAYBO_TEST_CHROME_PATH: testChrome,
                BAYBO_BROWSER_CHROME_PATH: wrapper,
                BAYBO_BROWSER_WORK_DIR: workDir,
                BAYBO_BROWSER_DOCKER_CDP_URL: cdpUrl,
                BAYBO_BROWSER_NO_SANDBOX: "1",
                TMPDIR: tempDir,
                MARKER: marker,
            });
            let id = 0;
            async function rpc(method, params) {
                send({ jsonrpc: "2.0", id: ++id, method, params });
                const response = await nextResponse();
                assert.equal(response.id, id);
                assert.ok(response.result, JSON.stringify(response.error));
                return response.result;
            }
            await rpc("initialize", {
                protocolVersion: "2024-11-05", capabilities: {},
                clientInfo: { name: "baybo-live-test", version: "1" },
            });
            send({ jsonrpc: "2.0", method: "notifications/initialized" });
            async function call(name, args = {}) {
                const result = await rpc("tools/call", { name, arguments: args });
                assert.notEqual(result.isError, true, `${result.content[0]?.text}\n${stderr()}`);
                assert.equal(result.structuredContent, undefined);
                return result.content;
            }
            const first = await rpc("tools/call", { name: "list_pages", arguments: {} });
            assert.equal(first.isError, true);
            for (let i = 0; i < 100 && !stderr().includes("install_state=ready"); i++) await sleep(50);
            const pages = await call("new_page", { url });
            const pageId = Number(pages[0].text.match(/(\d+): [^\n]*article\.html/)?.[1]);
            assert.ok(pageId, pages[0].text);
            assert.equal(existsSync(marker), mode === "host", "only the pinned host executable should launch");
            if (cdpUrl) {
                const targets = await (await fetch(cdpUrl + "/json/list")).json();
                assert.ok(targets.some((target) => target.url === url), "the page must belong to the supplied Chrome");
            }
            await call("new_page", { url: "about:blank" });
            assert.match((await call("read_page", { pageId }))[0].text, /local test of browser navigation/);
            // The operator controls focus in externally managed browsers.
            if (cdpUrl) await call("select_page", { pageId, bringToFront: true });
            assert.ok((await call("take_screenshot", { pageId })).some((block) => block.type === "image"));
            const filePath = join(workDir, "screenshot.png");
            await call("take_screenshot", { pageId, filePath });
            assert.equal((await readFile(filePath)).subarray(1, 4).toString(), "PNG");
            const outside = join(dir, "outside.png");
            const denied = await rpc("tools/call", {
                name: "take_screenshot", arguments: { pageId, filePath: outside },
            });
            assert.equal(denied.isError, true);
            assert.equal(existsSync(outside), false);
            await call("close_page", { pageId });
            assert.doesNotMatch((await call("list_pages"))[0].text, /article\.html/);
            assert.doesNotMatch(stderr(), /page budget skipped/);
            const exited = waitForExit(child);
            child.stdin.end();
            assert.deepEqual(await exited, { code: 0, signal: null });
            if (cdpUrl) assert.ok((await fetch(cdpUrl + "/json/version")).ok);
        } finally {
            if (external && external.exitCode === null && external.signalCode === null) {
                const exited = waitForExit(external);
                external.kill("SIGTERM");
                await exited;
            }
            rmSync(dir, { recursive: true, force: true });
        }
    });
}
