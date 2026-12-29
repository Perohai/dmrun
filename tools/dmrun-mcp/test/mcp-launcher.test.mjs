import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { exeName, getPlatformTarget, resolveLocalBinary } from "../bin/dmrun-mcp.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const binScript = path.resolve(__dirname, "..", "bin", "dmrun-mcp.mjs");
const repoRoot = path.resolve(__dirname, "..", "..", "..");

test("platform target and executable helpers map OS/arch accurately", () => {
  assert.equal(getPlatformTarget("linux", "x64"), "linux-x64");
  assert.equal(getPlatformTarget("darwin", "arm64"), "darwin-arm64");
  assert.equal(getPlatformTarget("win32", "x64"), "win32-x64");
  assert.equal(exeName("dmrun-lsp", "win32"), "dmrun-lsp.exe");
  assert.equal(exeName("dmrun-lsp", "linux"), "dmrun-lsp");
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

test("dmrun-mcp launcher completes live MCP initialize + tools/list stdio handshake", async () => {
  const child = spawn(process.execPath, [binScript, "--workspace", path.join(repoRoot, "examples", "hello")], {
    cwd: repoRoot,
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
