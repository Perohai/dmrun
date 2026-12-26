# BYOND 516 Compatibility & Interoperability

DMRun's primary client protocol is HTTP/WebSocket (JSON delta & `DMRB` binary views), while also supporting three independent BYOND 516 interoperability modes.

## 1. Mixed Browser + Stock DreamSeeker Server

Enable the native BYOND 516 TCP listener alongside HTTP/WebSocket (`--byond-native` and `--byond-topic` may share the same port):

```sh
dmrun run path/to/world.dme --http 8380 --byond-native 8382 --byond-topic 8382
```

- Browser & `dmrun-client` users connect to `http://<host>:8380/`.
- Stock `DreamSeeker` clients connect to `byond://<host>:8382`.
- Optional `--byond-rsc <file.rsc>` reuses a DreamMaker-compiled resource archive.
- When the world sets `/client/authenticate = 1`, non-guest native connections verify against `hub.byond.com:6001` and fail closed on error.

## 2. Browser Bridge to Stock DreamDaemon (`dmrun bridge`)

`dmrun bridge` translates browser WebSocket/JSON sessions into native BYOND 516 connections to an unmodified `DreamDaemon` server:

```sh
# 1. Anonymous guest mode
dmrun bridge byond://<host>:<port> --guest --http 8384

# 2. Named mode (for servers with /client/authenticate = 0)
dmrun bridge byond://<host>:<port> --named --http 8384

# 3. Authenticated single-user credential (with optional Hub 0x001c challenge vars)
DMRUN_BYOND_KEY_ID=<id> DMRUN_BYOND_PWD_HASH=<hash> \
  dmrun bridge byond://<host>:<port> --auth /path/to/cred.bin --http 8384

# 4. Multi-user profile manifest (clients pass #bridge-ticket=<ticket>)
dmrun bridge byond://<host>:<port> --auth-profiles profiles.json --http 8384
```

- Upstream `client.preload_rsc` HTTP(S) bundles are cached locally before falling back to on-demand BYOND resource requests (or specify `--preload-rsc <url>`).
- Keep the bridge bound to loopback or a private network behind an HTTPS reverse proxy with WebSocket support.

## 3. Server-to-Server Topic & State Sync

- **`world.Export()` / `world.Topic()`**: `dmrun` supports outbound `world.Export("byond://host:port?query")` and inbound plaintext `0x0083`, encrypted `0x0015`, and HTTP `/byond-topic?query` when `--byond-topic` is enabled.
- **Explicit JSON State Relay (`dmrun sync`)**: Pair `DMRUN_SYNC_TOKEN=<token> dmrun sync --http 8392` with [`examples/sync/adapter.dm`](../examples/sync/adapter.dm) to synchronize explicit JSON state between independent DMRun and BYOND worlds.

## 4. Savefiles

Choose a persistence mode and verify an independent restart on an isolated copy before cutover.

| Input and mode | What a subsequent process reads |
| --- | --- |
| Stock BYOND 516 binary without a sidecar, default | The unchanged original. Mutations are visible to shared handles in memory only, even after `Flush()`. Check `dmrun_binary_savefile_warnings_total` for affected disk saves. Temporary resource copies do not count. |
| Stock binary with `DMRUN_BINARY_SAVEFILE_SIDECARS=1` | The original plus changes in an adjacent `player.sav.dmrun-sidecar`. Use the same setting at every start to persist writes. |
| Existing sidecar with writes disabled | This release verifies the pair and opens its latest committed contents read-only. A broken or mismatched pair fails to open. Older builds may ignore the sidecar. A missing sidecar cannot be detected from the original alone. |
| DMRun snapshot from the batch migrator | One writable `.sav` containing the original and changes. No environment setting is required. |
| Tagged DMRun ExportText | Continues to use the existing text reader and writer. Releases up to 0.1.67 refuse to open a file once it holds a matrix, vector or pixloc value. |

### Offline migration and recovery

Use [the batch migration tool](../tools/migrate-savefiles.py) on offline copies. Keep the source, destination, backups and manifest separate. A recursive audit counts the default backup inside the destination. Protect the manifest because it contains paths. Neither migration nor rollback locks a running world.

```sh
python3 tools/migrate-savefiles.py audit offline-source
python3 tools/migrate-savefiles.py migrate offline-source candidate --dmrun ./dmrun --backup-dir originals --manifest migration.json --dry-run
python3 tools/migrate-savefiles.py migrate offline-source candidate --dmrun ./dmrun --backup-dir originals --manifest migration.json
python3 tools/migrate-savefiles.py rollback migration.json restored
```

