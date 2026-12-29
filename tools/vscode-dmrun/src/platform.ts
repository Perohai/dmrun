import { execFile } from "child_process";
import * as crypto from "crypto";
import * as fs from "fs";
import * as https from "https";
import * as os from "os";
import * as path from "path";

export type VscodePlatformTarget =
  | "win32-x64"
  | "win32-arm64"
  | "darwin-x64"
  | "darwin-arm64"
  | "linux-x64"
  | "linux-arm64";

export interface ResolveBinaryOptions {
  configuredPath: string;
  binName: string;
  workspaceRoots: string[];
  extensionPath?: string;
  globalStoragePath?: string;
  platform?: NodeJS.Platform;
  arch?: string;
  env?: NodeJS.ProcessEnv;
  homeDir?: string;
}

export function getVscodePlatformTarget(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch
): VscodePlatformTarget | null {
  if (platform === "win32") {
    if (arch === "x64") return "win32-x64";
    if (arch === "arm64") return "win32-arm64";
  } else if (platform === "darwin") {
    if (arch === "x64") return "darwin-x64";
    if (arch === "arm64") return "darwin-arm64";
  } else if (platform === "linux") {
    if (arch === "x64") return "linux-x64";
    if (arch === "arm64") return "linux-arm64";
  }
  return null;
}

export function executableName(
  binName: string,
  platform: NodeJS.Platform = process.platform
): string {
  if (platform === "win32" && !binName.toLowerCase().endsWith(".exe")) {
    return `${binName}.exe`;
  }
  return binName;
}

export function expandUserPath(
  raw: string,
  workspaceRoot?: string,
  homeDir: string = os.homedir(),
  env: NodeJS.ProcessEnv = process.env
): string {
  const trimmed = raw.trim();
  if (!trimmed) {
    return "";
  }
  let expanded = trimmed;
  if (workspaceRoot) {
    expanded = expanded.replace(/\$\{workspaceFolder\}/g, workspaceRoot);
  }
  expanded = expanded.replace(/%([A-Za-z_][A-Za-z0-9_]*)%/g, (m, k: string) => env[k] ?? m);
  expanded = expanded.replace(/\$\{env:([A-Za-z_][A-Za-z0-9_]*)\}/g, (m, k: string) => env[k] ?? m);
  if (expanded === "~") {
    return homeDir;
  }
  if (expanded.startsWith("~/") || expanded.startsWith("~\\")) {
    return path.join(homeDir, expanded.slice(2));
  }
  return expanded;
}

export function ensureExecutableBit(
  filePath: string,
  platform: NodeJS.Platform = process.platform
): boolean {
  try {
    const stat = fs.statSync(filePath);
    if (!stat.isFile()) {
      return false;
    }
    if (platform === "win32") {
      return true;
    }
    try {
      fs.accessSync(filePath, fs.constants.X_OK);
      return true;
    } catch {
      try {
        fs.chmodSync(filePath, 0o755);
        fs.accessSync(filePath, fs.constants.X_OK);
        return true;
      } catch {
        return false;
      }
    }
  } catch {
    return false;
  }
}

export function getOsDefaultInstallDirs(
  platform: NodeJS.Platform = process.platform,
  env: NodeJS.ProcessEnv = process.env,
  homeDir: string = os.homedir()
): string[] {
  const dirs: string[] = [];
  const push = (p?: string) => {
    if (p && p.trim()) {
      dirs.push(p.trim());
    }
  };

  if (env.DMRUN_CLIENT_HOME) {
    push(env.DMRUN_CLIENT_HOME);
    push(path.join(env.DMRUN_CLIENT_HOME, "bin"));
  }

  if (platform === "win32") {
    if (env.LOCALAPPDATA) {
      push(path.join(env.LOCALAPPDATA, "DMRun"));
      push(path.join(env.LOCALAPPDATA, "DMRun", "bin"));
      push(path.join(env.LOCALAPPDATA, "Programs", "DMRun"));
    }
    if (env.ProgramFiles) {
      push(path.join(env.ProgramFiles, "DMRun"));
      push(path.join(env.ProgramFiles, "DMRun", "bin"));
    }
    push(path.join(homeDir, ".cargo", "bin"));
  } else if (platform === "darwin") {
    push("/Applications/DMRun.app/Contents/MacOS");
    push(path.join(homeDir, "Applications", "DMRun.app", "Contents", "MacOS"));
    push(path.join(homeDir, ".local", "bin"));
    push(path.join(homeDir, ".cargo", "bin"));
    push("/opt/homebrew/bin");
    push("/usr/local/bin");
  } else {
    push(path.join(homeDir, ".local", "bin"));
    push(path.join(homeDir, ".cargo", "bin"));
    push("/opt/dmrun");
    push("/opt/dmrun/bin");
    push("/usr/local/bin");
  }

  return dirs;
}

