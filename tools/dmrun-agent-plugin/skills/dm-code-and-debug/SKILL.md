---
name: dm-code-and-debug
description: Analyze, edit, refactor, and live-debug DreamMaker (.dm/.dme) codebases using DMRun's MCP semantic engine, Rust engine source peek, and interactive DAP debugger. Use whenever reading DM inheritance hierarchies, checking compile or icon_state diagnostics, finding symbol references, or debugging DM runtime errors.
---

# DreamMaker Code Analysis & Live Debugging

## 1. Orient & Refactor in the DM Codebase (Fast, Zero Guesswork)
All semantic tools automatically re-index when tracked `.dm`/`.dme` files change on disk and return consistent 1-based `file:line` locations with source line previews.
1. Call `dm_workspace_info` to discover the active `.dme`, active preprocessor defines (including auto-detected SS13 `-D CBT`), and parse stats.
2. Use `dm_type_info(type_path, include_inherited, filter?, proc_overrides?)` to inspect any `/datum`, `/atom`, `/obj`, `/mob`, `/turf`, or `/area` hierarchy — parents, subtypes, vars with defaults, procs/verbs with signatures & locations, resolved DMI icon/icon_state, and all descendant overrides of a proc via `proc_overrides`.
3. Use `dm_symbol_search(query, kind, type_prefix?)` to locate types, procs, vars, or `#define` macros across the whole environment or inside a specific type subtree.
4. Use `dm_inspect_position(file, line, column)` (1-based) to get hover documentation, 1-based definitions/implementations with previews, and DMRun engine source peek in one call.
5. Use `dm_references(file, line, column)` before changing signatures, and use `dm_rename(file, line, column, new_name, dry_run: true|false)` for safe semantic renames across the workspace.

## 2. Check Built-in & Engine Behavior
- When a question involves a DM built-in proc (`animate`, `view`, `json_encode`, ...), type method (`icon.Blend`, `world.Export`, ...), built-in var (`overlays`, `transform`, ...), or `rust_g` function, call `dm_engine_source(kind, name, owner_type?)` to inspect DMRun's exact Rust implementation.

## 3. Verify Every `.dm` Change
1. After editing `.dm` files, call `dm_diagnostics(include_dmi_validation: true)` and fix all errors and broken `icon_state` references.
2. For behavioral verification, run `dm_run_headless(ticks: 20)` to confirm clean compilation and zero runtime errors during world init and ticks.

## 4. Debug Runtime Bugs with DAP (`dm_debug_session`)
1. Call `dm_debug_session(action: "start", breakpoints: [{ file, lines }] | function_breakpoints: ["proc_name"], headless: true)`.
2. Inspect returned `events` for `stopped` (or call `action: "continue"` / `action: "step"`).
3. Call `dm_debug_session(action: "stack_trace")` and `dm_debug_session(action: "variables", frame_id)` to read real `src`, `usr`, and local variable values.
4. Call `dm_debug_session(action: "evaluate", expression: "...")` to test expressions live against the paused frame or world.
5. Always finish with `dm_debug_session(action: "stop")` to release the child world process cleanly.