The tool checks the original and the new snapshot in separate processes and compares the entire `ExportText("/", file(...))` byte stream. Supply both `--dm` and `--dd` to cross-check with a matching stock installation. The 516.1689 corpus includes an invalid UTF-8 byte at export offset 2187, inline list locations, aliases, cycles and embedded resources. Conversion retains the original bytes directly. Routing this corpus through the standalone text importer would lose information.

Migration stages the batch and verifies every backup before writing a `prepared` recovery manifest. Replacement is atomic per file. An interruption can leave a mixture of generations. Only activate a `complete` batch after checking counts and verifying a separate restore. The explicit `--keep-binary-on-unsupported` option can leave unconverted files in a completed batch. Investigate every `preserved_binary` entry before cutover. A sidecar adjacent to a source or target blocks migration so changes are never silently omitted.

Rollback restores original **source** bytes and refuses to overwrite newer destination writes. Recover into an empty directory and compare hashes. Rollback cannot translate subsequent DMRun progress into BYOND records. Retain the current generation separately before switching back.

### Runtime guarantees and limits

Snapshots and sidecars are DMRun-specific. Stock DreamDaemon does not apply their changes. Copy the original and companion together when the world is stopped. Each companion embeds the full original and a SHA-256 checksum over the original and changes. Allow for this additional disk usage. The complete file, including the envelope, must fit the 64 MiB savefile limit.

At open, sidecar mode checks the embedded original against the current source. Before publishing, DMRun checks the previous generation and validates the reconstructed tree and location references. A changed original, damaged companion, unsupported record or stale writer fails the operation. Check explicit `Flush()` errors before shutdown or handoff. Preserve both generations for inspection. Writes use an advisory file lock and atomic replacement. Avoid concurrent external edits, including direct filesystem operations on the original. These checks cover the savefile API and cooperating writers.

Run the fixed-corpus checks against a locally built engine with `python3 tools/migrate-savefiles.py self-test --dmrun ./dmrun` and `DMRUN_TEST_BINARY=./dmrun python3 tests/savefile/migration.py -v`. The latter also exercises independent processes, damaged sidecars and late batch interruption.

## 5. Extensions & Built-in `rust-g`

- DMRun includes built-in Rust implementations for 95 `rust-g` 6.2.0 exports (`crates/dmrun-media/`).
- Set `DMRUN_RUSTG_EXTERNAL=1` to prefer an external library, or configure `DMRUN_EXTENSION_DIR` / `DMRUN_EXTENSION_GAME_DIR=1`.
- Out-of-process 32-bit and 64-bit BYONDAPI extension hosts (`DMRUN_EXTENSION_HOST` / `DMRUN_EXTENSION_HOST64`) can be built from [`tools/byondapi/`](../tools/byondapi/).

### SS220 rust-utils