export function resolveBinaryCrossPlatform(opts: ResolveBinaryOptions): string | null {
  const platform = opts.platform ?? process.platform;
  const arch = opts.arch ?? process.arch;
  const env = opts.env ?? process.env;
  const homeDir = opts.homeDir ?? os.homedir();
  const exeName = executableName(opts.binName, platform);
  const pathApi = platform === "win32" ? path.win32 : path;

  // 1. Explicit custom configuration path (`""` or `"builtin"` selects bundled/auto-detected binary).
  const rawConfigured = opts.configuredPath.trim();
  const useBuiltin = !rawConfigured || rawConfigured.toLowerCase() === "builtin";
  const expanded = useBuiltin
    ? ""
    : expandUserPath(rawConfigured, opts.workspaceRoots[0], homeDir, env);
  if (expanded) {
    if (ensureExecutableBit(expanded, platform)) {
      return expanded;
    }
    if (pathApi.isAbsolute(expanded)) {
      return null;
    }
  }

  // 2. Bundled binaries inside the installed extension (platform-specific VSIX or multi-target layout).
  if (opts.extensionPath) {
    const target = getVscodePlatformTarget(platform, arch);
    const bundledCandidates: string[] = [];
    if (target) {
      bundledCandidates.push(path.join(opts.extensionPath, "bin", target, exeName));
    }
    bundledCandidates.push(path.join(opts.extensionPath, "bin", exeName));
    for (const cand of bundledCandidates) {
      if (ensureExecutableBit(cand, platform)) {
        return cand;
      }
    }
  }

  // 3. Auto-downloaded managed toolchain in VS Code globalStorageUri.
  if (opts.globalStoragePath) {
    const managed = path.join(opts.globalStoragePath, "bin", exeName);
    if (ensureExecutableBit(managed, platform)) {
      return managed;
    }
  }

  // 4. Auto-detect inside workspace roots (and sibling dmrun repo for local development).
  const candidateBases = new Set<string>();
  for (const root of opts.workspaceRoots) {
    candidateBases.add(root);
    const parent = path.dirname(root);
    candidateBases.add(parent);
    const siblingDmrun = path.join(parent, "dmrun");
    if (fs.existsSync(siblingDmrun)) {
      candidateBases.add(siblingDmrun);
    }
  }

  const relativeTargets = [
    path.join("target", "release", exeName),
    path.join("target", "fast-release", exeName),
    path.join("target", "dev-fast", exeName),
    path.join("target", "debug", exeName),
    path.join("server", "target", "release", exeName),
    path.join("server", "target", "fast-release", exeName),
    path.join("server", "target", "dev-fast", exeName),
    path.join("server", "target", "debug", exeName),
    path.join("tools", "dm-lsp", "target", "release", exeName),
    path.join("tools", "dm-lsp", "target", "fast-release", exeName),
    path.join("tools", "dm-lsp", "target", "dev-fast", exeName),
    path.join("tools", "dm-lsp", "target", "debug", exeName)
  ];

  for (const base of candidateBases) {
    for (const rel of relativeTargets) {
      const full = path.join(base, rel);
      if (ensureExecutableBit(full, platform)) {
        return full;
      }
    }
  }

  // 5. Standard OS install locations.
  for (const dir of getOsDefaultInstallDirs(platform, env, homeDir)) {
    const full = path.join(dir, exeName);
    if (ensureExecutableBit(full, platform)) {
      return full;
    }
  }

  // 6. Search PATH.
  const envPath = env.PATH ?? env.Path ?? "";
  const delim = platform === "win32" ? ";" : ":";
  for (const dir of envPath.split(delim)) {
    if (!dir) {
      continue;
    }
    const full = path.join(dir, exeName);
    if (ensureExecutableBit(full, platform)) {
      return full;
    }
  }

  return null;
}

