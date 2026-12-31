# DMRun Agent Plugin

All-in-one AI coding agent plugin for **DreamMaker / SS13** projects powered by DMRun's unified Rust toolchain (`dmrun-lsp`, `dmrun-dap`, `dmrun-atelier`, and `dmrun`).

## Included Capabilities

- **Zero-Config Unified MCP Server (`npx -y @dmrun/mcp@latest`)** — 19 annotated tools + 4 built-in prompts with automatic file-change re-indexing, persistent preprocessor `defines`, consistent 1-based `file:line` locations with previews, and native multimodal PNG image blocks:
  - DM semantic intelligence & refactoring (`dm_workspace_info` with filtered unit-test discovery, `dm_diagnostics` with static proc-body/DreamChecker checks + GAGS-aware DMI validation, `dm_type_info` with canonical `location`, `filter` & `proc_overrides`, `dm_symbol_search` with exact-first ranking, `dm_inspect_position` with `..()`/`TYPE_PROC_REF`/`AddComponent` kwargs/macro expansion, `dm_signal_graph` for SS13 signals/components/TGUI `.tsx` contracts/`call_graph`, type-scoped `dm_references` & `dm_rename`)
  - DMRun Rust engine source peek (`dm_engine_source` covering built-ins, special forms, `/icon`/`/matrix`/`/regex`/`/alist`, and `rust_g`)
  - Lossless visual DMM / DMI / GAGS Atelier tools (`dm_dmm_lint`, `dm_dmm_inspect` with minimap PNG & workspace-wide `placements`, `dm_dmm_patch`, `dm_dmi_inspect` with `action="render"` PNG, `dm_gags_inspect` with `type_path`, `"reference"` layers & `action="render"` PNG)
  - Live game-engine runtime bridge & debugging (`dm_live_world` for live View-Variables/spawn/pause/step/snapshots/CPU profiler/lag incidents, strict `dm_run_headless`, `dm_hot_reload`, `dm_inspect_artifact`, real synchronous VM `dm_debug_session`)
- **Native LSP Config (`.lsp.json`)** for Claude Code and LSP-capable agents
- **3 Progressive Skills (`skills/`)**: `dm-code-and-debug`, `dm-maps-and-sprites`, `dmrun-runtime-ops`
- **Guardrail Rules (`rules/AGENTS.md`)** and read-only **`dm-reviewer`** subagent

## Installation

### Antigravity (Recommended: One-Line Auto-Updating Install)
Install directly via `npx` (no Git clone required; skills, rules, logo, and cached `dmrun-lsp` auto-update whenever a new `@dmrun/mcp` version is published):
```sh
npx -y @dmrun/mcp@latest install-plugin
```
Or install from a local clone:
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
Point your editor's MCP config at `@dmrun/mcp@latest` (auto-downloads and refreshes prebuilt `dmrun-lsp` if not installed locally):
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
