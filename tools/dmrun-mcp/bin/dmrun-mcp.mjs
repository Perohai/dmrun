#!/usr/bin/env node
/**
 * Zero-config MCP stdio launcher & Antigravity plugin installer/updater for DMRun (`dmrun-lsp --mcp`).
 *
 * Resolution order for `dmrun-lsp`:
 *   1. `DMRUN_LSP_PATH` environment variable
 *   2. Workspace / sibling `target/release` or `target/debug` checkout
 *   3. Standard OS / user install directories (`~/.local/bin`, `~/.cargo/bin`, etc.) & `PATH`
 *   4. Bundled binary inside installed VS Code / Cursor / VSCodium / Windsurf / Antigravity extension
 *   5. Cached release download in `~/.cache/dmrun-mcp/<target>/` (auto-updated when behind `@dmrun/mcp` version)
 *   6. Auto-download from GitHub Releases (`sernseek/dmrun`) with SHA-256 verification
 *
 * Antigravity plugin management:
 *   - `npx -y @dmrun/mcp@latest install-plugin [--dir <path>] [--no-auto-update] [--force]`
 *   - `npx -y @dmrun/mcp@latest update-plugin [--dir <path>] [--force]`
 *   - Managed installs auto-sync on subsequent `npx -y @dmrun/mcp@latest` startups unless
 *     installed with `--no-auto-update` or `DMRUN_MCP_NO_AUTO_UPDATE=1`.
 */
import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_REPO = process.env.DMRUN_TOOLCHAIN_REPO || "sernseek/dmrun";

export const ANTIGRAVITY_PLUGIN_ENTRIES = [
  "plugin.json",
  "README.md",
  "mcp_config.json",
  "assets",
  "agents",
  "rules",
  "skills"
];

const STALE_NON_ANTIGRAVITY_FILES = [".mcp.json", ".claude-plugin", ".lsp.json"];

export function getPackageRoot() {
  return path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
}

export function getPackageVersion() {
  try {
    const pkgPath = path.join(getPackageRoot(), "package.json");
    return JSON.parse(fs.readFileSync(pkgPath, "utf8")).version || "0.0.0";
  } catch {
    return "0.0.0";
  }
}

export function parseSemver(raw) {
  if (typeof raw !== "string") return null;
  const cleaned = raw.trim().replace(/^(?:vscode-)?v/i, "");
  const m = /^(\d+)\.(\d+)\.(\d+)/.exec(cleaned);
  if (!m) return null;
  return [Number(m[1]), Number(m[2]), Number(m[3])];
}

export function compareSemver(a, b) {
  const pa = parseSemver(a);
  const pb = parseSemver(b);
  if (!pa || !pb) return null;
  for (let i = 0; i < 3; i++) {
    if (pa[i] !== pb[i]) return pa[i] < pb[i] ? -1 : 1;
  }
  return 0;
}

export function getPlatformTarget(platform = process.platform, arch = process.arch) {
  const p = platform === "win32" ? "win32" : platform === "darwin" ? "darwin" : "linux";
  const a = arch === "arm64" ? "arm64" : "x64";
  return `${p}-${a}`;
}

export function exeName(base, platform = process.platform) {
  return platform === "win32" ? `${base}.exe` : base;
}

export function getCacheRoot(platform = process.platform, env = process.env) {
  if (env.DMRUN_MCP_CACHE_DIR && env.DMRUN_MCP_CACHE_DIR.trim()) {
    return path.resolve(env.DMRUN_MCP_CACHE_DIR.trim());
  }
  if (platform === "win32") {
    const local = env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
    return path.join(local, "dmrun-mcp");
  }
  const base = env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
  return path.join(base, "dmrun-mcp");
}

export function getCacheDir(target = getPlatformTarget(), platform = process.platform, env = process.env) {
  return path.join(getCacheRoot(platform, env), target);
}

export function getDefaultPluginDir(env = process.env) {
  if (env.DMRUN_PLUGIN_DIR && env.DMRUN_PLUGIN_DIR.trim()) {
    return path.resolve(env.DMRUN_PLUGIN_DIR.trim());
  }
  return path.join(os.homedir(), ".gemini", "config", "plugins", "dmrun");
}

export function getManagedPluginStatePath(platform = process.platform, env = process.env) {
  return path.join(getCacheRoot(platform, env), "managed-plugin.json");
}