The built-in `librust_utils` implementation covers the 11 exports used by Primera
from [rust-utils 0.2.1](https://github.com/ss220club/rust-utils/tree/0.2.1).
The release reports the package version `0.2.0` via `get_version`.
DMRun accepts both `librust_utils` and `./librust_utils.so` without a native
library. An explicitly configured external implementation takes precedence.

- `regex_replace` applies Rust regex flags and replacements globally. Invalid patterns return `Words replace.` for compatibility.
- `cyrillic_to_latin` and `latin_to_cyrillic` use the library's transliteration conventions.
- `file_write` decodes standard Base64 when argument three is `"true"`. Invalid data returns an error and leaves the existing file intact.
- `start_http_client` and `shutdown_http_client` manage a per-VM HTTP client. The blocking, asynchronous, polling and fire-and-forget calls share the engine's HTTP implementation. HTTP error responses retain their status, headers and body.

Run `cargo test -p dmrun --test rust_utils` for DM-level checks using a local HTTP server.

### Windows BYONDAPI worker and DreamLuau

On Windows, a `tgstation.dme` project with `code/__HELPERS/_dreamluau.dm`
uses its own `DISABLE_DREAMLUAU` switch when no native extension root is
configured. This keeps ordinary startup independent of a DLL that happens
to be in the game directory. Explicit project defines still apply.

To enable DreamLuau, build the x86 worker with Visual Studio 2022 C++ tools,
BYOND 516 headers and the nlohmann/json single-include directory. The latter
must contain `nlohmann/json.hpp`. Run the following from the repository root
in PowerShell, adjusting the paths for your installation.

```powershell
./tools/byondapi/build-windows.ps1 -OutputDir ./target/byondapi -JsonInclude C:\sdk\json\single_include -BuildTestExtension
$env:DMRUN_EXTENSION_HOST = (Resolve-Path ./target/byondapi/dmrun-extension-host.exe).Path
$env:DMRUN_EXTENSION_DIR = 'C:\dmrun\trusted-extensions'
./target/release/dmrun.exe run C:\games\Primera\tgstation.dme --bind 127.0.0.1 --http 8380
```

Keep the generated `byondcore.dll` next to the worker, separate from BYOND.
Place only trusted libraries in the selected directory. For Primera the
tested extension is `dreamluau.dll` 0.1.2 (x86). The worker runs native code
with the current user's permissions. It does not require `--trusted`.
`DMRUN_EXTENSION_GAME_DIR=1` also enables extensions and trusts the entire
game directory when no separate root is set. Prefer a dedicated directory.

To exercise both the callback test DLL built above and a locally supplied
DreamLuau DLL, run the opt-in integration tests in the same shell.

```powershell
$env:DMRUN_TEST_EXTENSION_HOST = $env:DMRUN_EXTENSION_HOST
$env:DMRUN_TEST_EXTENSION_DIR = $env:DMRUN_EXTENSION_DIR
cargo test -p dmrun --test windows_extensions -- --include-ignored
```

## 6. Compatibility Switches (`dmrun.json`)

Place an optional `dmrun.json` next to your `.dme` to tune compatibility flags or Rust native proc overrides:

```json
{
  "compat": {
    "byte_string_indices": true,
    "lenient_natives": false
  },
  "native_overrides": ["/proc/english_list"]
}
```

### Text and byte positions

The [index probes](../tests/diff/utf8_indices.dme) compare both execution modes with DreamDaemon 516.1689. They cover non-ASCII byte boundaries, negative offsets, zero, non-text arguments and the internal prefixes for `\proper` and `\improper`. An interpolated name may drop a prefix that remains significant in a concatenation. Do not count the UTF-8 bytes of an internal placeholder as bytes in DM text.

[Malformed file input](../tests/diff/encoding_invalid_utf8.dme) keeps valid UTF-8 intact. A legacy byte string that fails UTF-8 validation is mapped as a whole using Latin-1. This preserves distinct byte values for the tested cases. It cannot make strings containing surrogate values or every broken byte sequence round-trip through Unicode, URL or JSON encoders. Use the original file or a binary-safe export for recovery.

### JSON depth and persistence

The rust-g 6.2.0 extension entry point `json_is_valid` counts **containers**
in the parsed tree. Seven nested objects or arrays are accepted, an eighth
is rejected, and an empty container counts. A later duplicate key replaces
an earlier value before the depth check. The [extension probes](../tests/diff/extension_refs.dme)
exercise this boundary and the [implementation](../server/src/natives/rust_g.rs)
uses the same rule even when no external library is installed. A comparison
with 516.1689 and rust-g 6.2.0 found 523 false acceptances in 700 depth
cases before this change and none afterwards. Also check TGUI actions which
pass through this entry point, especially nested form payloads.

DM's built-in `json_decode` and `json_encode` have separate limits.
In the stock comparison, an outer object containing 19 nested arrays
could decode a string, then encode the deepest leaf as `null`. Keep the
original and compare the decoded result after writing to a new file.
Some error offsets, malformed deepest object keys and lone UTF-16
surrogates still differ. Failed validation cannot establish that a
profile is new or that the original can be replaced.

### Filter and appearance type checks

A filter returned by `filter()` or read from an atom's `filters` does not
expose ordinary datum fields or methods. Its type path can exist even when
`istype(value, /datum)` is false. An appearance is also distinct from a
normal datum. The attached filter collection responds to `islist()`, while
`istype(collection, /list)` is false. The [reflection test](../tests/diff/filter_reflection.dme)
compares inferred and explicit type checks, methods, casts and searches with
DreamDaemon 516.1689. Keep generic reference helpers from reading
datum-specific fields on these values.

## 7. Known Boundaries & Implementation Notes

- `.dmm` map variable overrides support literal values (runtime DM map loaders run natively inside the VM).
- Some niche plane filter combinations and submap particle transformations fall back from GPU to Canvas or remain partial.
- External C/C++ extensions that rely on private BYOND process memory layouts cannot run directly inside DMRun.
- `server/assets/icon-turn-5161689.bin` is a compact zlib-compressed table of empirically measured source-pixel coordinate mappings (`(x, y)` geometry indices only, no BYOND code or artwork) used by `server/src/icons/turn.rs` to match BYOND 516's exact `icon.Turn()` pixel tie-breaking on square power-of-two icons.
- For the registry of intentional BYOND 516 language and runtime quirks implemented in DMRun (including `null +/+= list` reference aliasing, `null |=/^= list`, appearance normalization, and `for-in`/`catch` edge cases), see [`docs/byond-quirks.md`](byond-quirks.md).
