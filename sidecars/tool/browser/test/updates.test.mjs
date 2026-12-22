import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, utimes, writeFile } from "node:fs/promises";
import https from "node:https";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { Readable } from "node:stream";
import { test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { Browser, computeExecutablePath, detectBrowserPlatform, getDownloadUrl } from "@puppeteer/browsers";

import { cachedChrome, installStableChrome, scheduleHostUpdates } from "../dist/test/chrome.mjs";
import { spawnContainer, stablePackage } from "../dist/test/docker.mjs";
import { scheduleUpdates } from "../dist/test/updates.mjs";

async function fixture(t) {
    const dir = await mkdtemp(join(tmpdir(), "baybo-updates-"));
    const controller = new AbortController();
    t.after(async () => {
        controller.abort();
        await rm(dir, { recursive: true, force: true });
    });
    return { dir, signal: controller.signal };
}

function metadata(t, body) {
    return t.mock.method(https, "get", (_url, options, callback) => {
        options.signal.throwIfAborted();
        const response = Readable.from([body]);
        response.statusCode = 200;
        callback(response);
        return response;
    });
}

function chromeRelease(t, version) {
    metadata(t, JSON.stringify({ channels: { Stable: { version } } }));
}

test("a successful check survives restart, expires after a day and stops on shutdown", async (t) => {
    const { dir, signal } = await fixture(t);
    const stamp = join(dir, "stamp");
    let checks = 0;
    const refresh = async () => { checks++; };
    await scheduleUpdates(stamp, refresh, signal);
    await scheduleUpdates(stamp, refresh, signal);
    assert.equal(checks, 1);
    const yesterday = new Date(Date.now() - 24 * 60 * 60 * 1000);
    await utimes(stamp, yesterday, yesterday);
    await scheduleUpdates(stamp, refresh, signal);
    assert.equal(checks, 2);
    await rm(stamp);
    await scheduleUpdates(stamp, refresh, AbortSignal.abort());
    assert.equal(checks, 2);
});

test("network failure cannot mark a refresh successful", async (t) => {
    const { dir, signal } = await fixture(t);
    const stamp = join(dir, "stamp");
    await scheduleUpdates(stamp, async () => { throw new Error("offline"); }, signal);
    assert.equal(existsSync(stamp), false);
});

async function cacheChrome(cacheDir, buildId, version = buildId, platform = detectBrowserPlatform()) {
    const path = computeExecutablePath({ cacheDir, browser: Browser.CHROME, platform, buildId });
    await mkdir(dirname(path), { recursive: true });
    await writeFile(path, `#!/bin/sh\necho "Google Chrome for Testing ${version}"\n`, { mode: 0o755 });
    return path;
}

test("host selects the newest runnable native build and never downgrades", async (t) => {
    const { dir, signal } = await fixture(t);
    await cacheChrome(dir, "159.0.0.9");
    const latest = await cacheChrome(dir, "159.0.0.10");
    await cacheChrome(dir, "160.0.0.1", "wrong");
    await cacheChrome(dir, "161.0.0.1", undefined, "win64");
    assert.equal((await cachedChrome(dir)).executablePath, latest);
    chromeRelease(t, "159.0.0.8");
    assert.equal((await installStableChrome(dir, signal)).executablePath, latest);
});

test("invalid metadata leaves a working host cache untouched", async (t) => {
    const { dir, signal } = await fixture(t);
    const exe = await cacheChrome(dir, "159.0.0.1");
    chromeRelease(t, "../../invalid");
    await assert.rejects(installStableChrome(dir, signal), /Invalid Chrome/);
    assert.equal((await cachedChrome(dir)).executablePath, exe);
});

test("a host update repairs partial installs and retains the previous, active and unmanaged builds", {
    skip: spawnSync("zip", ["-v"]).status !== 0,
}, async (t) => {
    const { dir, signal } = await fixture(t);
    const unmanaged = await cacheChrome(dir, "151.0.0.1");
    async function managed(version) {
        await cacheChrome(dir, version);
        const chrome = await cachedChrome(dir);
        await mkdir(join(chrome.path, ".baybo-managed"));
        return chrome;
    }
    const active = await managed("152.0.0.1");
    const platform = detectBrowserPlatform();
    await writeFile(join(dir, `.stable-${platform}`), "");
    await scheduleHostUpdates(dir, active, signal);
    const retired = await managed("153.0.0.1");
    const previous = await managed("158.0.0.1");
    const next = "159.0.0.1";
    const root = dirname(previous.path);
    const partial = join(root, `${platform}-${next}`);
    await mkdir(partial);
    const staging = join(dir, "fixture");
    await cacheChrome(staging, next);
    const filename = basename(getDownloadUrl(Browser.CHROME, platform, next).pathname);
    execFileSync("zip", ["-qr", join(root, `${next}-${filename}`), "."], {
        cwd: (await cachedChrome(staging)).path,
    });
    chromeRelease(t, next);
    assert.equal((await installStableChrome(dir, signal)).buildId, next);
    assert.equal((await cachedChrome(dir)).buildId, next);
    assert.ok(existsSync(partial + ".incomplete"));
    assert.ok(existsSync(previous.executablePath));
    assert.ok(existsSync(active.executablePath));
    assert.ok(existsSync(unmanaged));
    assert.equal(existsSync(retired.path), false);
});

const digest = "ab".repeat(32);
const version = "159.0.8154.112-1";
const index = `Package: google-chrome-beta
Version: 170.0.0.1-1
Architecture: amd64

Package: google-chrome-stable
Version: ${version}
Architecture: amd64
SHA256: ${digest}
`;

test("the Docker build needs a stable amd64 release and its own valid checksum", () => {
    assert.deepEqual(stablePackage(index), { version, sha256: digest });
    for (const bad of [
        index.replace(digest, "123"), index.replaceAll("amd64", "arm64"),
        index.replace(version, "latest"), index.replace("stable", "unstable"),
    ]) assert.throws(() => stablePackage(bad), /Invalid/);
});

async function dockerFixture(t) {
    const { dir, signal } = await fixture(t);
    const env = { PATH: `${dir}:${process.env.PATH}`, XDG_CACHE_HOME: dir, FIXTURE: dir };
    for (const [key, value] of Object.entries(env)) {
        const old = process.env[key];
        process.env[key] = value;
        t.after(() => {
            if (old === undefined) delete process.env[key];
            else process.env[key] = old;
        });
    }
    const hash = createHash("sha256");
    for (const name of ["Dockerfile", "entrypoint.sh"]) {
        await writeFile(join(dir, name), name);
        hash.update(name);
    }
    const prefix = `baybo-browser:${hash.digest("hex").slice(0, 12)}`;
    const recent = new Date().toISOString();
    const images = async (...tags) => writeFile(join(dir, "images"),
        tags.map(tag => `${tag}\t${recent}\n`).join(""));
    await images();
    await writeFile(join(dir, "docker"), `#!/bin/sh
echo "$@" >> "$FIXTURE/commands"
case "$1" in
    images) cat "$FIXTURE/images" ;;
    build) test ! -f "$FIXTURE/fail-build" ;;
    run) for arg do test ! -f "$FIXTURE/fail-$arg" || exit 1; done ;;
    port) echo 127.0.0.1:34567 ;;
esac
`, { mode: 0o755 });
    const releases = metadata(t, index);
    t.mock.method(globalThis, "fetch", async (url) => {
        assert.match(url, /\/json\/version$/);
        return Response.json({ webSocketDebuggerUrl: "ws://test" });
    });
    const opts = {
        signal, dockerDir: dir, profileDir: join(dir, "profile"),
        diskCacheBytes: 1, viewport: { width: 800, height: 600 }, onPhase() {},
    };
    return { dir, opts, prefix, images, checks: () => releases.mock.callCount(),
        commands: () => readFile(join(dir, "commands"), "utf8") };
}

test("a cold Docker build binds the version, checksum and recipe to the launched image", async (t) => {
    const f = await dockerFixture(t);
    const handle = await spawnContainer(f.opts);
    assert.equal(handle.imageTag, `${f.prefix}-${version}`);
    const commands = await f.commands();
    assert.ok(commands.includes(`build -t ${handle.imageTag} --build-arg CHROME_VERSION=${version} --build-arg CHROME_SHA256=${digest}`));
    await handle.stop();
    assert.equal(f.checks(), 1);
});

test("a failed Docker launch rolls back to the previous build for the same recipe", async (t) => {
    const f = await dockerFixture(t);
    const latest = f.prefix + "-" + version;
    const previous = f.prefix + "-159.0.8154.100-1";
    await f.images(previous, latest);
    await writeFile(join(f.dir, "fail-" + latest), "");
    const handle = await spawnContainer(f.opts);
    assert.equal(handle.imageTag, previous);
    assert.equal((await f.commands()).match(/^run /gm).length, 2);
    await handle.stop();
});

test("a failed cold build can start a recent legacy tag without rebuilding twice", async (t) => {
    const f = await dockerFixture(t);
    const legacy = "baybo-browser:123456abcdef";
    await f.images(legacy);
    await writeFile(join(f.dir, "fail-build"), "");
    const handle = await spawnContainer(f.opts);
    assert.equal(handle.imageTag, legacy);
    await handle.stop();
    assert.equal(f.checks(), 1);
});

test("a cached Docker launch uses the newest matching recipe while a failed update stays in the background", async (t) => {
    const f = await dockerFixture(t);
    const latest = f.prefix + "-159.0.8154.100-1";
    await f.images("baybo-browser:ffffffffffff-160.0.0.1-1", f.prefix + "-159.0.8154.99-1", latest);
    await writeFile(join(f.dir, "fail-build"), "");
    const handle = await spawnContainer(f.opts);
    assert.equal(handle.imageTag, latest);
    for (let i = 0; i < 100 && !(await f.commands()).includes("build -t"); i++) await sleep(10);
    const commands = await f.commands();
    assert.ok(commands.indexOf("build -t") > commands.indexOf("run -d"));
    assert.equal(commands.match(/^run /gm).length, 1);
    await handle.stop();
});

test("operator and recovery tags never trigger version lookup, image sweep or build", async (t) => {
    const f = await dockerFixture(t);
    const handle = await spawnContainer({ ...f.opts, imageTag: "operator/chrome:pinned" });
    assert.equal(handle.imageTag, "operator/chrome:pinned");
    assert.equal(f.checks(), 0);
    assert.doesNotMatch(await f.commands(), /^(images|build|rmi) /m);
    await handle.stop();
});
