---
name: dm-code-and-debug
description: Analyze, edit, refactor, and live-debug DreamMaker (.dm/.dme) codebases using DMRun's MCP semantic engine, Rust engine source peek, and interactive DAP debugger. Use whenever reading DM inheritance hierarchies, checking compile or icon_state diagnostics, finding symbol references, or debugging DM runtime errors.
---

# DreamMaker Code Analysis & Live Debugging

## 1. Orient & Navigate SS13 / DM Codebases (Fast, Zero Guesswork)
All semantic tools automatically re-index when tracked `.dm`/`.dme` files change on disk, persist active preprocessor `defines` across follow-up calls for the same `.dme` (e.g., after passing `defines: ["DMRUN", "CBT", "UNIT_TESTS"]`), and return normalized 1-based `file:line` locations with source previews.
1. Call `dm_workspace_info(defines?, include_unit_tests?, unit_test_filter?, unit_test_limit?)` to discover the active `.dme`, active preprocessor defines (including auto-detected SS13 `-D CBT` and `DMRUN_CAP_MOVEMENT_TRACE`), parse stats, and filtered `/datum/unit_test/*` suites.
2. Use `dm_type_info(type_path, include_inherited, filter?, file_prefix?, proc_overrides?)` to inspect any `/datum`, `/atom`, `/obj`, `/mob`, `/turf`, or `/area` hierarchy — canonical `location`, parents, subtypes, vars with defaults & `declared_at`, procs/verbs with signatures & locations, resolved DMI icon/icon_state, and all descendant overrides via `proc_overrides`.
3. Use `dm_symbol_search(query, kind, type_prefix?, file_prefix?, limit?)` to locate types, procs, vars, or `#define` macros (including `#undef`-scoped macros), ranked exact -> prefix -> word-boundary -> substring with `total` and `truncated`.
4. Use `dm_inspect_position(file, line, column)` (1-based) to get hover docs (with macro call-site expansion previews), 1-based definitions/implementations (supports `..()` parent proc, `TYPE_PROC_REF`/`PROC_REF`/`GLOBAL_PROC_REF`, `AddComponent`/`AddElement` named args -> `Initialize`/`Attach`, and dotted macros like `who.AddComponent(...)`), and DMRun engine source peek (including `rustg_*` macros) in one call.
5. Use `dm_signal_graph(action: "signal" | "type" | "tgui" | "call_graph", ...)` to map SS13 event buses (`SEND_SIGNAL` emitters vs `RegisterSignal`/`connect_loc` listeners vs `UnregisterSignal`), component/element wiring (`AddComponent`/`AddElement` with kwarg validation), bidirectional DM `ui_interact`/`ui_data`/`ui_act` <-> TGUI `.tsx` `act()` contracts, and multi-hop proc/signal/component call graphs (`action: "call_graph"` with `file`+`line` or `type_path`+`proc_name`, `depth: 1..3`, `limit`, `file_prefix`).
6. Use `dm_references(file, line, column, type_prefix?, file_prefix?, calls_only?)` and `dm_rename(file, line, column, new_name, dry_run: true|false, type_prefix?, file_prefix?)` for type-scoped, string/comment-safe semantic refactoring.

## 2. Check Built-in & Engine Behavior
- When a question involves a DM built-in proc or special form (`animate`, `view`, `call`, `call_ext`, `arglist`, `locate`, `json_encode`, ...), type method (`/icon/Blend`, `/matrix/Turn`, `/regex/Find`, `/world/Export`, ...), built-in type (`/alist`, `/atom`, `/mutable_appearance`), built-in var (`overlays`, `vis_contents`, `appearance_flags`, `transform`, ...), or `rust_g` function (`iconforge_gags`, `http_request_blocking`, `sql_query_blocking`, ...), call `dm_engine_source(kind, name, owner_type?)` to inspect DMRun's exact Rust implementation.

## 3. Verify Every `.dm` Change
1. After editing `.dm` files, call `dm_diagnostics(include_semantic_checks: true, include_dmi_validation: true)` to run:
   - Parse & preprocessor checks (`dmrun-lang`)
   - Static proc-body & SpacemanDMM DreamChecker checks (`dmrun-check`: undefined procs/methods/vars/identifiers/PROC_REFs, arg counts, `SIGNAL_HANDLER`/`SHOULD_NOT_SLEEP`, `SHOULD_CALL_PARENT`, `SHOULD_NOT_OVERRIDE`/`final/`)
   - DMI `icon_state` cross-checks (`dmrun-dmi`, automatically GAGS/smoothing-aware)
2. For behavioral verification, run `dm_run_headless(ticks: 20)` (defaults to strict `lenient: false`) to confirm clean compilation, zero runtime errors (`clean_boot: true`), and deduplicated `runtime_errors` diagnostics.

## 4. Live VM Debugging with DAP (`dm_debug_session`)
1. Call `dm_debug_session(action: "start", breakpoints: [{ file, lines: [12, { line: 34, condition?, hitCondition?, logMessage? }] }], function_breakpoints?, stop_on_entry?, headless: true)`. The DMRun VM pauses synchronously on real line/function/conditional breakpoints.
2. Inspect returned `events` for `stopped`, or step synchronously with `action: "step"` (`mode: "next" | "in" | "out"`), `action: "continue"`, or `action: "pause"`.
3. Call `dm_debug_session(action: "stack_trace")` for the real multi-frame call stack, then `dm_debug_session(action: "variables", frame_id)` (and pass `variables_reference` to recursively expand `src`, objects, lists, and live `World Globals`).
4. Call `dm_debug_session(action: "evaluate", expression: "...", frame_id?)` to evaluate live DM expressions (including project `#define` macros!) directly inside the paused frame.
5. Always finish with `dm_debug_session(action: "stop")` to release the child world process cleanly.
