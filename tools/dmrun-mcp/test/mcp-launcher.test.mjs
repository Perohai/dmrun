import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  compareSemver,
  exeName,
  getPlatformTarget,
  installAntigravityPlugin,
  maybeAutoUpdateManagedPlugin,
  maybeRefreshCachedToolchain,
  resolveLocalBinary
} from "../bin/dmrun-mcp.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const binScript = path.resolve(__dirname, "..", "bin", "dmrun-mcp.mjs");
const stageScript = path.resolve(__dirname, "..", "scripts", "stage-plugin.mjs");
const repoRoot = path.resolve(__dirname, "..", "..", "..");

test("platform target, executable, and semver helpers behave accurately", () => {
  assert.equal(getPlatformTarget("linux", "x64"), "linux-x64");
  assert.equal(getPlatformTarget("darwin", "arm64"), "darwin-arm64");
  assert.equal(getPlatformTarget("win32", "x64"), "win32-x64");
  assert.equal(exeName("dmrun-lsp", "win32"), "dmrun-lsp.exe");
  assert.equal(exeName("dmrun-lsp", "linux"), "dmrun-lsp");

  assert.equal(compareSemver("0.2.3", "0.2.4"), -1);
  assert.equal(compareSemver("vscode-v0.2.4", "0.2.4"), 0);
  assert.equal(compareSemver("0.10.0", "0.2.9"), 1);
  assert.equal(compareSemver("invalid", "0.2.4"), null);
});

