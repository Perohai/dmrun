# DMRun Agent Plugin

All-in-one AI coding agent plugin for **DreamMaker / SS13** projects powered by DMRun's unified Rust toolchain (`dmrun-lsp`, `dmrun-dap`, `dmrun-atelier`, and `dmrun`).

## Included Capabilities

- **Zero-Config Unified MCP Server (`npx -y @dmrun/mcp`)** — 18 annotated tools + 4 built-in prompts with automatic file-change re-indexing, consistent 1-based `file:line` locations with previews, and native multimodal PNG image blocks:
  - DM semantic intelligence & refactoring (`dm_workspace_info`, `dm_diagnostics`, `dm_type_info` with `filter` & `proc_overrides`, `dm_symbol_search` with `type_prefix`, `dm_inspect_position`, `dm_references`, `dm_rename`)
  - DMRun Rust engine source peek (`dm_engine_source`)
  - Lossless visual DMM / DMI / GAGS Atelier tools (`dm_dmm_lint`, `dm_dmm_inspect` with minimap PNG, `dm_dmm_patch`, `dm_dmi_inspect` with `action="render"` PNG, `dm_gags_inspect` with `action="render"` PNG)
  - Live game-engine runtime bridge & debugging (`dm_live_world` for live View-Variables/spawn/pause/step/snapshots/CPU profiler/lag incidents, `dm_run_headless`, `dm_hot_reload`, `dm_inspect_artifact`, `dm_debug_session`)
- **Native LSP Config (`.lsp.json`)** for Claude Code and LSP-capable agents
- **3 Progressive Skills (`skills/`)**: `dm-code-and-debug`, `dm-maps-and-sprites`, `dmrun-runtime-ops`
- **Guardrail Rules (`rules/AGENTS.md`)** and read-only **`dm-reviewer`** subagent

## Installation

### Antigravity
Install globally from a local clone or Git repository:
```sh
agy plugin install /path/to/dmrun/tools/dmrun-agent-plugin
```
Or place this directory in `~/.gemini/config/plugins/dmrun/` (global) or `.agents/plugins/dmrun/` inside any DM project repository (zero-install team sharing).

### Claude Code
```text
/plugin marketplace add sernseek/dmrun
/plugin install dmrun@dmrun
```

### Cursor / Windsurf / Codex / OpenCode
Point your editor's MCP config at `@dmrun/mcp` (auto-downloads prebuilt `dmrun-lsp` if not installed locally):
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
Or invoke a local `dmrun-lsp` directly:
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