export function resolveBundledPluginDir(pkgRoot = getPackageRoot()) {
  const candidates = [
    path.join(pkgRoot, "plugin"),
    path.resolve(pkgRoot, "..", "dmrun-agent-plugin")
  ];
  for (const dir of candidates) {
    if (fs.existsSync(path.join(dir, "plugin.json"))) {
      return dir;
    }
  }
  return null;
}

function readJsonSafe(filePath) {
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf8"));
  } catch {
    return null;
  }
}

function writeJsonAtomic(filePath, value) {
  fs.mkdirSync(path.dirname(filePath), { recursive: true });
  const tmp = `${filePath}.tmp.${process.pid}`;
  fs.writeFileSync(tmp, JSON.stringify(value, null, 2) + "\n", "utf8");
  fs.renameSync(tmp, filePath);
}

function copyCleanPluginBundle(sourceDir, dstDir, pkgVersion) {
  fs.mkdirSync(dstDir, { recursive: true });
  for (const entry of ANTIGRAVITY_PLUGIN_ENTRIES) {
    const from = path.join(sourceDir, entry);
    const to = path.join(dstDir, entry);
    if (!fs.existsSync(from)) continue;
    fs.rmSync(to, { recursive: true, force: true });
    fs.cpSync(from, to, { recursive: true });
  }
  for (const stale of STALE_NON_ANTIGRAVITY_FILES) {
    fs.rmSync(path.join(dstDir, stale), { recursive: true, force: true });
  }
  const manifestPath = path.join(dstDir, "plugin.json");
  const manifest = readJsonSafe(manifestPath);
  if (manifest && pkgVersion && parseSemver(pkgVersion)) {
    manifest.version = pkgVersion;
    fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n", "utf8");
  }
}

export function installAntigravityPlugin(opts = {}) {
  const env = opts.env ?? process.env;
  const platform = opts.platform ?? process.platform;
  const pkgVersion = opts.pkgVersion ?? getPackageVersion();
  const sourceDir = opts.sourceDir ?? resolveBundledPluginDir();
  if (!sourceDir) {
    throw new Error("Bundled DMRun plugin files were not found in this @dmrun/mcp installation.");
  }

  const targetDir = path.resolve(opts.targetDir ?? getDefaultPluginDir(env));
  const statePath = opts.statePath ?? getManagedPluginStatePath(platform, env);
  const autoUpdate = opts.autoUpdate ?? true;
  const force = Boolean(opts.force);

  let existingStat = null;
  try {
    existingStat = fs.lstatSync(targetDir);
  } catch {
    existingStat = null;
  }

  if (existingStat?.isSymbolicLink()) {
    if (!force) {
      throw new Error(
        `Refusing to overwrite symlinked plugin directory ${targetDir}. Pass --force to replace it with a managed copy.`
      );
    }
    fs.unlinkSync(targetDir);
    existingStat = null;
  } else if (existingStat && !existingStat.isDirectory()) {
    throw new Error(`Target plugin path exists and is not a directory: ${targetDir}`);
  }

  const previousManifest = existingStat ? readJsonSafe(path.join(targetDir, "plugin.json")) : null;
  const previousVersion = typeof previousManifest?.version === "string" ? previousManifest.version : null;

  fs.mkdirSync(path.dirname(targetDir), { recursive: true });
  const stageDir = `${targetDir}.stage.${process.pid}`;
  fs.rmSync(stageDir, { recursive: true, force: true });
  try {
    copyCleanPluginBundle(sourceDir, stageDir, pkgVersion);
    if (!existingStat) {
      fs.renameSync(stageDir, targetDir);
    } else {
      const backupDir = `${targetDir}.bak.${process.pid}`;
      fs.rmSync(backupDir, { recursive: true, force: true });
      try {
        fs.renameSync(targetDir, backupDir);
        try {
          fs.renameSync(stageDir, targetDir);
        } catch (err) {
          fs.renameSync(backupDir, targetDir);
          throw err;
        }
        fs.rmSync(backupDir, { recursive: true, force: true });
      } catch {
        // Fallback for Windows handles preventing directory rename: sync entries in place.
        copyCleanPluginBundle(stageDir, targetDir, pkgVersion);
      }
    }
  } finally {
    fs.rmSync(stageDir, { recursive: true, force: true });
  }

  const installedManifest = readJsonSafe(path.join(targetDir, "plugin.json"));
  const installedVersion = installedManifest?.version || pkgVersion;

  writeJsonAtomic(statePath, {
    managedBy: "@dmrun/mcp",
    path: targetDir,
    version: installedVersion,
    autoUpdate: Boolean(autoUpdate),
    updatedAt: new Date().toISOString()
  });

  return {
    targetDir,
    version: installedVersion,
    previousVersion,
    autoUpdate: Boolean(autoUpdate),
    statePath
  };
}