test("resolveLocalBinary finds compiled dmrun-lsp and --print-bin reports it (including via symlink like npx)", () => {
  const found = resolveLocalBinary("dmrun-lsp", { cwd: repoRoot });
  assert.ok(found, "expected local dmrun-lsp binary to be discoverable");
  const printed = execFileSync(process.execPath, [binScript, "--print-bin"], {
    cwd: repoRoot,
    encoding: "utf8"
  }).trim();
  assert.equal(printed, found);

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dmrun-mcp-symlink-"));
  const linkPath = path.join(tmpDir, "dmrun-mcp");
  try {
    fs.symlinkSync(binScript, linkPath);
    const viaSymlink = execFileSync(process.execPath, [linkPath, "--print-bin"], {
      cwd: repoRoot,
      encoding: "utf8"
    }).trim();
    assert.equal(viaSymlink, found);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("install-plugin installs clean Antigravity bundle and auto-updates managed copies safely", () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dmrun-plugin-install-"));
  const pluginDir = path.join(tmpDir, "plugins", "dmrun");
  const cacheDir = path.join(tmpDir, "cache");
  const statePath = path.join(cacheDir, "managed-plugin.json");

  try {
    const out = execFileSync(process.execPath, [binScript, "install-plugin", "--dir", pluginDir], {
      cwd: repoRoot,
      env: { ...process.env, DMRUN_MCP_CACHE_DIR: cacheDir },
      encoding: "utf8"
    });
    assert.match(out, /Installed \(v\d+\.\d+\.\d+\) Antigravity plugin 'dmrun'/);
    assert.ok(fs.existsSync(path.join(pluginDir, "plugin.json")));
    assert.ok(fs.existsSync(path.join(pluginDir, "assets", "logo.svg")));
    assert.ok(fs.existsSync(path.join(pluginDir, "mcp_config.json")));
    assert.ok(!fs.existsSync(path.join(pluginDir, ".mcp.json")), "Claude-only .mcp.json must be excluded");
    assert.ok(!fs.existsSync(path.join(pluginDir, ".claude-plugin")), "Claude-only .claude-plugin must be excluded");
    assert.ok(fs.existsSync(statePath), "managed-plugin.json must live in cache dir, outside plugin dir");

    const mcpCfg = JSON.parse(fs.readFileSync(path.join(pluginDir, "mcp_config.json"), "utf8"));
    assert.deepEqual(mcpCfg.mcpServers.dmrun.args, ["-y", "@dmrun/mcp@latest"]);

    // Downgrade installed plugin version to simulate an older release and verify auto-update upgrades it.
    const manifestPath = path.join(pluginDir, "plugin.json");
    const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
    manifest.version = "0.2.0";
    fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n", "utf8");

    const skippedByEnv = maybeAutoUpdateManagedPlugin({
      statePath,
      pkgVersion: "0.2.5",
      env: { ...process.env, DMRUN_MCP_NO_AUTO_UPDATE: "1" }
    });
    assert.equal(skippedByEnv.updated, false);
    assert.equal(skippedByEnv.reason, "disabled-by-env");

    const upgraded = maybeAutoUpdateManagedPlugin({
      statePath,
      pkgVersion: "0.2.5",
      env: { ...process.env, DMRUN_MCP_CACHE_DIR: cacheDir }
    });
    assert.equal(upgraded.updated, true);
    assert.equal(upgraded.from, "0.2.0");
    assert.equal(upgraded.to, "0.2.5");
    assert.equal(JSON.parse(fs.readFileSync(manifestPath, "utf8")).version, "0.2.5");

    const alreadyCurrent = maybeAutoUpdateManagedPlugin({
      statePath,
      pkgVersion: "0.2.5",
      env: { ...process.env, DMRUN_MCP_CACHE_DIR: cacheDir }
    });
    assert.equal(alreadyCurrent.updated, false);
    assert.equal(alreadyCurrent.reason, "up-to-date");

    // Symlinked developer directories must never be clobbered by auto-update or install without --force.
    const symlinkTarget = path.join(tmpDir, "linked-dmrun");
    fs.symlinkSync(pluginDir, symlinkTarget);
    assert.throws(() => installAntigravityPlugin({ targetDir: symlinkTarget, statePath }), /Refusing to overwrite symlinked/);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("maybeRefreshCachedToolchain updates stale cached binary and falls back gracefully offline", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dmrun-cache-update-"));
  const fakeBin = path.join(tmpDir, exeName("dmrun-lsp"));
  fs.writeFileSync(fakeBin, "#!/bin/sh\necho dmrun-lsp 0.2.1\n", { mode: 0o755 });
  fs.writeFileSync(path.join(tmpDir, ".version"), "0.2.1\n");

  try {
    let calls = 0;
    const upToDate = await maybeRefreshCachedToolchain(fakeBin, {
      cacheDir: tmpDir,
      pkgVersion: "0.2.1",
      download: async () => {
        calls++;
        return fakeBin;
      }
    });
    assert.equal(upToDate.updated, false);
    assert.equal(calls, 0);

    const updated = await maybeRefreshCachedToolchain(fakeBin, {
      cacheDir: tmpDir,
      pkgVersion: "0.2.5",
      download: async (_target, ver) => {
        calls++;
        assert.equal(ver, "0.2.5");
        return fakeBin;
      }
    });
    assert.equal(updated.updated, true);
    assert.equal(calls, 1);

    // When .checked already matches pkgVersion (e.g., npm package ahead of GitHub Release), skip re-downloading.
    fs.writeFileSync(path.join(tmpDir, ".checked"), "0.2.5\n");
    const alreadyChecked = await maybeRefreshCachedToolchain(fakeBin, {
      cacheDir: tmpDir,
      pkgVersion: "0.2.5",
      download: async () => {
        calls++;
        return fakeBin;
      }
    });
    assert.equal(alreadyChecked.updated, false);
    assert.equal(alreadyChecked.reason, "already-checked");
    assert.equal(calls, 1);

    const offlineFallback = await maybeRefreshCachedToolchain(fakeBin, {
      cacheDir: tmpDir,
      pkgVersion: "0.2.6",
      download: async () => {
        throw new Error("offline");
      }
    });
    assert.equal(offlineFallback.updated, false);
    assert.equal(offlineFallback.reason, "download-failed");
    assert.equal(offlineFallback.path, fakeBin);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("prepack staging script bundles clean plugin files and postpack cleans them", () => {
  const stagedDir = path.resolve(__dirname, "..", "plugin");
  try {
    execFileSync(process.execPath, [stageScript], { cwd: path.resolve(__dirname, "..") });
    assert.ok(fs.existsSync(path.join(stagedDir, "plugin.json")));
    assert.ok(fs.existsSync(path.join(stagedDir, "assets", "logo.svg")));
    assert.ok(!fs.existsSync(path.join(stagedDir, ".mcp.json")));
    assert.ok(!fs.existsSync(path.join(stagedDir, ".claude-plugin")));
  } finally {
    execFileSync(process.execPath, [stageScript, "--clean"], { cwd: path.resolve(__dirname, "..") });
  }
  assert.ok(!fs.existsSync(stagedDir));
});

test("dmrun-mcp launcher completes live MCP initialize + tools/list stdio handshake", async () => {
  const child = spawn(process.execPath, [binScript, "--workspace", path.join(repoRoot, "examples", "hello")], {
    cwd: repoRoot,
    env: { ...process.env, DMRUN_MCP_NO_AUTO_UPDATE: "1" },
    stdio: ["pipe", "pipe", "pipe"]
  });

  const lines = [];
  let buffer = "";
  const received = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("MCP handshake timed out")), 10_000);
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      buffer += chunk;
      let idx;
      while ((idx = buffer.indexOf("\n")) !== -1) {
        const line = buffer.slice(0, idx).trim();
        buffer = buffer.slice(idx + 1);
        if (line) lines.push(JSON.parse(line));
        if (lines.length >= 2) {
          clearTimeout(timer);
          resolve();
        }
      }
    });
    child.on("error", reject);
  });

  child.stdin.write(
    JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "initialize",
      params: { protocolVersion: "2025-03-26", capabilities: {} }
    }) + "\n"
  );
  child.stdin.write(JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n");
  child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }) + "\n");

  await received;
  child.stdin.end();
  await new Promise((resolve) => child.on("exit", resolve));

  assert.equal(lines[0].result.serverInfo.name, "dmrun-mcp");
  assert.ok(lines[1].result.tools.length >= 18);
  assert.ok(lines[1].result.tools.some((t) => t.name === "dm_live_world"));
  assert.ok(lines[1].result.tools.some((t) => t.name === "dm_rename"));
  assert.ok(lines[1].result.tools.some((t) => t.name === "dm_debug_session"));
  assert.ok(lines[1].result.tools.some((t) => t.name === "dm_dmm_lint"));
});