/**
 * Quote a single CLI argument safely across POSIX shells (bash/zsh/sh) and Windows
 * terminals (PowerShell & cmd.exe).
 */
export function shellQuoteForPlatform(
  arg: string,
  platform: NodeJS.Platform = process.platform
): string {
  if (platform === "win32") {
    if (/^[A-Za-z0-9_./:\\=-]+$/.test(arg)) {
      return arg;
    }
    return `"${arg.replace(/"/g, '\\"')}"`;
  }
  if (/^[A-Za-z0-9_./:=+-]+$/.test(arg)) {
    return arg;
  }
  return `'${arg.replace(/'/g, "'\\''")}'`;
}

/**
 * Format an executable + argument vector for `vscode.Terminal.sendText(...)`.
 * On Windows PowerShell, invoking a quoted path requires the `& ` call operator.
 */
export function formatTerminalCommand(
  bin: string,
  args: string[],
  platform: NodeJS.Platform = process.platform,
  shellHint?: string
): string {
  const quotedBin = shellQuoteForPlatform(bin, platform);
  const quotedArgs = args.map((a) => shellQuoteForPlatform(a, platform));
  if (platform === "win32" && quotedBin.startsWith('"')) {
    const lowerShell = (shellHint ?? "").toLowerCase();
    const isCmd = lowerShell.endsWith("cmd.exe") || lowerShell === "cmd";
    if (!isCmd) {
      return [`& ${quotedBin}`, ...quotedArgs].join(" ");
    }
  }
  return [quotedBin, ...quotedArgs].join(" ");
}

/**
 * Format an executable + arguments with per-command environment overrides across
 * POSIX shells, Windows PowerShell, and cmd.exe.
 */
export function formatTerminalCommandWithEnv(
  bin: string,
  args: string[],
  envVars: Record<string, string>,
  platform: NodeJS.Platform = process.platform,
  shellHint?: string
): string {
  const baseCmd = formatTerminalCommand(bin, args, platform, shellHint);
  const entries = Object.entries(envVars).filter(([k]) => /^[A-Za-z_][A-Za-z0-9_]*$/.test(k));
  if (entries.length === 0) {
    return baseCmd;
  }
  if (platform === "win32") {
    const lowerShell = (shellHint ?? "").toLowerCase();
    const isCmd = lowerShell.endsWith("cmd.exe") || lowerShell === "cmd";
    if (isCmd) {
      const sets = entries.map(([k, v]) => `set "${k}=${v.replace(/"/g, "")}"`);
      return `${sets.join(" && ")} && ${baseCmd}`;
    }
    const sets = entries.map(([k, v]) => `$env:${k}='${v.replace(/'/g, "''")}'`);
    return `${sets.join("; ")}; ${baseCmd}`;
  }
  const assigns = entries.map(([k, v]) => `${k}=${shellQuoteForPlatform(v, platform)}`);
  return `${assigns.join(" ")} ${baseCmd}`;
}

// ---------------------------------------------------------------------------
// Cross-platform GitHub Release Toolchain Downloader (zero npm dependencies)
// ---------------------------------------------------------------------------

interface GithubReleaseAsset {
  name?: string;
  browser_download_url?: string;
}

interface GithubReleaseDto {
  tag_name?: string;
  assets?: GithubReleaseAsset[];
}

export interface DownloadToolchainOptions {
  storageDir: string;
  repo?: string;
  platform?: NodeJS.Platform;
  arch?: string;
  onProgress?: (msg: string) => void;
}

