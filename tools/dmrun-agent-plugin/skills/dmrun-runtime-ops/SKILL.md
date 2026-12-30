---
name: dmrun-runtime-ops
description: Control and profile live running DMRun servers (View-Variables, spawn/mutate entities, pause/step/snapshots, CPU profiler, lag incidents, hot-reload), run headless DM worlds, and inspect .dmreplay recordings or .dmsnap world snapshots.
---

# DMRun Runtime Ops, Live World Bridge, Profiler & Artifacts

## 1. Live Game-Engine Control & View-Variables (`dm_live_world`)
When a local/dev DMRun server is running (`url` defaults to `http://127.0.0.1:8380`; bearer token falls back to `DMRUN_ADMIN_TOKEN`):
- **Inspect world & players**: `dm_live_world(action: "status" | "clients" | "areas")`.
- **Safe experimentation loop**: `snapshot_save(name: "exp")` -> `pause` -> `vv_spawn` / `vv_set` / `patch_tiles` -> `step(ticks: 10)` -> `vv_tile` / `vv_obj` to verify live state -> `snapshot_restore(name: "exp")` & `resume`.
- **Live entity View-Variables**: `vv_tile(x, y, z)` to list live atoms on a tile, `vv_obj(id)` to inspect all runtime vars, `vv_set(id, key, value)` to mutate vars, `vv_spawn(path, x, y, z, vars?)` and `vv_delete(id)`.

## 2. Live CPU Profiling & Lag-Spike Flight Recorder
- Start profiling: `dm_live_world(action: "profile_start", max_ticks: 50, max_seconds: 10)`.
- Export top CPU procs & tick timing: `dm_live_world(action: "profile_stop", format: "json")`.
- Inspect captured lag spikes: `dm_live_world(action: "incidents")` and `dm_live_world(action: "incident_detail", id)`.

## 3. Live Server Hot Reload
- After editing `.dm` procs, `.dmi` sprites, skins, or localization files, call `dm_hot_reload(url?, token?, path?)`.
- Review `report.procs_reloaded`, `report.assets_reloaded`, `report.warnings`, `report.errors`, and `report.needs_reboot`.

## 4. Headless Boot & Artifact Inspection
- Run `dm_run_headless(dme?, ticks: 20, lenient: false, defines?)` to compile and execute a DM project headlessly with strict error reporting (`clean_boot` + deduplicated `runtime_errors`).
- Inspect `.dmreplay` round recordings or `.dmsnap` snapshots: `dm_inspect_artifact(kind: "replay" | "snapshot", path)`.
