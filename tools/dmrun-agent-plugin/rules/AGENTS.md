# DMRun & DreamMaker Development Guidelines

When working in a DreamMaker (`.dme` / `.dm` / `.dmm` / `.dmi`) project with the DMRun plugin active:

1. **Use semantic DM tools before blind grepping**: Call `dm_workspace_info`, `dm_type_info`, `dm_symbol_search`, `dm_inspect_position`, and `dm_references` instead of scanning tens of thousands of `.dm` files with text search.
2. **Always verify edits with `dm_diagnostics(refresh: true)`**: Re-index after modifying `.dm` or `.dme` files so compile diagnostics and DMI `icon_state` cross-checks catch typos and macro issues immediately.
3. **Never hand-edit raw `.dmm` map dictionaries or binary `.dmi` files**: Use `dm_dmm_inspect`, `dm_dmm_lint`, `dm_dmm_patch` (`read_region` -> `save` with `sha256`), and `dm_dmi_inspect` so TGM keys, var overrides, and PNG sprite metadata remain lossless.
4. **Debug runtime bugs empirically**: Use `dm_run_headless` to reproduce initialization/tick failures and `dm_debug_session` (breakpoints, stack traces, `src`/`usr`/locals inspection, live `evaluate`) instead of guessing.
5. **Check DMRun engine semantics directly**: When debugging BYOND / DMRun behavior for built-in procs, methods, vars, or `rust_g`, query `dm_engine_source` to inspect the exact Rust implementation.