export async function downloadToolchainFromGithub(
  opts: DownloadToolchainOptions
): Promise<{ binDir: string; tag: string; files: string[] }> {
  const platform = opts.platform ?? process.platform;
  const arch = opts.arch ?? process.arch;
  const target = getVscodePlatformTarget(platform, arch);
  if (!target) {
    throw new Error(`Unsupported platform/arch: ${platform}-${arch}`);
  }

  const repo = (opts.repo ?? "sernseek/dmrun").trim();
  const isWin = platform === "win32";
  const expectedAssetName = isWin ? `dmrun-lsp-${target}.zip` : `dmrun-lsp-${target}.tar.gz`;

  opts.onProgress?.(`Querying ${repo} releases for ${expectedAssetName}...`);
  const releases = await fetchJsonWithRedirects<GithubReleaseDto[]>(
    `https://api.github.com/repos/${repo}/releases?per_page=20`
  );

  let matchedRelease: GithubReleaseDto | undefined;
  let matchedAsset: GithubReleaseAsset | undefined;
  for (const rel of releases) {
    const asset = (rel.assets ?? []).find((a) => a.name === expectedAssetName);
    if (asset?.browser_download_url) {
      matchedRelease = rel;
      matchedAsset = asset;
      break;
    }
  }

  if (!matchedRelease || !matchedAsset?.browser_download_url) {
    throw new Error(
      `Could not find prebuilt asset '${expectedAssetName}' in ${repo} GitHub Releases.`
    );
  }

  const binDir = path.join(opts.storageDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dmrun-toolchain-"));
  const archivePath = path.join(tmpDir, expectedAssetName);

  try {
    opts.onProgress?.(`Downloading ${expectedAssetName} (${matchedRelease.tag_name ?? "latest"})...`);
    await downloadFileWithRedirects(matchedAsset.browser_download_url, archivePath);

    // Verify SHA-256 checksum if SHA256SUMS.txt is published alongside the archive.
    const sumsAsset = (matchedRelease.assets ?? []).find(
      (a) => a.name === "SHA256SUMS.txt" || a.name === "dmrun-lsp-SHA256SUMS.txt"
    );
    if (sumsAsset?.browser_download_url) {
      try {
        const sumsText = await fetchTextWithRedirects(sumsAsset.browser_download_url);
        const expectedHash = parseChecksumForFile(sumsText, expectedAssetName);
        if (expectedHash) {
          const actualHash = sha256File(archivePath);
          if (actualHash.toLowerCase() !== expectedHash.toLowerCase()) {
            throw new Error(
              `SHA-256 mismatch for ${expectedAssetName}: expected ${expectedHash}, got ${actualHash}`
            );
          }
        }
      } catch (err) {
        if (err instanceof Error && err.message.includes("SHA-256 mismatch")) {
          throw err;
        }
        // Optional checksum download failure should not block extraction when absent.
      }
    }

    const extractDir = path.join(tmpDir, "extracted");
    fs.mkdirSync(extractDir, { recursive: true });
    opts.onProgress?.(`Extracting ${expectedAssetName}...`);
    await extractArchive(archivePath, extractDir, isWin);

    const wantedNames = [executableName("dmrun-lsp", platform), executableName("dmrun-dap", platform)];
    const installed: string[] = [];
    for (const exe of wantedNames) {
      const found = findFileRecursive(extractDir, exe);
      if (found) {
        const dest = path.join(binDir, exe);
        fs.copyFileSync(found, dest);
        ensureExecutableBit(dest, platform);
        installed.push(dest);
      }
    }

    if (installed.length === 0) {
      throw new Error(`Archive ${expectedAssetName} did not contain ${wantedNames[0]}`);
    }

    return {
      binDir,
      tag: matchedRelease.tag_name ?? "latest",
      files: installed
    };
  } finally {
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    } catch {
      // ignore cleanup failure
    }
  }
}

export interface DownloadRuntimeResult {
  binDir: string;
  binPath: string;
  webDir?: string;
  clientDir?: string;
  tag: string;
}

/**
 * Parse a user-entered port number (e.g. `8888`) or full URL (`http://127.0.0.1:8888`)
 * into a normalized base URL, preserving the current protocol/host when only a port is given.
 */
