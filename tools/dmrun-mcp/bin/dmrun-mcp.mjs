#!/usr/bin/env node
/**
 * Zero-config MCP stdio launcher for DMRun (`dmrun-lsp --mcp`).
 *
 * Resolution order for `dmrun-lsp`:
 *   1. `DMRUN_LSP_PATH` environment variable
 *   2. Workspace / sibling `target/release` or `target/debug` checkout
 *   3. Standard OS / user install directories (`~/.local/bin`, `~/.cargo/bin`, etc.) & `PATH`
 *   4. Bundled binary inside installed VS Code / Cursor / VSCodium / Windsurf extension
 *   5. Cached release download in `~/.cache/dmrun-mcp/<target>/` (or `%LOCALAPPDATA%\dmrun-mcp`)
 *   6. Auto-download from GitHub Releases (`sernseek/dmrun`) with SHA-256 verification
 */
import { execFileSync, spawn } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import https from "node:https";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const DEFAULT_REPO = process.env.DMRUN_TOOLCHAIN_REPO || "sernseek/dmrun";

export function getPlatformTarget(platform = process.platform, arch = process.arch) {
  const p = platform === "win32" ? "win32" : platform === "darwin" ? "darwin" : "linux";
  const a = arch === "arm64" ? "arm64" : "x64";
  return `${p}-${a}`;
}

export function exeName(base, platform = process.platform) {
  return platform === "win32" ? `${base}.exe` : base;
}

export function getCacheDir(target = getPlatformTarget(), platform = process.platform) {
  if (platform === "win32") {
    const local = process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
    return path.join(local, "dmrun-mcp", target);
  }
  const base = process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
  return path.join(base, "dmrun-mcp", target);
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

export function resolveLocalBinary(name = "dmrun-lsp", opts = {}) {
  const platform = opts.platform ?? process.platform;
  const target = getPlatformTarget(platform, opts.arch ?? process.arch);
  const binFile = exeName(name, platform);

  const envKey = name === "dmrun-lsp" ? "DMRUN_LSP_PATH" : "DMRUN_BIN";
  const envVal = (opts.env ?? process.env)[envKey];
  if (envVal && isExecutableFile(envVal.trim())) {
    return path.resolve(envVal.trim());
  }

  const cwd = opts.cwd ?? process.cwd();
  const scriptDir = path.dirname(fileURLToPath(import.meta.url));
  const repoRoot = path.resolve(scriptDir, "..", "..", "..");
  // Check current workspace & package repo release builds first (never let stale sibling debug builds shadow ~/.local/bin).
  for (const root of [cwd, repoRoot]) {
    for (const rel of [path.join("target", "release", binFile), path.join("target", "debug", binFile)]) {
      const p = path.join(root, rel);
      if (isExecutableFile(p)) return p;
    }
  }

  const home = os.homedir();
  const stdDirs =
    platform === "win32"
      ? [
          path.join(process.env.LOCALAPPDATA || path.join(home, "AppData", "Local"), "DMRun"),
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
    if (isExecutableFile(p)) return p;
  }

  const siblingRelease = path.join(path.resolve(cwd, "..", "dmrun"), "target", "release", binFile);
  if (isExecutableFile(siblingRelease)) return siblingRelease;

  const pathEnv = (opts.env ?? process.env).PATH || "";
  for (const dir of pathEnv.split(path.delimiter).filter(Boolean)) {
    const p = path.join(dir, binFile);
    if (isExecutableFile(p)) return p;
  }

  const fromExt = findInEditorExtensions(binFile);
  if (fromExt) return fromExt;

  const cached = path.join(getCacheDir(target, platform), binFile);
  if (isExecutableFile(cached)) return cached;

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

async function downloadPrebuiltToolchain(target) {
  const ext = target.startsWith("win32-") ? ".zip" : ".tar.gz";
  const assetName = `dmrun-lsp-${target}${ext}`;
  const releasesUrl = `https://api.github.com/repos/${DEFAULT_REPO}/releases?per_page=20`;
  const releases = JSON.parse((await fetchBuffer(releasesUrl)).toString("utf8"));

  let archiveAsset = null;
  let sumsAsset = null;
  for (const rel of releases) {
    if (!Array.isArray(rel?.assets)) continue;
    const hit = rel.assets.find((a) => a.name === assetName);
    if (hit) {
      archiveAsset = hit;
      sumsAsset = rel.assets.find((a) => a.name === "SHA256SUMS.txt") ?? null;
      break;
    }
  }
  if (!archiveAsset?.browser_download_url) {
    throw new Error(
      `No prebuilt '${assetName}' found in GitHub Releases of ${DEFAULT_REPO}. Build locally with 'cargo build --release -p dmrun-lsp' or set DMRUN_LSP_PATH.`
    );
  }

  process.stderr.write(`[dmrun-mcp] Downloading ${assetName} from ${DEFAULT_REPO}...\n`);
  const archiveBuf = await fetchBuffer(archiveAsset.browser_download_url);

  if (sumsAsset?.browser_download_url) {
    const sumsText = (await fetchBuffer(sumsAsset.browser_download_url)).toString("utf8");
    const line = sumsText.split(/\r?\n/).find((l) => l.trim().endsWith(` ${assetName}`) || l.trim().endsWith(`*${assetName}`));
    if (line) {
      const expected = line.trim().split(/\s+/)[0].toLowerCase();
      const actual = crypto.createHash("sha256").update(archiveBuf).digest("hex").toLowerCase();
      if (expected !== actual) {
        throw new Error(`SHA-256 mismatch for ${assetName}: expected ${expected}, got ${actual}`);
      }
    }
  }

  const cacheDir = getCacheDir(target);
  fs.mkdirSync(cacheDir, { recursive: true });
  const tmpArchive = path.join(cacheDir, assetName);
  fs.writeFileSync(tmpArchive, archiveBuf);
  try {
    if (ext === ".zip") {
      execFileSync(
        "powershell",
        ["-NoProfile", "-Command", `Expand-Archive -LiteralPath '${tmpArchive}' -DestinationPath '${cacheDir}' -Force`],
        { stdio: "ignore" }
      );
    } else {
      execFileSync("tar", ["-xzf", tmpArchive, "-C", cacheDir], { stdio: "ignore" });
    }
  } finally {
    fs.rmSync(tmpArchive, { force: true });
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
  return binPath;
}

async function main() {
  const userArgs = process.argv.slice(2);
  if (userArgs.includes("-V") || userArgs.includes("--version")) {
    const pkgPath = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "package.json");
    let pkgVer = "unknown";
    try {
      pkgVer = JSON.parse(fs.readFileSync(pkgPath, "utf8")).version || "unknown";
    } catch {
      // ignore
    }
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
      "Usage: dmrun-mcp [--version] [--lsp] [--workspace <dir>] [--dme <world.dme>] [-D NAME[=VAL]]... [--print-bin]\n" +
        "Launches DMRun's unified MCP server (`dmrun-lsp --mcp`) over stdio, or LSP server with `--lsp`.\n"
    );
    process.exit(0);
  }

  let bin = resolveLocalBinary("dmrun-lsp");
  if (!bin) {
    bin = await downloadPrebuiltToolchain(getPlatformTarget());
  }

  if (userArgs.includes("--print-bin")) {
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
