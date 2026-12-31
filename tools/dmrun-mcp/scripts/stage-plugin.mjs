#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, "..");
const srcDir = path.resolve(pkgRoot, "..", "dmrun-agent-plugin");
const dstDir = path.join(pkgRoot, "plugin");

const CLEAN_ENTRIES = [
  "plugin.json",
  "README.md",
  "mcp_config.json",
  "assets",
  "agents",
  "rules",
  "skills"
];

if (process.argv.includes("--clean")) {
  fs.rmSync(dstDir, { recursive: true, force: true });
  process.exit(0);
}

if (!fs.existsSync(path.join(srcDir, "plugin.json"))) {
  throw new Error(`Missing source plugin directory: ${srcDir}`);
}

const pkg = JSON.parse(fs.readFileSync(path.join(pkgRoot, "package.json"), "utf8"));
fs.rmSync(dstDir, { recursive: true, force: true });
fs.mkdirSync(dstDir, { recursive: true });

for (const entry of CLEAN_ENTRIES) {
  const from = path.join(srcDir, entry);
  const to = path.join(dstDir, entry);
  if (!fs.existsSync(from)) continue;
  fs.cpSync(from, to, { recursive: true });
}

// Keep staged plugin.json version synchronized with @dmrun/mcp package.json version.
const manifestPath = path.join(dstDir, "plugin.json");
const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
if (pkg.version) {
  manifest.version = pkg.version;
}
fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + "\n", "utf8");