export function parsePortOrUrlInput(raw: string, currentUrl: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) {
    return null;
  }
  if (/^\d{1,5}$/.test(trimmed)) {
    const port = Number(trimmed);
    if (!Number.isInteger(port) || port < 1 || port > 65535) {
      return null;
    }
    try {
      const parsed = new URL(currentUrl);
      const host = parsed.hostname.includes(":") ? `[${parsed.hostname}]` : parsed.hostname;
      return `${parsed.protocol}//${host}:${port}`;
    } catch {
      return `http://127.0.0.1:${port}`;
    }
  }
  try {
    const withScheme = /^https?:\/\//i.test(trimmed) ? trimmed : `http://${trimmed}`;
    const parsed = new URL(withScheme);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
      return null;
    }
    return parsed.toString().replace(/\/+$/, "");
  } catch {
    return null;
  }
}

export async function downloadRuntimeFromGithub(
  opts: DownloadToolchainOptions
): Promise<DownloadRuntimeResult> {
  const platform = opts.platform ?? process.platform;
  const arch = opts.arch ?? process.arch;
  const target = getVscodePlatformTarget(platform, arch);
  if (!target) {
    throw new Error(`Unsupported platform/arch: ${platform}-${arch}`);
  }

  const repo = (opts.repo ?? "sernseek/dmrun").trim();
  const isWin = platform === "win32";
  const runtimeAssetName = isWin ? `dmrun-runtime-${target}.zip` : `dmrun-runtime-${target}.tar.gz`;

  opts.onProgress?.(`Querying ${repo} releases for ${runtimeAssetName}...`);
  const releases = await fetchJsonWithRedirects<GithubReleaseDto[]>(
    `https://api.github.com/repos/${repo}/releases?per_page=30`
  );

  let matchedRelease: GithubReleaseDto | undefined;
  let matchedAsset: GithubReleaseAsset | undefined;
  let webClientAsset: GithubReleaseAsset | undefined;

  // 1. Prefer cross-platform `dmrun-runtime-<target>.(tar.gz|zip)` archive.
  for (const rel of releases) {
    const asset = (rel.assets ?? []).find((a) => a.name === runtimeAssetName);
    if (asset?.browser_download_url) {
      matchedRelease = rel;
      matchedAsset = asset;
      break;
    }
  }

  // 2. Fallback on linux-x64: match `release-engine.yml` assets (`dmrun-engine-linux-x86_64-*.tar.gz` + `dmrun-web-client-*.tar.gz`).
  if (!matchedAsset && target === "linux-x64") {
    for (const rel of releases) {
      const assets = rel.assets ?? [];
      const eng = assets.find(
        (a) =>
          typeof a.name === "string" &&
          /^dmrun-engine-linux-x86_64-.*\.tar\.gz$/i.test(a.name) &&
          a.browser_download_url
      );
      if (eng) {
        matchedRelease = rel;
        matchedAsset = eng;
        webClientAsset = assets.find(
          (a) =>
            typeof a.name === "string" &&
            /^dmrun-web-client-.*\.tar\.gz$/i.test(a.name) &&
            a.browser_download_url
        );
        break;
      }
    }
  }

  if (!matchedRelease || !matchedAsset?.browser_download_url || !matchedAsset.name) {
    throw new Error(
      `No prebuilt DMRun runtime archive ('${runtimeAssetName}') found in ${repo} GitHub Releases.`
    );
  }

  const binDir = path.join(opts.storageDir, "bin");
  fs.mkdirSync(binDir, { recursive: true });
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "dmrun-runtime-"));
  const archivePath = path.join(tmpDir, matchedAsset.name);

  try {
    opts.onProgress?.(`Downloading ${matchedAsset.name} (${matchedRelease.tag_name ?? "latest"})...`);
    await downloadFileWithRedirects(matchedAsset.browser_download_url, archivePath);

    const sumsAsset = (matchedRelease.assets ?? []).find(
      (a) => a.name === "SHA256SUMS.txt" || a.name === "dmrun-lsp-SHA256SUMS.txt"
    );
    let sumsText = "";
    if (sumsAsset?.browser_download_url) {
      try {
        sumsText = await fetchTextWithRedirects(sumsAsset.browser_download_url);
        const expectedHash = parseChecksumForFile(sumsText, matchedAsset.name);
        if (expectedHash) {
          const actualHash = sha256File(archivePath);
          if (actualHash.toLowerCase() !== expectedHash.toLowerCase()) {
            throw new Error(
              `SHA-256 mismatch for ${matchedAsset.name}: expected ${expectedHash}, got ${actualHash}`
            );
          }
        }
      } catch (err) {
        if (err instanceof Error && err.message.includes("SHA-256 mismatch")) {
          throw err;
        }
      }
    }

    const extractDir = path.join(tmpDir, "extracted");
    fs.mkdirSync(extractDir, { recursive: true });
    opts.onProgress?.(`Extracting ${matchedAsset.name}...`);
    await extractArchive(archivePath, extractDir, matchedAsset.name.toLowerCase().endsWith(".zip"));

    const exe = executableName("dmrun", platform);
    const foundBin = findFileRecursive(extractDir, exe);
    if (!foundBin) {
      throw new Error(`Archive ${matchedAsset.name} did not contain ${exe}`);
    }
    const destBin = path.join(binDir, exe);
    fs.copyFileSync(foundBin, destBin);
    ensureExecutableBit(destBin, platform);

    // Copy optional bundled Studio `web/` and Web Client `client/` assets next to `dmrun`.
    let webDir: string | undefined;
    const foundStudioIndex = findDirContaining(extractDir, "web", "index.html");
    if (foundStudioIndex) {
      webDir = path.join(binDir, "web");
      fs.rmSync(webDir, { recursive: true, force: true });
      copyDirRecursive(foundStudioIndex, webDir);
    }

    let clientDir: string | undefined;
    const foundClientDir = findDirContaining(extractDir, "client", "index.html");
    if (foundClientDir) {
      clientDir = path.join(binDir, "client");
      fs.rmSync(clientDir, { recursive: true, force: true });
      copyDirRecursive(foundClientDir, clientDir);
    } else if (webClientAsset?.browser_download_url && webClientAsset.name) {
      const webArchive = path.join(tmpDir, webClientAsset.name);
      opts.onProgress?.(`Downloading ${webClientAsset.name}...`);
      await downloadFileWithRedirects(webClientAsset.browser_download_url, webArchive);
      if (sumsText) {
        const expectedWebHash = parseChecksumForFile(sumsText, webClientAsset.name);
        if (expectedWebHash) {
          const actualWebHash = sha256File(webArchive);
          if (actualWebHash.toLowerCase() !== expectedWebHash.toLowerCase()) {
            throw new Error(
              `SHA-256 mismatch for ${webClientAsset.name}: expected ${expectedWebHash}, got ${actualWebHash}`
            );
          }
        }
      }
      clientDir = path.join(binDir, "client");
      fs.rmSync(clientDir, { recursive: true, force: true });
      fs.mkdirSync(clientDir, { recursive: true });
      await extractArchive(webArchive, clientDir, webClientAsset.name.toLowerCase().endsWith(".zip"));
    }

    return {
      binDir,
      binPath: destBin,
      webDir,
      clientDir,
      tag: matchedRelease.tag_name ?? "latest"
    };
  } finally {
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    } catch {
      // ignore cleanup failure
    }
  }
}

