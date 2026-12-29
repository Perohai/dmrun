#!/usr/bin/env node
/**
 * Cross-platform zero-dependency VSIX packager for DMRun VS Code Extension.
 *
 * Works identically on Windows, macOS, and Linux without requiring Python, zip,
 * or internet access. Supports both universal packages and official VS Code
 * platform-specific VSIX targets (`win32-x64`, `win32-arm64`, `darwin-x64`,
 * `darwin-arm64`, `linux-x64`, `linux-arm64`) with bundled `dmrun-lsp` / `dmrun-dap`.
 *
 * Usage:
 *   node package-vsix.mjs [--target universal|linux-x64|win32-x64|...] [--bin-dir <dir>] [--out <path>] [--no-build]
 */
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import zlib from "node:zlib";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const VALID_TARGETS = new Set([
  "universal",
  "win32-x64",
  "win32-arm64",
  "darwin-x64",
  "darwin-arm64",
  "linux-x64",
  "linux-arm64"
]);

function parseArgs(argv) {
  const opts = {
    target: "universal",
    binDir: "",
    out: "",
    skipBuild: false
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--target") {
      opts.target = argv[++i] ?? "universal";
    } else if (arg === "--bin-dir") {
      opts.binDir = argv[++i] ?? "";
    } else if (arg === "--out") {
      opts.out = argv[++i] ?? "";
    } else if (arg === "--no-build") {
      opts.skipBuild = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node package-vsix.mjs [--target universal|win32-x64|win32-arm64|darwin-x64|darwin-arm64|linux-x64|linux-arm64] [--bin-dir <dir>] [--out <file.vsix>] [--no-build]"
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  if (!VALID_TARGETS.has(opts.target)) {
    throw new Error(
      `Unsupported --target '${opts.target}'. Expected one of: ${Array.from(VALID_TARGETS).join(", ")}`
    );
  }
  return opts;
}

function xmlEscape(str) {
  return String(str)
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;");
}

// Standard IEEE 802.3 CRC32 table for ZIP archive headers.
const CRC_TABLE = (() => {
  const table = new Uint32Array(256);
  for (let i = 0; i < 256; i++) {
    let c = i;
    for (let k = 0; k < 8; k++) {
      c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1;
    }
    table[i] = c >>> 0;
  }
  return table;
})();

function crc32(buf) {
  let c = 0xffffffff;
  for (let i = 0; i < buf.length; i++) {
    c = CRC_TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
  }
  return (c ^ 0xffffffff) >>> 0;
}

function buildZip(entries) {
  const localParts = [];
  const centralParts = [];
  let offset = 0;

  // Fixed DOS timestamp (2026-01-01 00:00:00) for reproducible builds.
  const dosTime = 0;
  const dosDate = ((2026 - 1980) << 9) | (1 << 5) | 1;

  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name.replace(/\\/g, "/"), "utf8");
    const rawBuf = Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data, "utf8");
    const compBuf = zlib.deflateRawSync(rawBuf, { level: 9 });
    const checksum = crc32(rawBuf);
    const unixMode = entry.executable ? 0o100755 : 0o100644;

    const lfh = Buffer.alloc(30);
    lfh.writeUInt32LE(0x04034b50, 0);
    lfh.writeUInt16LE(20, 4);
    lfh.writeUInt16LE(0x0800, 6); // UTF-8 filename flag
    lfh.writeUInt16LE(8, 8); // DEFLATE
    lfh.writeUInt16LE(dosTime, 10);
    lfh.writeUInt16LE(dosDate, 12);
    lfh.writeUInt32LE(checksum, 14);
    lfh.writeUInt32LE(compBuf.length, 18);
    lfh.writeUInt32LE(rawBuf.length, 22);
    lfh.writeUInt16LE(nameBuf.length, 26);
    lfh.writeUInt16LE(0, 28);
    localParts.push(lfh, nameBuf, compBuf);

    const cdh = Buffer.alloc(46);
    cdh.writeUInt32LE(0x02014b50, 0);
    cdh.writeUInt16LE((3 << 8) | 20, 4); // Unix made-by + ZIP 2.0
    cdh.writeUInt16LE(20, 6);
    cdh.writeUInt16LE(0x0800, 8);
    cdh.writeUInt16LE(8, 10);
    cdh.writeUInt16LE(dosTime, 12);
    cdh.writeUInt16LE(dosDate, 14);
    cdh.writeUInt32LE(checksum, 16);
    cdh.writeUInt32LE(compBuf.length, 20);
    cdh.writeUInt32LE(rawBuf.length, 24);
    cdh.writeUInt16LE(nameBuf.length, 28);
    cdh.writeUInt16LE(0, 30);
    cdh.writeUInt16LE(0, 32);
    cdh.writeUInt16LE(0, 34);
    cdh.writeUInt16LE(0, 36);
    cdh.writeUInt32LE((unixMode << 16) >>> 0, 38);
    cdh.writeUInt32LE(offset, 42);
    centralParts.push(cdh, nameBuf);

    offset += lfh.length + nameBuf.length + compBuf.length;
  }

  const cdBuf = Buffer.concat(centralParts);
  const eocd = Buffer.alloc(22);
  eocd.writeUInt32LE(0x06054b50, 0);
  eocd.writeUInt16LE(0, 4);
  eocd.writeUInt16LE(0, 6);
  eocd.writeUInt16LE(entries.length, 8);
  eocd.writeUInt16LE(entries.length, 10);
  eocd.writeUInt32LE(cdBuf.length, 12);
  eocd.writeUInt32LE(offset, 16);
  eocd.writeUInt16LE(0, 20);

  return Buffer.concat([...localParts, cdBuf, eocd]);
}

