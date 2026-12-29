#!/usr/bin/env node
/**
 * Cross-platform local installer for DMRun VS Code Extension (Windows / macOS / Linux).
 *
 * Builds dist/extension.js, packages a standard .vsix (optionally bundling local
 * dmrun-lsp / dmrun-dap binaries), and installs into VS Code, Cursor, VSCodium,
 * and/or Windsurf.
 */
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { packageVsix } from "./package-vsix.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkg = JSON.parse(fs.readFileSync(path.join(__dirname, "package.json"), "utf8"));
const PUBLISHER = pkg.publisher ?? "dmrun";
const NAME = pkg.name ?? "vscode-dmrun";
const VERSION = pkg.version ?? "0.1.0";
const EXT_KEY = `${PUBLISHER}.${NAME}`;
const EXT_DIR_NAME = `${EXT_KEY}-${VERSION}`;

function parseArgs(argv) {
  const opts = {
    editor: "auto",
    mode: "vsix",
    binDir: ""
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--editor") {
      opts.editor = argv[++i] ?? "auto";
    } else if (arg === "--vsix") {
      opts.mode = "vsix";
    } else if (arg === "--copy") {
      opts.mode = "copy";
    } else if (arg === "--symlink") {
      opts.mode = "symlink";
    } else if (arg === "--bin-dir") {
      opts.binDir = argv[++i] ?? "";
    } else if (arg === "-h" || arg === "--help") {
      console.log(`Usage: node install-local.mjs [--editor auto|vscode|cursor|vscodium|windsurf|all] [--vsix|--copy|--symlink] [--bin-dir <dir>]

Cross-platform installer for ${EXT_KEY} on Windows, macOS, and Linux.`);
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  return opts;
}

function getEditorSpecs() {
  const home = os.homedir();
  const isWin = process.platform === "win32";
  const isMac = process.platform === "darwin";

  const makeCliList = (base, macApp) => {
    const list = isWin ? [`${base}.cmd`, `${base}.exe`, base] : [base];
    if (isMac && macApp) {
      list.push(macApp);
    }
    return list;
  };

  return {
    vscode: {
      name: "VS Code",
      clis: makeCliList(
        "code",
        "/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code"
      ),
      root: path.join(home, ".vscode"),
      extBase: path.join(home, ".vscode", "extensions")
    },
    cursor: {
      name: "Cursor",
      clis: makeCliList(
        "cursor",
        "/Applications/Cursor.app/Contents/Resources/app/bin/cursor"
      ),
      root: path.join(home, ".cursor"),
      extBase: path.join(home, ".cursor", "extensions")
    },
    vscodium: {
      name: "VSCodium",
      clis: makeCliList(
        "codium",
        "/Applications/VSCodium.app/Contents/Resources/app/bin/codium"
      ),
      root: path.join(home, ".vscode-oss"),
      extBase: path.join(home, ".vscode-oss", "extensions")
    },
    windsurf: {
      name: "Windsurf",
      clis: makeCliList(
        "windsurf",
        "/Applications/Windsurf.app/Contents/Resources/app/bin/windsurf"
      ),
      root: path.join(home, ".windsurf"),
      extBase: path.join(home, ".windsurf", "extensions")
    }
  };
}

function findAvailableCli(clis) {
  for (const cli of clis) {
    if (path.isAbsolute(cli)) {
      if (fs.existsSync(cli)) {
        return cli;
      }
      continue;
    }
    const check = spawnSync(cli, ["--version"], {
      stdio: "ignore",
      shell: process.platform === "win32"
    });
    if (check.status === 0) {
      return cli;
    }
  }
  return null;
}

function registerInExtensionsJson(extBase, dest) {
  const regPath = path.join(extBase, "extensions.json");
  let entries = [];
  if (fs.existsSync(regPath)) {
    try {
      const parsed = JSON.parse(fs.readFileSync(regPath, "utf8"));
      if (Array.isArray(parsed)) {
        entries = parsed;
      }
    } catch {
      entries = [];
    }
  }

  entries = entries.filter((e) => e?.identifier?.id !== EXT_KEY);
  entries.push({
    identifier: { id: EXT_KEY },
    version: VERSION,
    location: {
      $mid: 1,
      path: dest,
      scheme: "file"
    },
    relativeLocation: EXT_DIR_NAME,
    metadata: {
      installedTimestamp: Date.now(),
      pinned: false,
      source: "vsix"
    }
  });
  fs.writeFileSync(regPath, JSON.stringify(entries), "utf8");
  console.log(`Registered ${EXT_KEY} in ${regPath}`);
}

function installDirect(spec, mode) {
  const dest = path.join(spec.extBase, EXT_DIR_NAME);
  fs.mkdirSync(spec.extBase, { recursive: true });
  fs.rmSync(dest, { recursive: true, force: true });

  if (mode === "symlink") {
    fs.symlinkSync(__dirname, dest, process.platform === "win32" ? "junction" : "dir");
    console.log(`Linked ${dest} -> ${__dirname}`);
  } else {
    fs.mkdirSync(path.join(dest, "dist"), { recursive: true });
    fs.mkdirSync(path.join(dest, "syntaxes"), { recursive: true });
    fs.mkdirSync(path.join(dest, "media"), { recursive: true });
    const nlsFiles = fs
      .readdirSync(__dirname)
      .filter((f) => /^package\.nls(\.[a-z0-9-]+)?\.json$/i.test(f));
    for (const rel of [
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
    ]) {
      const src = path.join(__dirname, rel);
      if (fs.existsSync(src)) {
        fs.copyFileSync(src, path.join(dest, rel));
      }
    }
    console.log(`Copied extension files to ${dest}`);
  }
  registerInExtensionsJson(spec.extBase, dest);
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  const specs = getEditorSpecs();

  let vsixPath = "";
  if (opts.mode === "vsix") {
    vsixPath = packageVsix({
      target: "universal",
      binDir: opts.binDir,
      out: "",
      skipBuild: false
    });
  } else {
    execFileSync(process.execPath, [path.join(__dirname, "build.mjs")], {
      cwd: __dirname,
      stdio: "inherit"
    });
  }

  let selectedKeys = [];
  if (opts.editor === "all") {
    selectedKeys = Object.keys(specs);
  } else if (opts.editor === "auto") {
    selectedKeys = Object.keys(specs).filter((k) => fs.existsSync(specs[k].root));
    if (selectedKeys.length === 0) {
      selectedKeys = ["vscode"];
    }
  } else if (opts.editor in specs) {
    selectedKeys = [opts.editor];
  } else {
    throw new Error(`Unsupported --editor value: ${opts.editor}`);
  }

  for (const key of selectedKeys) {
    const spec = specs[key];
    const dest = path.join(spec.extBase, EXT_DIR_NAME);
    const cli = opts.mode === "vsix" ? findAvailableCli(spec.clis) : null;
    if (cli && vsixPath) {
      try {
        if (fs.lstatSync(dest).isSymbolicLink()) {
          fs.unlinkSync(dest);
        }
      } catch {
        // not present
      }
      console.log(`Installing into ${spec.name} via '${cli} --install-extension'...`);
      execFileSync(cli, ["--install-extension", vsixPath, "--force"], {
        stdio: "inherit",
        shell: process.platform === "win32"
      });
    } else {
      installDirect(spec, opts.mode);
    }
  }

  console.log("Done! Reload your IDE window (Developer: Reload Window) to activate DMRun.");
}

main();
