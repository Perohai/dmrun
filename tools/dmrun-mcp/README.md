# `@dmrun/mcp`

Zero-config Model Context Protocol (MCP) launcher for **DMRun** — gives AI coding agents (Antigravity, Claude Code, Cursor, Windsurf, Codex, OpenCode) full DreamMaker / SS13 superpowers over stdio without installing Rust.

## What It Exposes (`dmrun-lsp --mcp`)

18 annotated MCP tools + 4 built-in MCP prompts, with automatic file-change re-indexing, normalized 1-based locations with source previews, and native multimodal PNG image previews:

- **DM Semantic Intelligence & Refactoring**: `dm_workspace_info`, `dm_diagnostics` (compile + DMI `icon_state` checks & auto `-D CBT`), `dm_type_info` (supports `filter` & subtree `proc_overrides`), `dm_symbol_search` (supports `type_prefix`), `dm_inspect_position`, `dm_references`, `dm_rename` (safe dry-run / atomic apply)
- **DMRun Engine Source Peek**: `dm_engine_source` (live Rust implementation lookup for DM built-ins & `rust_g`)
- **Lossless Visual DMM / DMI / GAGS Atelier Tools**: `dm_dmm_lint` (SS13 engineering linter), `dm_dmm_inspect` (attaches color-coded minimap PNG), `dm_dmm_patch` (atomic lossless map edits), `dm_dmi_inspect` (`action="render"` crisp pixel-art PNG), `dm_gags_inspect` (`action="render"` composited PNG + layer trace)
- **Live Game-Engine Bridge & Debugging**: `dm_live_world` (live View-Variables `vv_tile`/`vv_obj`/`vv_set`/`vv_spawn`/`vv_delete`, `pause`/`resume`/`step`, checkpoints, CPU profiler, lag-spike flight recorder), `dm_run_headless`, `dm_hot_reload`, `dm_inspect_artifact`, `dm_debug_session` (interactive `dmrun-dap` breakpoints, stack traces, variables, live eval)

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
