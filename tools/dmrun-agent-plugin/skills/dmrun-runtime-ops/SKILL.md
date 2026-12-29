---
name: dmrun-runtime-ops
description: Run headless DM worlds, trigger live hot-reload against running DMRun servers, and inspect .dmreplay recordings or .dmsnap world snapshots. Use when testing runtime startup, hot-reloading modified procs/assets, or auditing round replays and snapshots.
---

# DMRun Runtime Verification, Hot Reload & Artifacts

## 1. Headless Compile & Boot Verification
- Run `dm_run_headless(dme?, ticks: 20, lenient: true, defines?)` to compile and execute a DM project headlessly through `dmrun`.
- Check `exit_code == 0`, `timed_out == false`, and `runtime_error_count == 0`.
- If runtime errors appear in `runtime_errors` or `stderr_tail`, switch to `dm_debug_session` (`dm-code-and-debug` skill) to inspect stack frames and variables live.

## 2. Live Server Hot Reload
- After editing `.dm` procs, `.dmi` sprites, skins, or localization files while a local/dev DMRun server is running (`dmrun run ... --hot-reload`), call `dm_hot_reload(url: "http://127.0.0.1:8380", token?, path?)`.
- Review `report.procs_reloaded`, `report.assets_reloaded`, `report.warnings`, `report.errors`, and `report.needs_reboot` (structural type/var changes that require a round restart).

## 3. Replay & Snapshot Inspection
- Inspect `.dmreplay` round recordings: `dm_inspect_artifact(kind: "replay", path)`.
- Inspect `.dmsnap` world snapshots: `dm_inspect_artifact(kind: "snapshot", path)`.
