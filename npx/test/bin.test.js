// Tests for the npx launcher. They never touch the network or ~/.openguardrails:
// a fake release (shell-script binaries) is served from a file:// base URL and
// OGR_HOME points at a throwaway directory.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, unlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { archiveName, baseUrl, gatewayArgs, parseSums, platformTarget } from "../bin.js";

const binJs = join(dirname(fileURLToPath(import.meta.url)), "..", "bin.js");
const target = platformTarget();
const skip = target ? false : `no release target for ${process.platform}/${process.arch}`;
const cleanup = [];
process.on("exit", () => cleanup.forEach((p) => rmSync(p, { recursive: true, force: true })));

function tmp(prefix) {
	const d = mkdtempSync(join(tmpdir(), prefix));
	cleanup.push(d);
	return d;
}

/** Build a fake release dir: archive + SHA256SUMS. Returns { dir, url }. */
function fakeRelease({ tamper = false } = {}) {
	const dir = tmp("ogr-npx-release-");
	const pkg = `openguardrails-${target}`;
	mkdirSync(join(dir, pkg));
	writeFileSync(join(dir, pkg, "ogr-http"), '#!/bin/sh\necho "FAKE_OGR_HTTP $*"\n');
	writeFileSync(join(dir, pkg, "ogr"), '#!/bin/sh\necho "FAKE_OGR $*"\nexit 3\n');
	chmodSync(join(dir, pkg, "ogr-http"), 0o755);
	chmodSync(join(dir, pkg, "ogr"), 0o755);
	const r = spawnSync("tar", ["-czf", archiveName(target), pkg], { cwd: dir });
	assert.equal(r.status, 0, String(r.stderr));
	rmSync(join(dir, pkg), { recursive: true });
	let sum = createHash("sha256").update(readFileSync(join(dir, archiveName(target)))).digest("hex");
	if (tamper) sum = sum.replace(/^./, sum[0] === "0" ? "1" : "0");
	writeFileSync(join(dir, "SHA256SUMS"), `${sum}  ${archiveName(target)}\n${"a".repeat(64)}  openguardrails-other.tar.gz\n`);
	return { dir, url: pathToFileURL(dir).href };
}

function run(args, env) {
	return spawnSync(process.execPath, [binJs, ...args], {
		encoding: "utf8",
		env: { ...process.env, OGR_PORT: "", OGR_APP_DIR: "", OGR_VERSION: "", OGR_OFFLINE: "", ...env },
	});
}

test("platform targets", () => {
	assert.equal(platformTarget("linux", "x64"), "x86_64-unknown-linux-gnu");
	assert.equal(platformTarget("linux", "arm64"), "aarch64-unknown-linux-gnu");
	assert.equal(platformTarget("darwin", "arm64"), "aarch64-apple-darwin");
	assert.equal(platformTarget("darwin", "x64"), "x86_64-apple-darwin");
	assert.equal(platformTarget("win32", "x64"), null);
});

test("base URL", () => {
	assert.equal(baseUrl({}), "https://github.com/openguardrails/openguardrails/releases/latest/download");
	assert.equal(baseUrl({ OGR_VERSION: "v0.2.0" }), "https://github.com/openguardrails/openguardrails/releases/download/v0.2.0");
	assert.equal(baseUrl({ OGR_DOWNLOAD_BASE_URL: "https://mirror.example/ogr/" }), "https://mirror.example/ogr");
});

test("SHA256SUMS parsing", () => {
	const m = parseSums(`${"A".repeat(64)}  x.tar.gz\n${"b".repeat(64)} *y.tar.gz\ngarbage\n`);
	assert.equal(m.get("x.tar.gz"), "a".repeat(64));
	assert.equal(m.get("y.tar.gz"), "b".repeat(64));
	assert.equal(m.size, 2);
});

test("gateway defaults are added only when missing", () => {
	const d = gatewayArgs([], { OGR_HOME: "/h" });
	assert.deepEqual(d, ["--port", "8080", "--app-dir", "/h/data"]);
	assert.deepEqual(gatewayArgs(["--port=9000", "--app-dir", "/x"], { OGR_HOME: "/h" }), ["--port=9000", "--app-dir", "/x"]);
	assert.deepEqual(gatewayArgs(["--host", "0.0.0.0"], { OGR_HOME: "/h", OGR_PORT: "1" }), ["--host", "0.0.0.0", "--app-dir", "/h/data"]);
});

test("installs from a local release, verifies, runs ogr-http and ogr, reuses the cache", { skip }, () => {
	const rel = fakeRelease();
	const home = tmp("ogr-npx-home-");
	const env = { OGR_DOWNLOAD_BASE_URL: rel.url, OGR_HOME: home };

	const gw = run(["--port", "9123"], env);
	assert.equal(gw.status, 0, gw.stderr);
	assert.match(gw.stdout, new RegExp(`FAKE_OGR_HTTP --port 9123 --app-dir ${home}/data`));
	assert.ok(existsSync(join(home, "bin", "ogr-http")));
	assert.ok(existsSync(join(home, "bin", "ogr")));
	assert.match(readFileSync(join(home, "bin", ".archive-sha256"), "utf8"), /^[0-9a-f]{64}\n$/);

	// `ogr …` runs the CLI and passes its exit code through.
	const cli = run(["ogr", "status", "--json"], env);
	assert.equal(cli.status, 3);
	assert.match(cli.stdout, /FAKE_OGR status --json/);

	// Same checksum: no download needed (the archive is gone, SHA256SUMS still matches).
	unlinkSync(join(rel.dir, archiveName(target)));
	const again = run(["--install-only"], env);
	assert.equal(again.status, 0, again.stderr);
	assert.equal(JSON.parse(again.stdout).event, "openguardrails.installed");
	assert.doesNotMatch(again.stderr, /downloading/);

	// Unreachable release but installed binaries: keep working.
	const offline = run(["--install-only"], { ...env, OGR_DOWNLOAD_BASE_URL: pathToFileURL(join(home, "nope")).href });
	assert.equal(offline.status, 0, offline.stderr);
});

test("refuses an archive whose checksum does not match", { skip }, () => {
	const rel = fakeRelease({ tamper: true });
	const home = tmp("ogr-npx-home-");
	const r = run(["--install-only"], { OGR_DOWNLOAD_BASE_URL: rel.url, OGR_HOME: home });
	assert.equal(r.status, 1);
	assert.match(r.stderr, /checksum mismatch/);
	assert.ok(!existsSync(join(home, "bin", "ogr-http")));
});

test("unknown gateway flags are rejected with a hint", { skip }, () => {
	const rel = fakeRelease();
	const r = run(["--bogus"], { OGR_DOWNLOAD_BASE_URL: rel.url, OGR_HOME: tmp("ogr-npx-home-") });
	assert.equal(r.status, 1);
	assert.match(r.stderr, /npx -y openguardrails ogr/);
});