export function packageVsix(opts) {
  if (!opts.skipBuild) {
    execFileSync(process.execPath, [path.join(__dirname, "build.mjs")], {
      cwd: __dirname,
      stdio: "inherit"
    });
  }

  const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "package.json"), "utf8"));
  const nlsPath = path.join(__dirname, "package.nls.json");
  const nls = fs.existsSync(nlsPath) ? JSON.parse(fs.readFileSync(nlsPath, "utf8")) : {};

  const resolveNls = (val) =>
    typeof val === "string" && val.startsWith("%") && val.endsWith("%")
      ? nls[val.slice(1, -1)] ?? val
      : String(val ?? "");

  const publisher = pkg.publisher ?? "dmrun";
  const name = pkg.name ?? "vscode-dmrun";
  const version = pkg.version ?? "0.1.0";
  const displayName = resolveNls(pkg.displayName ?? "DMRun");
  const description = resolveNls(pkg.description ?? "");
  const keywords = Array.isArray(pkg.keywords) ? pkg.keywords.join(",") : "";
  const categories = Array.isArray(pkg.categories) ? pkg.categories.join(",") : "";
  const targetAttr = opts.target !== "universal" ? ` TargetPlatform="${xmlEscape(opts.target)}"` : "";

  const contentTypes = `<?xml version="1.0" encoding="utf-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension=".vsixmanifest" ContentType="text/xml"/>
  <Default Extension=".json" ContentType="application/json"/>
  <Default Extension=".js" ContentType="application/javascript"/>
  <Default Extension=".md" ContentType="text/markdown"/>
  <Default Extension=".svg" ContentType="image/svg+xml"/>
  <Default Extension=".png" ContentType="image/png"/>
  <Default Extension=".exe" ContentType="application/octet-stream"/>
  <Default Extension=".txt" ContentType="text/plain"/>
</Types>
`;

  const assets = [
    '<Asset Type="Microsoft.VisualStudio.Code.Manifest" Path="extension/package.json" Addressable="true"/>',
    '<Asset Type="Microsoft.VisualStudio.Services.Content.Details" Path="extension/README.md" Addressable="true"/>'
  ];
  if (fs.existsSync(path.join(__dirname, "CHANGELOG.md"))) {
    assets.push(
      '<Asset Type="Microsoft.VisualStudio.Services.Content.Changelog" Path="extension/CHANGELOG.md" Addressable="true"/>'
    );
  }
  if (fs.existsSync(path.join(__dirname, "LICENSE"))) {
    assets.push(
      '<Asset Type="Microsoft.VisualStudio.Services.Content.License" Path="extension/LICENSE" Addressable="true"/>'
    );
  }
  if (pkg.icon && fs.existsSync(path.join(__dirname, pkg.icon))) {
    assets.push(
      `<Asset Type="Microsoft.VisualStudio.Services.Icons.Default" Path="extension/${xmlEscape(pkg.icon)}" Addressable="true"/>`
    );
  }

  const manifest = `<?xml version="1.0" encoding="utf-8"?>
<PackageManifest Version="2.0.0" xmlns="http://schemas.microsoft.com/developer/vsx-schema/2011" xmlns:d="http://schemas.microsoft.com/developer/vsx-schema-design/2011">
  <Metadata>
    <Identity Language="en-US" Id="${xmlEscape(name)}" Version="${xmlEscape(version)}" Publisher="${xmlEscape(publisher)}"${targetAttr}/>
    <DisplayName>${xmlEscape(displayName)}</DisplayName>
    <Description xml:space="preserve">${xmlEscape(description)}</Description>
    <Tags>${xmlEscape(keywords)}</Tags>
    <Categories>${xmlEscape(categories)}</Categories>
    <GalleryFlags>Public</GalleryFlags>
    <Properties>
      <Property Id="Microsoft.VisualStudio.Code.Engine" Value="${xmlEscape(pkg.engines?.vscode ?? "^1.85.0")}"/>
      <Property Id="Microsoft.VisualStudio.Code.ExtensionDependencies" Value=""/>
      <Property Id="Microsoft.VisualStudio.Code.ExtensionPack" Value=""/>
      <Property Id="Microsoft.VisualStudio.Code.ExtensionKind" Value="workspace"/>
    </Properties>
  </Metadata>
  <Installation>
    <InstallationTarget Id="Microsoft.VisualStudio.Code"/>
  </Installation>
  <Dependencies/>
  <Assets>
    ${assets.join("\n    ")}
  </Assets>
</PackageManifest>
`;

  const entries = [
    { name: "[Content_Types].xml", data: contentTypes, executable: false },
    { name: "extension.vsixmanifest", data: manifest, executable: false }
  ];

  const nlsFiles = fs
    .readdirSync(__dirname)
    .filter((f) => /^package\.nls(\.[a-z0-9-]+)?\.json$/i.test(f))
    .sort();

  const staticFiles = [
    "package.json",
    ...nlsFiles,
    "language-configuration.json",
    "README.md",
    "CHANGELOG.md",
    "LICENSE",
    "dist/extension.js",
    "syntaxes/dm.tmLanguage.json",
    "media/dmrun-activity.svg",
    "media/dmrun-icon.png"
  ];

  for (const rel of staticFiles) {
    const full = path.join(__dirname, rel);
    if (fs.existsSync(full) && fs.statSync(full).isFile()) {
      entries.push({
        name: `extension/${rel}`,
        data: fs.readFileSync(full),
        executable: false
      });
    }
  }

  // Optionally bundle prebuilt dmrun-lsp / dmrun-dap / dmrun binaries (+ optional client/ & web/) inside extension/bin/.
  const binSearchDir = opts.binDir ? path.resolve(opts.binDir) : path.join(__dirname, "bin");
  if (fs.existsSync(binSearchDir) && fs.statSync(binSearchDir).isDirectory()) {
    const isWinTarget = opts.target.startsWith("win32");
    const wantNames = isWinTarget
      ? ["dmrun-lsp.exe", "dmrun-dap.exe", "dmrun.exe"]
      : ["dmrun-lsp", "dmrun-dap", "dmrun"];
    for (const binName of wantNames) {
      const full = path.join(binSearchDir, binName);
      if (fs.existsSync(full) && fs.statSync(full).isFile()) {
        entries.push({
          name: `extension/bin/${binName}`,
          data: fs.readFileSync(full),
          executable: !isWinTarget
        });
      }
    }
    const pushDir = (srcDir, zipPrefix) => {
      if (!fs.existsSync(srcDir) || !fs.statSync(srcDir).isDirectory()) {
        return;
      }
      const walk = (curDir, relPrefix) => {
        for (const entry of fs.readdirSync(curDir, { withFileTypes: true })) {
          const full = path.join(curDir, entry.name);
          const rel = relPrefix ? `${relPrefix}/${entry.name}` : entry.name;
          if (entry.isDirectory()) {
            walk(full, rel);
          } else if (entry.isFile() && !entry.name.endsWith(".map")) {
            entries.push({
              name: `${zipPrefix}/${rel}`,
              data: fs.readFileSync(full),
              executable: false
            });
          }
        }
      };
      walk(srcDir, "");
    };
    pushDir(path.join(binSearchDir, "client"), "extension/bin/client");
    pushDir(path.join(binSearchDir, "web"), "extension/bin/web");
  }

  const suffix = opts.target === "universal" ? "" : `-${opts.target}`;
  const outPath = opts.out
    ? path.resolve(opts.out)
    : path.join(__dirname, "dist", `${publisher}.${name}-${version}${suffix}.vsix`);

  fs.mkdirSync(path.dirname(outPath), { recursive: true });
  const zipBuf = buildZip(entries);
  fs.writeFileSync(outPath, zipBuf);
  console.log(
    `Packaged ${outPath} (${(zipBuf.length / 1024).toFixed(1)} KiB, target=${opts.target}, files=${entries.length})`
  );
  return outPath;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  packageVsix(parseArgs(process.argv.slice(2)));
}