export function maybeAutoUpdateManagedPlugin(opts = {}) {
  const env = opts.env ?? process.env;
  if (env.DMRUN_MCP_NO_AUTO_UPDATE === "1") {
    return { updated: false, reason: "disabled-by-env" };
  }
  const platform = opts.platform ?? process.platform;
  const pkgVersion = opts.pkgVersion ?? getPackageVersion();
  const statePath = opts.statePath ?? getManagedPluginStatePath(platform, env);
  const state = readJsonSafe(statePath);
  if (!state || state.managedBy !== "@dmrun/mcp" || state.autoUpdate === false || typeof state.path !== "string") {
    return { updated: false, reason: "not-managed" };
  }

  const targetDir = path.resolve(state.path);
  let targetStat;
  try {
    targetStat = fs.lstatSync(targetDir);
  } catch {
    return { updated: false, reason: "missing-target" };
  }
  if (!targetStat.isDirectory() || targetStat.isSymbolicLink()) {
    return { updated: false, reason: "symlink-or-non-dir" };
  }

  const installedManifest = readJsonSafe(path.join(targetDir, "plugin.json"));
  const installedVersion = typeof installedManifest?.version === "string" ? installedManifest.version : null;
  if (installedVersion) {
    const cmp = compareSemver(installedVersion, pkgVersion);
    if (cmp !== null && cmp >= 0) {
      return { updated: false, reason: "up-to-date", version: installedVersion };
    }
  }

  const sourceDir = opts.sourceDir ?? resolveBundledPluginDir();
  if (!sourceDir) {
    return { updated: false, reason: "missing-source" };
  }

  const res = installAntigravityPlugin({
    targetDir,
    autoUpdate: true,
    sourceDir,
    statePath,
    pkgVersion,
    env,
    platform
  });
  return {
    updated: true,
    from: installedVersion,
    to: res.version,
    targetDir: res.targetDir
  };
}

