# Changelog

All notable changes to the DMRun VS Code extension will be documented in this file.

## [0.2.4] - 2026-12-30

### Changed
- **New Graphite Accent World Stack Brand Identity**: replaced the legacy D+Play icon across VS Code Marketplace, Open VSX, Activity Bar monochrome icon (`media/dmrun-activity.svg`), DMRun Studio, Web/Desktop Clients, and the AI Agent plugin (`tools/dmrun-agent-plugin/assets/logo.svg`) with the deterministic isometric World Stack mark (`#181818` graphite tile, 16u `#3a3d42` rim, silver-grey world layers, `#5c94ff` active tile).
- **Harmonized Flat UI Accents**: unified dark/light focus and link fallback colors (`#8fb4ff` / `#2459bd`) across DMM webview panels, Studio, and bundled Web Client assets.

## [0.2.3] - 2026-12-30

### Added
- **Automatic DM Code Formatting (`textDocument/formatting` & `rangeFormatting`)**: conservative SS13-safe formatter normalizing tab/space indentation, operator/comma spacing, trailing whitespace, and excessive blank lines while preserving `{"..."}`, `@{"..."}`, `@(TERM)...TERM`, `#define ... {" ... "}`, nested `/* */` comments, and `// dmrun-fmt: off`/`on` guards.
- **Quick-Fix & Refactor Code Actions (`textDocument/codeAction`)**: one-click `. = ..()` / `..()` insertion (`missing-parent-call`), safe block-aware `spawn(0)` & `INVOKE_ASYNC(...)` fixes (`should-not-sleep`), DMI Levenshtein `icon_state` suggestions (`unknown-icon-state`), `undefined-{var,method,proc,ident,type}` typo fixes, and collision-safe `Extract to local var` (`refactor.extract`).
- **Instant (<1ms) Live Syntax Diagnostics on Large SS13 Repos**: single-file overlay syntax checks (`dmrun-syntax`) run immediately on `didChange` for 10k+ file codebases with zero macro false positives, while `didSave` and dirty `didClose` reindex asynchronously in the background without stalling editor requests.
- **Standard LSP Call Hierarchy + Interactive Visual Call & Signal Graph**: `prepareCallHierarchy`, `incomingCalls`, `outgoingCalls`, and `DMRun: Show Call & Signal Graph` (interactive SVG DAG Webview) covering direct calls, `..()` overrides, `PROC_REF`/`TYPE_PROC_REF`, DCS `COMSIG_*` signals, and `AddComponent`/`AddElement` edges; also exposed to AI agents via MCP `dm_signal_graph(action: "call_graph")`.
- **Native VS Code Unit Test Explorer**: automatic discovery of `/datum/unit_test/*` suites (including fast `#ifdef UNIT_TESTS` file fallback), hierarchical module grouping, gutter Run (`dmrun run -D UNIT_TESTS`) & Debug (`dmrun-dap`) profiles, clickable `file:line` failure diagnostics, and filtered/paginated MCP `dm_workspace_info(include_unit_tests: true)`.
- **Bidirectional DMM Map ↔ Code Editing**: canonical `Find in .dmm` CodeLens on map-placeable atom types, workspace-wide `DMRun: Find Type Placements in .dmm Maps` (and MCP `dm_dmm_inspect(action: "placements", group_by_map?)`) jumping directly to `(x, y, z)` with an animated focus reticle, plus inline lossless tile editing (`dmrun/dmm/region` & `dmrun/dmm/save` with SHA-256 lock and one-click Hot Reload).
- **CLI Version Support**: added `-V` / `--version` across `dmrun-lsp`, `dmrun-dap`, `@dmrun/mcp`, and `dmrun` (with strict unknown-flag rejection).

### Fixed
- **Round 3 Large-Repo Performance & Accuracy**: eliminated remaining DMI false positives on full SS13 codebases (`0` FPs), memoized `SemanticPrecompute` & DMI diagnostics (warm single-file `dm_diagnostics` ~25x faster), fixed `signatureHelp` on completed calls, `var`-vs-`proc` hover/definition precedence, `var/<type>/<name>` type-leaf rename, TGUI `Cargo`/`PreferencesMenu` resolution, GAGS `worn_icon_state`, modular same-type `..()` parent resolution (0 self-loops), and canonical `CodeLens` placement.

## [0.2.2] - 2026-12-30