function findDirContaining(rootDir: string, dirName: string, sentinelFile: string): string | null {
  const lower = dirName.toLowerCase();
  for (const entry of fs.readdirSync(rootDir, { withFileTypes: true })) {
    if (!entry.isDirectory()) continue;
    const full = path.join(rootDir, entry.name);
    if (entry.name.toLowerCase() === lower && fs.existsSync(path.join(full, sentinelFile))) {
      return full;
    }
    const nested = findDirContaining(full, dirName, sentinelFile);
    if (nested) return nested;
  }
  return null;
}

function copyDirRecursive(src: string, dest: string): void {
  fs.mkdirSync(dest, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const s = path.join(src, entry.name);
    const d = path.join(dest, entry.name);
    if (entry.isDirectory()) {
      copyDirRecursive(s, d);
    } else if (entry.isFile()) {
      fs.copyFileSync(s, d);
    }
  }
}

export function parseChecksumForFile(sumsText: string, fileName: string): string | null {
  for (const line of sumsText.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const m = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(trimmed);
    if (m && path.basename(m[2].trim()) === fileName) {
      return m[1].toLowerCase();
    }
  }
  return null;
}

function sha256File(filePath: string): string {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex");
}

function findFileRecursive(dir: string, targetName: string): string | null {
  const lower = targetName.toLowerCase();
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isFile() && entry.name.toLowerCase() === lower) {
      return full;
    }
    if (entry.isDirectory()) {
      const nested = findFileRecursive(full, targetName);
      if (nested) return nested;
    }
  }
  return null;
}

