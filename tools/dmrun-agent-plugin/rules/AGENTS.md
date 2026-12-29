# DMRun & DreamMaker Development Guidelines

When working in a DreamMaker (`.dme` / `.dm` / `.dmm` / `.dmi`) project with the DMRun plugin active:

1. **Use semantic DM tools before blind grepping**: Call `dm_workspace_info`, `dm_type_info` (supports `filter` and subtree `proc_overrides`), `dm_symbol_search` (supports `type_prefix`), `dm_inspect_position`, `dm_references`, and `dm_rename` instead of scanning thousands of `.dm` files with text search. All semantic tools auto-refresh on file edits and return 1-based `file:line` locations with previews.
2. **Verify edits with `dm_diagnostics`**: Compile diagnostics and DMI `icon_state` cross-checks catch syntax, macro, and sprite typos immediately.
3. **Never hand-edit raw `.dmm` map dictionaries or binary `.dmi` files**: Use `dm_dmm_inspect` (with minimap PNG), `dm_dmm_lint`, `dm_dmm_patch` (`read_region` -> `save` with `sha256`), `dm_dmi_inspect` (supports `action: "render"` PNG), and `dm_gags_inspect` (supports `action: "render"` PNG).
4. **Inspect & debug runtime behavior empirically**: Use `dm_live_world` against a running DMRun server (live View-Variables, spawn/set/delete, pause/step/snapshots, CPU profiler, lag incidents), `dm_run_headless` for clean boot checks, and `dm_debug_session` (DAP breakpoints, stack traces, locals, live `evaluate`).
5. **Check DMRun engine semantics directly**: Query `dm_engine_source` to inspect DMRun's exact Rust implementation for built-in procs, methods, vars, or `rust_g`.