### Added
- **Static Proc-Body & DreamChecker Engine (`dmrun-check`)**: static checks for undefined procs/typed methods/vars/identifiers/PROC_REFs, argument count validation, interprocedural `SHOULD_NOT_SLEEP` / `SIGNAL_HANDLER` checking (with `set waitfor = FALSE` & `spawn()` exemptions), intermediate `SHOULD_CALL_PARENT(FALSE)` override support, and `SHOULD_NOT_OVERRIDE` enforcement.
- **Real Synchronous VM Debugger (`dmrun-dap` + `DMRUN_DAP_ADDR`)**: true VM pause/resume, exact line & single-line loop breakpoints, macro-expanded conditional breakpoints & logpoints, condition-first hit-count evaluation, `/type/proc/name` function breakpoint validation, real `next`/`in`/`out` stepping, multi-frame call stacks, recursively expandable objects/lists/alists/live globals, and live `evaluate` expression write-back.
- **SS13 Architecture Graph (`dm_signal_graph`)**: DCS signal emitter/listener/unregistration analysis, Component/Element attachment & kwarg validation (with multi-line calls & `file_prefix` filtering), and bidirectional DM <-> TGUI `.tsx`/`.jsx` mapping (including directory-based `interfaces/<Name>/` modules and `if(action == ...)` handlers).

### Fixed
- **1,000x Faster Large-Repo LSP Editing**: eliminated synchronous full-workspace reindexing on `didChange` for large repos (`>200` files) — keystroke-to-completion latency on 11,800-file SS13 codebases dropped from ~4.1s to <5ms; upgraded `textDocument/completion` to `CompletionList { isIncomplete, items }` ranked by inheritance distance, improved `signatureHelp` (overlay locals, `AddComponent`/`AddElement`, receiver precision), and made `workspace/symbol` deterministically ranked.
- **Production SS13 Diagnostics & Refactor Safety**: reduced DMI `icon_state` false positives on full SS13 codebases by ~77% (`body_marking` prefixes, HUD alerts, `::icon`, smoothed `MAP_SWITCH`); fixed trailing multi-line proc end-lines in rename/references, guarded `list(k=v)` & `fn(k=v)` keys and DM keywords, handled unary `::global()` calls, and errored loudly on missing `symbol` hints.
- **Atelier Map Linter & GAGS Accuracy**: fixed `/atom` inheritance subtypes & `proc_overrides` across `/obj`/`/mob`/`/turf`/`/area`; excluded per-tile `initial_gas_mix = "TEMP=2.7"` from `hull_breach`; computed pre-truncation `total_issues`/`summary`/`counts_by_code`; validated explicit `dme` and out-of-range `z`; raised GAGS scan limits to discover all configs, added `greyscale_config_worn` slot fallback & nested color matrices, and excluded `data/dmrun-rsc/` cache icons.

## [0.2.1] - 2026-12-30

### Added
- **Production SS13 Map Linter Accuracy (`dm_dmm_lint`)**: excludes airless/exterior turfs, `holosign`/`holobarrier` atmos barriers, `.dme` `requires_power = 0` areas, and multi-Z areas powered on another Z-level; adds `codes`, `exclude_codes`, `severity` filters plus `dme_used` and `counts_by_code` summary.
- **Same-File Duplicate Proc Warning**: `dmrun-lsp` diagnostics now flag duplicate definitions of the same proc within the same `.dm` file (catching merge/copy-paste mistakes while preserving cross-file modular overrides).
- **Zero-Friction Agent UX**: `dm_live_world` auto-coerces JSON values to DM literals for `vv_set`/`vv_spawn` and waits synchronously on `step`; `dm_debug_session` resolves workspace-relative breakpoint paths; position tools support `symbol` lookup and auto-snap past whitespace and leading `/`; `dm_dmm_inspect` auto-upscales small minimaps and supports `unique_only: true` search.

### Fixed
- **DM String Interpolation References & Rename**: `dm_references`, `dm_rename`, and LSP Find References/Rename now traverse `[expr]` string interpolations (e.g. `"[base_state]_open"`), and hover skips false-positive `icon_state` warnings on interpolated strings.
- **Subtree-Scoped Implementations & Clean Hover**: `textDocument/implementation` and `dm_inspect_position` now scope proc overrides to the target type's subtree instead of walking up to `/atom`; stripped inline base64 data-URIs from MCP hover text; fixed `dm_engine_source` multi-line `fn` snippet truncation and `parse_*` helper redirection.

## [0.2.0] - 2026-12-30