function extractArchive(archivePath: string, destDir: string, isZip: boolean): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    if (isZip) {
      // Windows 10+ ships bsdtar (`tar -xf`), with PowerShell Expand-Archive fallback.
      execFile("tar", ["-xf", archivePath, "-C", destDir], { windowsHide: true }, (tarErr) => {
        if (!tarErr) {
          resolve();
          return;
        }
        execFile(
          "powershell.exe",
          [
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            `Expand-Archive -LiteralPath '${archivePath.replace(/'/g, "''")}' -DestinationPath '${destDir.replace(/'/g, "''")}' -Force`
          ],
          { windowsHide: true },
          (psErr) => {
            if (psErr) {
              reject(new Error(`Failed to extract ZIP archive: ${psErr.message}`));
            } else {
              resolve();
            }
          }
        );
      });
    } else {
      execFile("tar", ["-xzf", archivePath, "-C", destDir], { windowsHide: true }, (err) => {
        if (err) {
          reject(new Error(`Failed to extract tar.gz archive: ${err.message}`));
        } else {
          resolve();
        }
      });
    }
  });
}

function fetchTextWithRedirects(rawUrl: string, maxRedirects = 5): Promise<string> {
  return new Promise<string>((resolve, reject) => {
    const req = https.get(
      rawUrl,
      {
        headers: {
          "User-Agent": "vscode-dmrun",
          Accept: "application/vnd.github+json"
        },
        timeout: 20_000
      },
      (res) => {
        const status = res.statusCode ?? 0;
        if (status >= 300 && status < 400 && res.headers.location && maxRedirects > 0) {
          res.resume();
          const next = new URL(res.headers.location, rawUrl).toString();
          fetchTextWithRedirects(next, maxRedirects - 1).then(resolve, reject);
          return;
        }
        const chunks: Buffer[] = [];
        res.on("data", (c: Buffer) => chunks.push(c));
        res.on("end", () => {
          const text = Buffer.concat(chunks).toString("utf8");
          if (status < 200 || status >= 300) {
            reject(new Error(`HTTP ${status} fetching ${rawUrl}: ${text.slice(0, 200)}`));
            return;
          }
          resolve(text);
        });
      }
    );
    req.on("timeout", () => req.destroy(new Error(`Timed out fetching ${rawUrl}`)));
    req.on("error", reject);
  });
}

async function fetchJsonWithRedirects<T>(rawUrl: string): Promise<T> {
  const text = await fetchTextWithRedirects(rawUrl);
  return JSON.parse(text) as T;
}

function downloadFileWithRedirects(
  rawUrl: string,
  destPath: string,
  maxRedirects = 5
): Promise<void> {
  return new Promise<void>((resolve, reject) => {
    const req = https.get(
      rawUrl,
      {
        headers: { "User-Agent": "vscode-dmrun" },
        timeout: 60_000
      },
      (res) => {
        const status = res.statusCode ?? 0;
        if (status >= 300 && status < 400 && res.headers.location && maxRedirects > 0) {
          res.resume();
          const next = new URL(res.headers.location, rawUrl).toString();
          downloadFileWithRedirects(next, destPath, maxRedirects - 1).then(resolve, reject);
          return;
        }
        if (status < 200 || status >= 300) {
          res.resume();
          reject(new Error(`HTTP ${status} downloading ${rawUrl}`));
          return;
        }
        const out = fs.createWriteStream(destPath);
        res.pipe(out);
        out.on("finish", () => out.close(() => resolve()));
        out.on("error", reject);
      }
    );
    req.on("timeout", () => req.destroy(new Error(`Timed out downloading ${rawUrl}`)));
    req.on("error", reject);
  });
}
