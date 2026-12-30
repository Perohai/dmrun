---
name: dm-maps-and-sprites
description: Inspect, lint, and losslessly edit DreamMaker .dmm maps, .dmi sprite sheets, and GAGS greyscale configs using DMRun Atelier MCP tools. Use whenever auditing station maps, checking atmos/APC/pipe issues, editing tiles, or verifying DMI icon states and directions.
---

# DreamMaker Maps (`.dmm`), Sprites (`.dmi`), and GAGS

Never edit `.dmm` coordinate grids or dictionary keys with raw text search/replace, and never manipulate binary `.dmi` files blindly. Use DMRun Atelier's validated lossless tools:

## 1. Inspect & Lint `.dmm` Maps (With Visual Minimap)
1. List maps or station presets with `dm_dmm_inspect(action: "list")` or `dm_dmm_inspect(action: "stations")`.
2. Call `dm_dmm_inspect(action: "summary", path, z)` to view map dimensions, entity counts, and an attached color-coded **minimap PNG image**.
3. Run DMRun's SS13 engineering linter with `dm_dmm_lint(path, z, dme?)` to detect:
   - Unknown prefab types or unknown variable overrides against `.dme`
   - Invalid tile stack integrity (missing turf/area, duplicate base layers)
   - Hull / atmospheric breach heuristics
   - Unpowered rooms (missing APC coverage) and dangling pipe/cable connections
4. Inspect specific map coordinates with `dm_dmm_inspect(action: "tile", path, x, y, z)`, search prefabs inside one map with `dm_dmm_inspect(action: "search", path, query, unique_only?)`, or locate every `.dmm` placement of a DM type across the entire workspace with `dm_dmm_inspect(action: "placements", type_path, include_subtypes?, group_by_map?, limit?)`.

## 2. Lossless Atomic `.dmm` Patching
1. Call `dm_dmm_patch(action: "read_region", path, x, y, z, width, height)` to obtain the current `sha256`, tile `keys`, and `dictionary`.
2. Apply validated edits with `dm_dmm_patch(action: "save", path, sha256, edits, prune_unused_keys: true)` — Atelier validates every path, variable override, and stack before atomically splicing the map.
3. Re-run `dm_dmm_lint(path, z, dme?)` to verify zero newly introduced errors.

## 3. Inspect & Visually Render `.dmi` Sprite Sheets & GAGS Configs
- List sprite sheets: `dm_dmi_inspect(action: "list", query?)`.
- Check states, 1/4/8 directions, frame counts, delays, and movement flags: `dm_dmi_inspect(action: "inspect", path)`.
- **Visually render** a single sprite state or full sheet as a crisp upscaled PNG image: `dm_dmi_inspect(action: "render", path, state?, dir?, frame?, scale?)`.
- Create a valid blank sprite sheet: `dm_dmi_inspect(action: "create", path, width, height, initial_state, dirs, frames)`.
- List, inspect, or **visually render** GAGS greyscale layer configs with a hex palette (supports passing a JSON `path` OR a DM `type_path` like `/obj/item/clothing/...` or `/datum/greyscale_config/...`, including modular `"reference"` layers): `dm_gags_inspect(action: "list" | "inspect" | "render", path?, type_path?, colors?, icon_state?, dir?)`.