function isExecutableFile(filePath) {
  try {
    const stat = fs.statSync(filePath);
    if (!stat.isFile()) return false;
    if (process.platform !== "win32") {
      fs.accessSync(filePath, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

function findInEditorExtensions(binFile) {
  const home = os.homedir();
  const extDirs = [
    path.join(home, ".vscode", "extensions"),
    path.join(home, ".cursor", "extensions"),
    path.join(home, ".vscode-oss", "extensions"),
    path.join(home, ".windsurf", "extensions"),
    path.join(home, ".antigravity", "extensions")
  ];
  const matches = [];
  for (const dir of extDirs) {
    let entries;
    try {
      entries = fs.readdirSync(dir);
    } catch {
      continue;
    }
    for (const name of entries) {
      if (!name.toLowerCase().startsWith("dmrun.vscode-dmrun-")) continue;
      const candidate = path.join(dir, name, "bin", binFile);
      if (isExecutableFile(candidate)) {
        try {
          matches.push({ candidate, mtime: fs.statSync(candidate).mtimeMs });
        } catch {
          matches.push({ candidate, mtime: 0 });
        }
      }
    }
  }
  matches.sort((a, b) => b.mtime - a.mtime);
  return matches[0]?.candidate ?? null;
}

export function resolveLocalBinaryDetailed(name = "dmrun-lsp", opts = {}) {
  const platform = opts.platform ?? process.platform;
  const env = opts.env ?? process.env;
  const target = getPlatformTarget(platform, opts.arch ?? process.arch);
  const binFile = exeName(name, platform);

  const envKey = name === "dmrun-lsp" ? "DMRUN_LSP_PATH" : "DMRUN_BIN";
  const envVal = env[envKey];
  if (envVal && isExecutableFile(envVal.trim())) {
    return { path: path.resolve(envVal.trim()), source: "env" };
  }

  const cwd = opts.cwd ?? process.cwd();
  const scriptDir = path.dirname(fileURLToPath(import.meta.url));
  const repoRoot = path.resolve(scriptDir, "..", "..", "..");
  // Check current workspace & package repo release builds first (never let stale sibling debug builds shadow ~/.local/bin).
  for (const root of [cwd, repoRoot]) {
    for (const rel of [path.join("target", "release", binFile), path.join("target", "debug", binFile)]) {
      const p = path.join(root, rel);
      if (isExecutableFile(p)) return { path: p, source: "workspace" };
    }
  }

  const home = os.homedir();
  const stdDirs =
    platform === "win32"
      ? [
          path.join(env.LOCALAPPDATA || path.join(home, "AppData", "Local"), "DMRun"),
          path.join(home, ".cargo", "bin")
        ]
      : platform === "darwin"
        ? [
            "/Applications/DMRun.app/Contents/MacOS",
            path.join(home, ".local", "bin"),
            path.join(home, ".cargo", "bin"),
            "/usr/local/bin",
            "/opt/homebrew/bin"
          ]
        : [
            path.join(home, ".local", "bin"),
            path.join(home, ".cargo", "bin"),
            "/usr/local/bin",
            "/usr/bin"
          ];

  for (const dir of stdDirs) {
    const p = path.join(dir, binFile);
    if (isExecutableFile(p)) return { path: p, source: "system" };
  }

  const siblingRelease = path.join(path.resolve(cwd, "..", "dmrun"), "target", "release", binFile);
  if (isExecutableFile(siblingRelease)) return { path: siblingRelease, source: "workspace" };

  const pathEnv = env.PATH || "";
  for (const dir of pathEnv.split(path.delimiter).filter(Boolean)) {
    const p = path.join(dir, binFile);
    if (isExecutableFile(p)) return { path: p, source: "path" };
  }

  const fromExt = findInEditorExtensions(binFile);
  if (fromExt) return { path: fromExt, source: "extension" };

  const cached = path.join(getCacheDir(target, platform, env), binFile);
  if (isExecutableFile(cached)) return { path: cached, source: "cache" };

  return null;
}

export function resolveLocalBinary(name = "dmrun-lsp", opts = {}) {
  return resolveLocalBinaryDetailed(name, opts)?.path ?? null;
}

export function readCachedToolchainVersion(cacheDir, binPath = null) {
  const stampFile = path.join(cacheDir, ".version");
  try {
    const raw = fs.readFileSync(stampFile, "utf8").trim();
    if (parseSemver(raw)) return raw;
  } catch {
    // fall back to probing --version
  }
  if (binPath && isExecutableFile(binPath)) {
    try {
      const out = execFileSync(binPath, ["--version"], { encoding: "utf8", timeout: 3000 }).trim();
      const m = /(\d+\.\d+\.\d+)/.exec(out);
      if (m) return m[1];
    } catch {
      // older binary without --version
    }
  }
  return null;
}

function fetchBuffer(rawUrl, maxRedirects = 5) {
  return new Promise((resolve, reject) => {
    const req = https.get(
      rawUrl,
      {
        headers: {
          "User-Agent": "dmrun-mcp-launcher",
          Accept: "application/vnd.github+json"
        },
        timeout: 30_000
      },
      (res) => {
        const status = res.statusCode ?? 0;
        if (status >= 300 && status < 400 && res.headers.location && maxRedirects > 0) {
          res.resume();
          const next = new URL(res.headers.location, rawUrl).toString();
          fetchBuffer(next, maxRedirects - 1).then(resolve, reject);
          return;
        }
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          const buf = Buffer.concat(chunks);
          if (status < 200 || status >= 300) {
            reject(new Error(`HTTP ${status} fetching ${rawUrl}: ${buf.toString("utf8").slice(0, 200)}`));
            return;
          }
          resolve(buf);
        });
      }
    );
    req.on("timeout", () => req.destroy(new Error(`Timed out fetching ${rawUrl}`)));
    req.on("error", reject);
  });
}

async function downloadPrebuiltToolchain(target, preferredVersion = null, env = process.env, existingCached = null) {
  const ext = target.startsWith("win32-") ? ".zip" : ".tar.gz";
  const assetName = `dmrun-lsp-${target}${ext}`;
  const releasesUrl = `https://api.github.com/repos/${DEFAULT_REPO}/releases?per_page=20`;
  const releases = JSON.parse((await fetchBuffer(releasesUrl)).toString("utf8"));

  let selectedRel = null;
  let archiveAsset = null;
  let sumsAsset = null;

  const findAsset = (rel) =>
    Array.isArray(rel?.assets) ? rel.assets.find((a) => a.name === assetName) ?? null : null;

  if (preferredVersion) {
    const wantedTag = `vscode-v${preferredVersion.replace(/^(?:vscode-)?v/i, "")}`;
    const exactRel = releases.find((r) => r?.tag_name === wantedTag && findAsset(r));
    if (exactRel) {
      selectedRel = exactRel;
      archiveAsset = findAsset(exactRel);
      sumsAsset = exactRel.assets.find((a) => a.name === "SHA256SUMS.txt") ?? null;
    }
  }
  if (!archiveAsset) {
    for (const rel of releases) {
      const hit = findAsset(rel);
      if (hit) {
        selectedRel = rel;
        archiveAsset = hit;
        sumsAsset = rel.assets.find((a) => a.name === "SHA256SUMS.txt") ?? null;
        break;
      }
    }
  }

  if (!archiveAsset?.browser_download_url) {
    throw new Error(
      `No prebuilt '${assetName}' found in GitHub Releases of ${DEFAULT_REPO}. Build locally with 'cargo build --release -p dmrun-lsp' or set DMRUN_LSP_PATH.`
    );
  }

  const releaseVer =
    typeof selectedRel?.tag_name === "string"
      ? selectedRel.tag_name.replace(/^(?:vscode-)?v/i, "")
      : preferredVersion || "";

  const cacheDir = getCacheDir(target, process.platform, env);
  if (
    existingCached?.binPath &&
    existingCached?.version &&
    releaseVer &&
    compareSemver(releaseVer, existingCached.version) !== null &&
    compareSemver(releaseVer, existingCached.version) <= 0
  ) {
    if (preferredVersion) {
      fs.mkdirSync(cacheDir, { recursive: true });
      fs.writeFileSync(path.join(cacheDir, ".checked"), `${preferredVersion}\n`, "utf8");
    }
    existingCached.skipped = true;
    return existingCached.binPath;
  }

  process.stderr.write(
    `[dmrun-mcp] Downloading ${assetName}${releaseVer ? ` (v${releaseVer})` : ""} from ${DEFAULT_REPO}...\n`
  );
  const archiveBuf = await fetchBuffer(archiveAsset.browser_download_url);

  if (sumsAsset?.browser_download_url) {
    const sumsText = (await fetchBuffer(sumsAsset.browser_download_url)).toString("utf8");
    const line = sumsText
      .split(/\r?\n/)
      .find((l) => l.trim().endsWith(` ${assetName}`) || l.trim().endsWith(`*${assetName}`));
    if (line) {
      const expected = line.trim().split(/\s+/)[0].toLowerCase();
      const actual = crypto.createHash("sha256").update(archiveBuf).digest("hex").toLowerCase();
      if (expected !== actual) {
        throw new Error(`SHA-256 mismatch for ${assetName}: expected ${expected}, got ${actual}`);
      }
    }
  }

  fs.mkdirSync(cacheDir, { recursive: true });
  const stageDir = path.join(cacheDir, `.stage-${process.pid}`);
  fs.rmSync(stageDir, { recursive: true, force: true });
  fs.mkdirSync(stageDir, { recursive: true });
  const tmpArchive = path.join(stageDir, assetName);
  fs.writeFileSync(tmpArchive, archiveBuf);
  try {
    if (ext === ".zip") {
      execFileSync(
        "powershell",
        ["-NoProfile", "-Command", `Expand-Archive -LiteralPath '${tmpArchive}' -DestinationPath '${stageDir}' -Force`],
        { stdio: "ignore" }
      );
    } else {
      execFileSync("tar", ["-xzf", tmpArchive, "-C", stageDir], { stdio: "ignore" });
    }
    fs.rmSync(tmpArchive, { force: true });
    for (const entry of fs.readdirSync(stageDir)) {
      const src = path.join(stageDir, entry);
      const dst = path.join(cacheDir, entry);
      fs.rmSync(dst, { recursive: true, force: true });
      fs.renameSync(src, dst);
    }
  } finally {
    fs.rmSync(stageDir, { recursive: true, force: true });
  }

  const binPath = path.join(cacheDir, exeName("dmrun-lsp"));
  if (process.platform !== "win32") {
    for (const name of ["dmrun-lsp", "dmrun-dap"]) {
      const p = path.join(cacheDir, name);
      if (fs.existsSync(p)) fs.chmodSync(p, 0o755);
    }
  }
  if (!isExecutableFile(binPath)) {
    throw new Error(`Downloaded archive did not contain executable ${binPath}`);
  }
  const stampedVer = parseSemver(releaseVer) ? releaseVer : readCachedToolchainVersion(cacheDir, binPath);
  if (stampedVer) {
    fs.writeFileSync(path.join(cacheDir, ".version"), `${stampedVer}\n`, "utf8");
  }
  if (preferredVersion) {
    fs.writeFileSync(path.join(cacheDir, ".checked"), `${preferredVersion}\n`, "utf8");
  }
  return binPath;
}

export async function maybeRefreshCachedToolchain(cachedBinPath, opts = {}) {
  const env = opts.env ?? process.env;
  if (env.DMRUN_MCP_NO_AUTO_UPDATE === "1") {
    return { path: cachedBinPath, updated: false, reason: "disabled-by-env" };
  }
  const target = opts.target ?? getPlatformTarget();
  const pkgVersion = opts.pkgVersion ?? getPackageVersion();
  const cacheDir = opts.cacheDir ?? path.dirname(cachedBinPath);
  const cachedVer = readCachedToolchainVersion(cacheDir, cachedBinPath);
  if (cachedVer) {
    const cmp = compareSemver(cachedVer, pkgVersion);
    if (cmp !== null && cmp >= 0) {
      return { path: cachedBinPath, updated: false, reason: "up-to-date", version: cachedVer };
    }
    try {
      const lastChecked = fs.readFileSync(path.join(cacheDir, ".checked"), "utf8").trim();
      if (lastChecked === pkgVersion) {
        return { path: cachedBinPath, updated: false, reason: "already-checked", version: cachedVer };
      }
    } catch {
      // not checked for this pkgVersion yet
    }
  }
  const existing = { binPath: cachedBinPath, version: cachedVer, skipped: false };
  const downloader =
    opts.download ??
    ((t, v) => downloadPrebuiltToolchain(t, v, env, existing));
  try {
    const nextPath = await downloader(target, pkgVersion);
    if (existing.skipped) {
      return { path: nextPath, updated: false, reason: "no-newer-release", version: cachedVer };
    }
    return { path: nextPath, updated: true, from: cachedVer, to: pkgVersion };
  } catch (err) {
    process.stderr.write(
      `[dmrun-mcp] Cached dmrun-lsp auto-update skipped (${err instanceof Error ? err.message : String(err)}); using ${cachedVer || "existing"} binary.\n`
    );
    return { path: cachedBinPath, updated: false, reason: "download-failed" };
  }
}

function parsePluginCommandArgs(args) {
  let targetDir = null;
  let autoUpdate = true;
  let force = false;
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === "--dir" && args[i + 1]) {
      targetDir = args[++i];
    } else if (arg.startsWith("--dir=")) {
      targetDir = arg.slice("--dir=".length);
    } else if (arg === "--no-auto-update") {
      autoUpdate = false;
    } else if (arg === "--force") {
      force = true;
    }
  }
  return { targetDir, autoUpdate, force };
}

