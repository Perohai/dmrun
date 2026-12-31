# `@dmrun/mcp`

Zero-config Model Context Protocol (MCP) launcher for **DMRun** — gives AI coding agents (Antigravity, Claude Code, Cursor, Windsurf, Codex, OpenCode) full DreamMaker / SS13 superpowers over stdio without installing Rust.

## What It Exposes (`dmrun-lsp --mcp`)

19 annotated MCP tools + 4 built-in MCP prompts, with automatic file-change re-indexing, persistent preprocessor `defines`, normalized 1-based locations with source previews, and native multimodal PNG image previews:

- **DM Semantic Intelligence & Refactoring**: `dm_workspace_info`, `dm_diagnostics` (compile + static proc-body/DreamChecker checks + GAGS-aware DMI `icon_state` checks & auto `-D CBT`), `dm_type_info` (supports `canonical_type_location`, `filter`, `file_prefix` & subtree `proc_overrides`), `dm_symbol_search` (exact-first ranking, `type_prefix`, `file_prefix`), `dm_inspect_position` (supports `..()`, `TYPE_PROC_REF`, `AddComponent` kwargs, macro expansion, `rustg_*`), `dm_signal_graph` (SS13 `SEND_SIGNAL`/`RegisterSignal`, `AddComponent`/`AddElement`, and DM <-> TGUI `.tsx` mapping), `dm_references` (type/file-scoped), `dm_rename` (safe dry-run / atomic apply)
- **DMRun Engine Source Peek**: `dm_engine_source` (live Rust implementation lookup for DM built-ins, special forms, `/icon`/`/matrix`/`/regex`/`/alist`, and `rust_g`)
- **Lossless Visual DMM / DMI / GAGS Atelier Tools**: `dm_dmm_lint` (SS13 engineering linter), `dm_dmm_inspect` (attaches color-coded minimap PNG), `dm_dmm_patch` (atomic lossless map edits), `dm_dmi_inspect` (`action="render"` crisp pixel-art PNG), `dm_gags_inspect` (supports `type_path`, `"reference"` layers, `action="render"` composited PNG + layer trace)
- **Live Game-Engine Bridge & Debugging**: `dm_live_world` (live View-Variables `vv_tile`/`vv_obj`/`vv_set`/`vv_spawn`/`vv_delete`, `pause`/`resume`/`step`, checkpoints, CPU profiler, lag-spike flight recorder), `dm_run_headless` (strict default + deduplicated `runtime_errors`), `dm_hot_reload`, `dm_inspect_artifact`, `dm_debug_session` (real synchronous VM line/function/conditional breakpoints, multi-frame stack traces, expandable `variables_reference` locals/objects/globals, and live macro-aware `evaluate`)

## One-Line Antigravity Plugin Install (with Auto-Updates)

Install the full DMRun Antigravity plugin bundle (`plugin.json`, brand icon, 3 progressive skills, guardrail rules, `dm-reviewer` subagent, and MCP config) without cloning the repo:

```sh
npx -y @dmrun/mcp@latest install-plugin
```

Managed installations automatically sync updated skills, rules, icons, and cached `dmrun-lsp` binaries whenever `npx -y @dmrun/mcp@latest` launches a newer version (pass `--no-auto-update` or set `DMRUN_MCP_NO_AUTO_UPDATE=1` to opt out; run `npx -y @dmrun/mcp@latest update-plugin` to force a manual refresh).

## Quick Config (Cursor / Windsurf / Codex / OpenCode / Antigravity)

```json
{
  "mcpServers": {
    "dmrun": {
      "command": "npx",
      "args": ["-y", "@dmrun/mcp@latest"]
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
