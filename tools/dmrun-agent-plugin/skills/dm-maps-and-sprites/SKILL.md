---
name: dm-maps-and-sprites
description: Inspect, lint, and losslessly edit DreamMaker .dmm maps, .dmi sprite sheets, and GAGS greyscale configs using DMRun Atelier MCP tools. Use whenever auditing station maps, checking atmos/APC/pipe issues, editing tiles, or verifying DMI icon states and directions.
---

# DreamMaker Maps (`.dmm`), Sprites (`.dmi`), and GAGS

Never edit `.dmm` coordinate grids or dictionary keys with raw text search/replace, and never manipulate binary `.dmi` files blindly. Use DMRun Atelier's validated lossless tools:

## 1. Inspect & Lint `.dmm` Maps
1. List maps or station presets with `dm_dmm_inspect(action: "list")` or `dm_dmm_inspect(action: "stations")`.
2. Run DMRun's SS13 engineering linter with `dm_dmm_lint(path, z, dme?)` to detect:
   - Unknown prefab types or unknown variable overrides against `.dme`
   - Invalid tile stack integrity (missing turf/area, duplicate base layers)
   - Hull / atmospheric breach heuristics
   - Unpowered rooms (missing APC coverage) and dangling pipe/cable connections
3. Inspect specific map coordinates with `dm_dmm_inspect(action: "tile", path, x, y, z)` or find prefabs across the map with `dm_dmm_inspect(action: "search", path, query)`.

## 2. Lossless Atomic `.dmm` Patching
1. Call `dm_dmm_patch(action: "read_region", path, x, y, z, width, height)` to obtain the current `sha256`, tile `keys`, and `dictionary`.
2. Apply validated edits with `dm_dmm_patch(action: "save", path, sha256, edits, prune_unused_keys: true)` — Atelier validates every path, variable override, and stack before atomically splicing the map.
3. Re-run `dm_dmm_lint(path, z, dme?)` to verify zero newly introduced errors.

## 3. Inspect `.dmi` Sprite Sheets & GAGS Configs
- List sprite sheets: `dm_dmi_inspect(action: "list", query?)`.
- Check states, 1/4/8 directions, frame counts, delays, and movement flags: `dm_dmi_inspect(action: "inspect", path)`.
- Create a valid blank sprite sheet: `dm_dmi_inspect(action: "create", path, width, height, initial_state, dirs, frames)`.
- List or inspect GAGS greyscale layer configs: `dm_gags_inspect(action: "list" | "inspect", path?)`.