async function main() {
  const userArgs = process.argv.slice(2);
  const subcommand = userArgs[0];

  if (subcommand === "install-plugin" || subcommand === "update-plugin") {
    const parsed = parsePluginCommandArgs(userArgs.slice(1));
    const res = installAntigravityPlugin({
      targetDir: parsed.targetDir ?? undefined,
      autoUpdate: subcommand === "update-plugin" ? true : parsed.autoUpdate,
      force: parsed.force
    });
    const action = res.previousVersion ? `Updated (${res.previousVersion} -> ${res.version})` : `Installed (v${res.version})`;
    process.stdout.write(`${action} Antigravity plugin 'dmrun' -> ${res.targetDir}\n`);
    process.stdout.write(
      `Auto-update on MCP launch: ${res.autoUpdate ? "enabled (via npx -y @dmrun/mcp@latest)" : "disabled"}\n`
    );
    if (subcommand === "update-plugin") {
      const resolved = resolveLocalBinaryDetailed("dmrun-lsp");
      if (!resolved) {
        const bin = await downloadPrebuiltToolchain(getPlatformTarget(), getPackageVersion());
        process.stdout.write(`Downloaded prebuilt dmrun-lsp -> ${bin}\n`);
      } else if (resolved.source === "cache") {
        const refreshed = await maybeRefreshCachedToolchain(resolved.path);
        if (refreshed.updated) {
          process.stdout.write(`Updated cached dmrun-lsp -> ${refreshed.path}\n`);
        }
      }
    }
    process.exit(0);
  }

  if (userArgs.includes("-V") || userArgs.includes("--version")) {
    const pkgVer = getPackageVersion();
    const localBin = resolveLocalBinary("dmrun-lsp");
    let lspVer = "";
    if (localBin) {
      try {
        lspVer = ` (${execFileSync(localBin, ["--version"], { encoding: "utf8", timeout: 3000 }).trim()})`;
      } catch {
        // ignore older binaries without --version
      }
    }
    process.stdout.write(`@dmrun/mcp ${pkgVer}${lspVer}\n`);
    process.exit(0);
  }
  if (userArgs.includes("-h") || userArgs.includes("--help")) {
    process.stderr.write(
      "Usage:\n" +
        "  dmrun-mcp [--version] [--lsp] [--workspace <dir>] [--dme <world.dme>] [-D NAME[=VAL]]... [--print-bin]\n" +
        "  dmrun-mcp install-plugin [--dir <path>] [--no-auto-update] [--force]\n" +
        "  dmrun-mcp update-plugin [--dir <path>] [--force]\n\n" +
        "Launches DMRun's unified MCP server (`dmrun-lsp --mcp`) over stdio, or manages the\n" +
        "Antigravity DMRun plugin bundle with automatic updates. Set DMRUN_MCP_NO_AUTO_UPDATE=1 to disable.\n"
    );
    process.exit(0);
  }

  const isPrintBin = userArgs.includes("--print-bin");
  if (!isPrintBin) {
    try {
      const sync = maybeAutoUpdateManagedPlugin();
      if (sync.updated) {
        process.stderr.write(
          `[dmrun-mcp] Auto-updated Antigravity plugin 'dmrun' ${sync.from || "unknown"} -> ${sync.to} (active on next session)\n`
        );
      }
    } catch {
      // Never block MCP startup on background plugin sync errors.
    }
  }

  const resolved = resolveLocalBinaryDetailed("dmrun-lsp");
  let bin = resolved?.path ?? null;
  if (!bin) {
    bin = await downloadPrebuiltToolchain(getPlatformTarget(), getPackageVersion());
  } else if (resolved.source === "cache" && !isPrintBin) {
    const refreshed = await maybeRefreshCachedToolchain(bin);
    bin = refreshed.path;
  }

  if (isPrintBin) {
    process.stdout.write(`${bin}\n`);
    process.exit(0);
  }

  const lspMode = userArgs.includes("--lsp");
  const forwardArgs = lspMode
    ? userArgs.filter((a) => a !== "--lsp")
    : ["--mcp", ...userArgs];

  const child = spawn(bin, forwardArgs, {
    stdio: "inherit",
    windowsHide: true
  });

  const forward = (sig) => {
    if (!child.killed) child.kill(sig);
  };
  process.on("SIGINT", () => forward("SIGINT"));
  process.on("SIGTERM", () => forward("SIGTERM"));

  child.on("error", (err) => {
    process.stderr.write(`[dmrun-mcp] Failed to spawn ${bin}: ${err.message}\n`);
    process.exit(1);
  });
  child.on("exit", (code, signal) => {
    if (signal) process.exit(1);
    process.exit(code ?? 0);
  });
}

function isDirectEntrypoint() {
  if (!process.argv[1]) return false;
  try {
    return fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url));
  } catch {
    return path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
  }
}

if (isDirectEntrypoint()) {
  main().catch((err) => {
    process.stderr.write(`[dmrun-mcp] ${err instanceof Error ? err.message : String(err)}\n`);
    process.exit(1);
  });
}
