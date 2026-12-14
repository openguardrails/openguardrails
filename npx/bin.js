#!/usr/bin/env node
// OpenGuardrails launcher for `npx -y openguardrails`.
//
//   npx -y openguardrails                      # gateway on http://localhost:8080
//   npx -y openguardrails --port 9000          # args go to ogr-http
//   npx -y openguardrails ogr init --guardrails recommended   # run the ogr CLI
//
// Downloads the release archive for this platform, verifies its SHA-256 against
// the release's SHA256SUMS, installs ogr-http + ogr into $OGR_HOME/bin
// (~/.openguardrails/bin, shared with scripts/install.sh) and runs it.
// Non-interactive. Progress goes to stderr; when the gateway answers /health a
// single JSON line {"event":"openguardrails.ready",...} is printed to stderr.
//
// Environment:
//   OGR_VERSION            release tag (default: latest), e.g. v7.0.0
//   OGR_DOWNLOAD_BASE_URL  where archives + SHA256SUMS live (http(s):// or file://);
//                          default https://github.com/openguardrails/openguardrails/releases/latest/download
//   OGR_HOME               install root (default ~/.openguardrails)
//   OGR_OFFLINE=1          use the installed binaries without checking for updates

import { spawn, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const REPO = "openguardrails/openguardrails";
const GATEWAY_FLAGS = new Set(["host", "port", "app-dir", "base-path", "log-level", "log-style", "help", "h", "version", "V"]);

const log = (msg) => process.stderr.write(`[openguardrails] ${msg}\n`);
const fail = (msg, code = 1) => {
	process.stderr.write(`${JSON.stringify({ event: "openguardrails.error", error: msg })}\n`);
	process.exit(code);
};

export function platformTarget(platform = process.platform, arch = process.arch) {
	const t = {
		"linux-x64": "x86_64-unknown-linux-gnu",
		"linux-arm64": "aarch64-unknown-linux-gnu",
		"darwin-arm64": "aarch64-apple-darwin",
		"darwin-x64": "x86_64-apple-darwin",
	}[`${platform}-${arch}`];
	return t ?? null;
}

export function archiveName(target) {
	return `openguardrails-${target}.tar.gz`;
}

export function baseUrl(env = process.env) {
	if (env.OGR_DOWNLOAD_BASE_URL) return env.OGR_DOWNLOAD_BASE_URL.replace(/\/+$/, "");
	const v = (env.OGR_VERSION || "latest").trim();
	if (v === "latest") return `https://github.com/${REPO}/releases/latest/download`;
	if (!/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(v)) fail(`invalid OGR_VERSION ${v} (expected latest or vX.Y.Z)`);
	return `https://github.com/${REPO}/releases/download/${v}`;
}

/** Parse a SHA256SUMS file ("<hex>  <name>" lines) into a Map name -> hex. */
export function parseSums(text) {
	const m = new Map();
	for (const line of text.split(/\r?\n/)) {
		const match = /^([0-9a-fA-F]{64})\s+\*?(\S+)$/.exec(line.trim());
		if (match) m.set(match[2], match[1].toLowerCase());
	}
	return m;
}

async function fetchBytes(url) {
	if (url.startsWith("file://")) return readFileSync(fileURLToPath(url));
	const res = await fetch(url, { redirect: "follow", signal: AbortSignal.timeout(300_000) });
	if (!res.ok) throw new Error(`GET ${url}: HTTP ${res.status}`);
	return Buffer.from(await res.arrayBuffer());
}

/** Ensure ogr-http + ogr for this platform are installed; returns the bin dir. */
export async function ensureInstalled(env = process.env) {
	const target = platformTarget();
	if (!target) fail(`unsupported platform ${process.platform}/${process.arch} (supported: linux x64/arm64, macOS arm64/x64). Use Docker or build from source.`);
	const home = env.OGR_HOME || join(homedir(), ".openguardrails");
	const bin = join(home, "bin");
	const marker = join(bin, ".archive-sha256");
	const installed = existsSync(join(bin, "ogr-http")) && existsSync(join(bin, "ogr"));
	const current = existsSync(marker) ? readFileSync(marker, "utf8").trim() : null;
	if (installed && env.OGR_OFFLINE === "1") return bin;

	const base = baseUrl(env);
	const name = archiveName(target);
	let expected;
	try {
		expected = parseSums((await fetchBytes(`${base}/SHA256SUMS`)).toString("utf8")).get(name);
	} catch (e) {
		if (installed) {
			log(`could not check for updates (${e.message}); using installed binaries`);
			return bin;
		}
		fail(`could not download ${base}/SHA256SUMS: ${e.message}. Is a release published? See https://openguardrails.com/docs/quickstart`);
	}
	if (!expected) fail(`SHA256SUMS at ${base} has no entry for ${name}`);
	if (installed && current === expected) return bin;

	log(`downloading ${name} from ${base}`);
	let data;
	try {
		data = await fetchBytes(`${base}/${name}`);
	} catch (e) {
		fail(`download failed: ${e.message}`);
	}
	const actual = createHash("sha256").update(data).digest("hex");
	if (actual !== expected) fail(`checksum mismatch for ${name}: expected ${expected}, got ${actual}; refusing to install`);

	const work = mkdtempSync(join(tmpdir(), "openguardrails-"));
	try {
		const archive = join(work, name);
		writeFileSync(archive, data);
		const r = spawnSync("tar", ["-xzf", archive, "-C", work], { stdio: ["ignore", "ignore", "pipe"] });
		if (r.status !== 0) fail(`extracting ${name} failed: ${r.stderr?.toString() || r.error}`);
		const dir = join(work, name.replace(/\.tar\.gz$/, ""));
		mkdirSync(bin, { recursive: true });
		for (const exe of ["ogr-http", "ogr"]) {
			const src = join(dir, exe);
			if (!existsSync(src)) fail(`${name} does not contain ${exe}`);
			const tmp = join(bin, `.${exe}.tmp`);
			copyFileSync(src, tmp);
			chmodSync(tmp, 0o755);
			renameSync(tmp, join(bin, exe)); // atomic; a running old binary keeps its inode
		}
		writeFileSync(marker, `${expected}\n`);
	} finally {
		rmSync(work, { recursive: true, force: true });
	}
	log(`installed ogr-http and ogr to ${bin}`);
	return bin;
}

function flagName(arg) {
	if (!arg.startsWith("-")) return null;
	return arg.replace(/^-+/, "").split("=")[0];
}

/** Gateway args with defaults (--port 8080 --app-dir ~/.openguardrails/data) filled in. */
export function gatewayArgs(args, env = process.env) {
	const given = new Set(args.map(flagName).filter(Boolean));
	for (const f of given) {
		if (!GATEWAY_FLAGS.has(f)) fail(`unknown argument --${f}. ogr-http flags: --host --port --app-dir --base-path --log-level --log-style. To run the CLI: npx -y openguardrails ogr <command>`);
	}
	const out = [...args];
	const home = env.OGR_HOME || join(homedir(), ".openguardrails");
	if (!given.has("port") && !env.OGR_PORT) out.push("--port", "8080");
	if (!given.has("app-dir") && !env.OGR_APP_DIR) out.push("--app-dir", join(home, "data"));
	return out;
}

function valueOf(args, flag, fallback) {
	for (let i = 0; i < args.length; i++) {
		if (args[i] === `--${flag}` && i + 1 < args.length) return args[i + 1];
		if (args[i].startsWith(`--${flag}=`)) return args[i].slice(flag.length + 3);
	}
	return fallback;
}

async function waitReady(url, child) {
	for (let i = 0; i < 240 && child.exitCode === null; i++) {
		try {
			const r = await fetch(`${url}/health`, { signal: AbortSignal.timeout(1000) });
			if (r.ok) return true;
		} catch {}
		await new Promise((r) => setTimeout(r, 250));
	}
	return false;
}

async function main() {
	let args = process.argv.slice(2);
	if (args[0] === "openguardrails") args = args.slice(1);
	const runCli = args[0] === "ogr";
	if (args[0] === "--install-only") {
		const bin = await ensureInstalled();
		process.stdout.write(`${JSON.stringify({ event: "openguardrails.installed", bin_dir: bin, ogr: join(bin, "ogr"), ogr_http: join(bin, "ogr-http") })}\n`);
		return;
	}
	const bin = await ensureInstalled();
	if (runCli) {
		const r = spawnSync(join(bin, "ogr"), args.slice(1), { stdio: "inherit" });
		process.exit(r.status ?? 1);
	}

	const gwArgs = gatewayArgs(args);
	const informational = gwArgs.some((a) => ["--help", "-h", "--version", "-V"].includes(a));
	const child = spawn(join(bin, "ogr-http"), gwArgs, { stdio: "inherit" });
	for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(sig, () => child.kill(sig));
	child.on("exit", (code, signal) => process.exit(code ?? (signal ? 128 : 1)));
	child.on("error", (e) => fail(`starting ogr-http: ${e.message}`));
	if (informational) return;

	const host = valueOf(gwArgs, "host", process.env.OGR_HOST || "localhost");
	const port = valueOf(gwArgs, "port", process.env.OGR_PORT || "8080");
	const shownHost = ["0.0.0.0", "::", "127.0.0.1"].includes(host) ? "localhost" : host;
	const url = `http://${shownHost}:${port}`;
	log(`starting gateway on ${url}`);
	if (await waitReady(url, child)) {
		process.stderr.write(
			`${JSON.stringify({
				event: "openguardrails.ready",
				url,
				console: `${url}/`,
				openai_base_url: `${url}/v1`,
				app_dir: valueOf(gwArgs, "app-dir", process.env.OGR_APP_DIR),
				cli: join(bin, "ogr"),
				next: "npx -y openguardrails ogr init --guardrails recommended",
			})}\n`,
		);
	}
}

const isMain = process.argv[1] && fileURLToPath(import.meta.url) === (await import("node:fs")).realpathSync(process.argv[1]);
if (isMain) main().catch((e) => fail(e?.message || String(e)));
