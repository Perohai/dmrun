# `@dmrun/mcp`

Zero-config Model Context Protocol (MCP) launcher for **DMRun** — gives AI coding agents (Antigravity, Claude Code, Cursor, Windsurf, Codex, OpenCode) full DreamMaker / SS13 superpowers over stdio without installing Rust.

## What It Exposes (`dmrun-lsp --mcp`)

- **DM Semantic Intelligence & Diagnostics**: `dm_workspace_info`, `dm_diagnostics` (including DMI `icon_state` checks & automatic SS13 `-D CBT`), `dm_type_info`, `dm_symbol_search`, `dm_inspect_position`, `dm_references`
- **DMRun Engine Source Peek**: `dm_engine_source` (live Rust implementation lookup for DM built-ins & `rust_g`)
- **Lossless DMM / DMI / GAGS Atelier Tools**: `dm_dmm_lint` (SS13 engineering linter), `dm_dmm_inspect`, `dm_dmm_patch` (atomic lossless map edits), `dm_dmi_inspect`, `dm_gags_inspect`
- **Runtime Verification & Live Debugging**: `dm_run_headless`, `dm_hot_reload`, `dm_inspect_artifact`, `dm_debug_session` (interactive `dmrun-dap` breakpoints, stack traces, variable inspection, and live DM expression evaluation)

## Quick Config (Cursor / Windsurf / Codex / OpenCode / Antigravity)

```json
{
  "mcpServers": {
    "dmrun": {
      "command": "npx",
      "args": ["-y", "@dmrun/mcp"]
    }
  }
}
```

Or if `dmrun-lsp` is already installed on your `PATH` (or via the DMRun VS Code extension):

```json
{
  "mcpServers": {
    "dmrun": {
      "command": "dmrun-lsp",
      "args": ["--mcp"]
    }
  }
}
```