### Added
- **Live Game-Engine MCP Bridge (`dm_live_world`)**: inspect live world status/clients/areas, pause/resume/step ticks, inspect and mutate live View-Variables (`vv_tile`, `vv_obj`, `vv_set`, `vv_spawn`, `vv_delete`), live tile patch/capture, save/restore checkpoints, capture real CPU profiles (`profile_start`/`profile_status`/`profile_stop`), and inspect lag-spike flight recorder incidents.
- **Multimodal Visual PNG Feedback**: `dm_dmm_inspect(action: "summary")` attaches a color-coded minimap PNG as a native MCP image block (stripping raw base64 bloat from text JSON); `dm_dmi_inspect(action: "render")` and `dm_gags_inspect(action: "render")` render crisp nearest-neighbor pixel-art PNG previews.
- **Semantic Refactoring & Subtree Analysis**: added `dm_rename` (safe dry-run / atomic cross-workspace apply), `dm_type_info` `filter` & subtree `proc_overrides`, `dm_symbol_search` `type_prefix`, MCP tool annotations (`readOnlyHint`, etc.), and 4 built-in MCP workflow prompts.
- **Zero-Config Agent Plugin & `--lsp` Launcher**: `tools/dmrun-agent-plugin` now launches via `npx -y @dmrun/mcp`, and `@dmrun/mcp` supports `--lsp` forwarding.

### Fixed
- **DM LSP References & Rename on `var/` Declarations**: fixed `resolve_symbol_at` failing on `var/<name>` and `var/<type>/<name>` member declarations after `var/` stripping.
- **Zero Stale MCP Reads**: automatic file-mtime/size invalidation refreshes the DM workspace index whenever tracked `.dm`/`.dme` files change on disk; all definition/implementation/reference locations now return consistent 1-based `file:line` coordinates with source line previews.

## [0.1.1] - 2026-12-29

### Added
- **Unified AI Agent MCP Server (`dmrun-lsp --mcp` & `npx -y @dmrun/mcp`)**: 16 built-in MCP tools covering DM semantic navigation, compile & DMI `icon_state` diagnostics, DMRun Rust engine source peek, lossless DMM/DMI/GAGS Atelier tools, headless world runner, live hot-reload, `.dmreplay`/`.dmsnap` inspection, and managed `dmrun-dap` live debugging.

### Fixed
- **DM Syntax & Semantic Highlighting**: fixed `#warn`/`#error`/`#if defined(...)` preprocessor highlighting, bare proc/macro call highlighting, `contributes.semanticTokenScopes` theme bindings, and automatic semantic-token / CodeLens refresh on workspace re-index.
- **In-Game Docked Settings Backdrop**: removed the full-screen dim scrim when docking Settings in-game so Web & Desktop viewports stay full-brightness and crisp while adjusting display options.

## [0.1.0] - 2026-12-29

### Added
- **Full DreamMaker (DM) LSP (`dmrun-lsp`)**: real-time diagnostics, DMI `icon_state` validation, definition/type-definition/implementation/references navigation, signature help, workspace rename, semantic syntax highlighting, CodeLens, document links, inline DMI sprite hover previews, and DMRun Rust engine source peek.
- **Full Icon-Rendered DMM World Map Viewer (`*.dmm`)**: interactive pan/zoom canvas rendering full `.dmi` sprites (plane/layer sorting, BYOND directions, color tinting, alpha, pixel offsets, GAGS coloring), layer toggles (Areas, Turfs, Objs, Mobs, Helpers, Grid), collapsible minimap navigator, prefab sprite thumbnails, search pins, jump-to-DM definition, and one-click Edit DMI.
- **Lossless DMI Pixel & Sprite Studio (`*.dmi`)**: custom editor backed by `dmrun-atelier` pure-Rust BYOND DMI codec with drawing tools, multi-dir/multi-frame animation preview, PNG import/export, and Save & Hot Reload.
- **DM Object Tree & Assets Sidebar**: browse full type inheritance hierarchy, vars/procs/verbs/macros, and workspace `.dmi`/`.dmm` assets.
- **Integrated Debugger (`dmrun-dap`)**: launch configs, conditional & hit-count breakpoints, logpoints, stack inspection, and live expression evaluation.
- **Cross-Platform Packaging & Toolchain Management**: Windows (`x64`/`arm64`), macOS (`x64`/`arm64`), and Linux (`x64`/`arm64`) binary bundling, platform-specific VSIX builds, OS-aware terminal quoting, and GitHub Releases toolchain downloader.
- **8-Language Localization**: full manifest, UI, DMI Studio, DMM Map Viewer, and LSP hover localization for English, Simplified Chinese (`zh-cn`), Traditional Chinese (`zh-tw`), Japanese (`ja`), Korean (`ko`), Russian (`ru`), Spanish (`es`), and Brazilian Portuguese (`pt-br`).
