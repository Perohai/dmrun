# DMRun for VS Code / Cursor / VSCodium / Windsurf

All-in-one, cross-platform DreamMaker (`.dm`, `.dme`, `.dmf`, `.dms`, `.dmi`, `.dmm`) IDE extension powered directly by DMRun's native Rust toolchain (`dmrun-lang`, `dmrun-atelier`, `dmrun-lsp`, `dmrun-dap`, `/admin/reload`, and DMRun Studio).

- **Install from Marketplace**: [Visual Studio Marketplace (`DMRun.vscode-dmrun`)](https://marketplace.visualstudio.com/items?itemName=DMRun.vscode-dmrun) · [Open VSX Registry (`dmrun.vscode-dmrun`)](https://open-vsx.org/extension/dmrun/vscode-dmrun)
- **Built-in AI Agent MCP Mode**: The bundled `dmrun-lsp` binary also supports `dmrun-lsp --mcp` (19 MCP tools for LSP semantics, DAP debugging, DMM lint/patch, DMI/GAGS, live world ops, headless runner, and live hot-reload; install the Antigravity plugin via `npx -y @dmrun/mcp@latest install-plugin`) — see [`tools/dmrun-agent-plugin`](../dmrun-agent-plugin/README.md) and [`tools/dmrun-mcp`](../dmrun-mcp/README.md).

Supports **Windows (`x64`/`arm64`)**, **macOS (`x64`/`arm64`)**, and **Linux (`x64`/`arm64`)**.

## Features

- **Full DM Language Intelligence (`dmrun-lsp`)**:
  - Real-time diagnostics + **instant (<1ms) single-file live syntax diagnostics** on giant 10k+ file SS13 repos + **DMI `icon_state` validation** (warns on nonexistent icon states!).
  - **Automatic DM Code Formatting** (`Format Document` / `Format Selection`, SS13-safe tab convention with `// dmrun-fmt: off`/`on` guards) and **Quick-Fix & Refactor Code Actions** (one-click `..()` parent call insertion, `spawn(0)`/`INVOKE_ASYNC` sleep fixes, DMI `icon_state` & symbol typo suggestions, and `Extract to local var`).
  - Go to Definition, **Go to Type Definition**, **Go to Implementations (Subtypes & Proc Overrides)**, **Find All References**, and **LSP Call Hierarchy + Interactive Visual Call & Signal Graph** (`DMRun: Show Call & Signal Graph` — visualizes callers, callees, `..()` overrides, `PROC_REF`, DCS `COMSIG_*` signals, and `AddComponent`/`AddElement` edges as a zoomable SVG DAG).
  - **Signature Help** (`(`, `,`), **Workspace Rename (`F2`)**, **Semantic Syntax Highlighting**, **Inline CodeLens** (`N subtypes`, `Overrides ...`, `N overrides`, and **`Find in .dmm`**), and **Clickable Document Links** (`#include "..."`, `'icons/foo.dmi'`).
  - **Native VS Code Unit Test Explorer**: automatically discovers `/datum/unit_test/*` suites (even behind `#ifdef UNIT_TESTS`), with gutter Run (`dmrun run -D UNIT_TESTS`) and Debug (`dmrun-dap`) profiles and clickable `file:line` failure diagnostics.
  - **DMRun Rust Engine Source Peek**: Hover or press `F12` on any DM built-in proc (`animate`, `view`, `json_encode`, ...), built-in type method (`icon.Blend`, `world.Export`, ...), built-in var (`overlays`, `transform`, ...), built-in type, or `rust_g` function to preview and jump straight into DMRun's actual Rust engine implementation!
  - **Inline DMI Sprite Previews on Hover**: Hover over DM types (`/obj/item/...`), `'icons/...dmi'`, or `icon_state = "..."` to see crisp rendered PNG sprites directly inside VS Code!
  - **Smart Completion** for type paths (`/`), members (`.`, `:`), **`icon_state` names (`"`)**, and **`.dmi` paths (`'`)**.
  - Configurable `dmrun.reparseMode` (`onType` | `onSave`) for zero-lag editing on huge codebases like tgstation.
- **Bidirectional DMM World Map Viewer & Lossless Tile Editor (`*.dmm`)**:
  - Resolves every tile's placed prefabs against your `.dme` `ObjectTree` and streams `.dmi` sprite sheets progressively into an interactive pan/zoom canvas (just like DMRun World Studio!).
  - **Code ↔ Map Bidirectional Linking**: click **`Find in .dmm`** CodeLens (or `DMRun: Find Type Placements in .dmm Maps`) on any `/obj`, `/turf`, `/mob`, or `/area` type to jump straight to its exact `(x, y, z)` tile in the DMM viewer with an animated focus reticle, or click any prefab in the map to jump back to its DM definition.
  - **Lossless Inline Tile Editing**: edit tile prefab stacks (remove/reorder, change `dir`/vars, add `/obj`, replace `/turf`) with SHA-256 optimistic locking via `dmrun-atelier`, save losslessly back to `.dmm`/TGM, and trigger Hot Reload in one click.
  - Accurate BYOND plane/layer sorting, 1/4/8 directions, color tinting, alpha, `pixel_x`/`pixel_y` offsets, oversized sprite anchoring, and GAGS multi-layer coloring.
  - Layer toggles (`Areas`, `Turfs`, `Objs`, `Mobs`, `Helpers`, `Grid`), collapsible live minimap navigator, prefab search with map pins, rendered sprite thumbnails in the tile inspector, click-to-jump to DM definition, and one-click **Edit DMI**.
  - Available both via side preview (`DMRun: Preview DMM Map`) and **Reopen With → DMRun DMM World Map Viewer**.
- **Built-in Lossless DMI Pixel & Sprite Studio (`*.dmi` Custom Editor)**:
  - Powered by DMRun's pure-Rust `dmrun-atelier` BYOND DMI codec (works standalone with zero external tools).
  - Pixel art tools (Pencil, Eraser, Flood Fill, Eyedropper, Line, Rectangle, Mirror X/Y, Flip/Rotate, Onion Skinning, Grid, Zoom, Sheet Palette), 1/4/8 direction compass, animation frames & delays, Import/Export PNG, Undo/Redo, Copy DM Snippet, and **Save & Hot Reload Server**.
- **DMRun Control Center, Object Tree & Assets Sidebar**:
  - One-click **Launch World (Hot Reload)**, **Open Web Client** (defaults to external browser for full WebGPU/WebGL2), **Debug World (F5)**, **Hot Reload**, **Open DMRun Studio**, active `.dme` switcher, live preprocessor defines display, click-to-edit **World Port** / **Studio Port**, and one-click LSP restart.
  - **Automatic SS13 `-D CBT` Detection**: Automatically enables `-D CBT` (and `--lenient` for launch/debug) on TGStation / SS13-derived codebases (configurable via `dmrun.autoDetectDefines`).
  - Browse the complete DM inheritance hierarchy, vars, procs/verbs, globals, `#define` macros, and collapsible folder trees for `.dmi` sheets and `.dmm` maps.
- **Integrated Debugger (`dmrun-dap`)**:
  - Press `F5` with auto-generated `.dme` launch configs, conditional breakpoints, hit-count breakpoints, **logpoints**, stack traces, and live runtime expression evaluation.
- **One-Key Hot Reload (`Ctrl+Alt+R` / `Cmd+Alt+R`) & DMRun Studio (`Ctrl+Alt+S` / `Cmd+Alt+S`)**:
  - Hot-reload modified DM procs and `.dmi` sprites in milliseconds, or launch DMRun Studio directly from the status bar.
- **Full 8-Language Localization (`en` / `zh-cn` / `zh-tw` / `ja` / `ko` / `ru` / `es` / `pt-br`)**:
  - Automatically follows VS Code's display language across manifest, commands, sidebar, DMI Studio, DMM World Map Viewer, and LSP engine hover headers (or override via `dmrun.language`).

## Cross-Platform Binary Resolution

The extension ships `dmrun`, `dmrun-lsp`, `dmrun-dap`, Web Client, and Studio assets built into platform-specific VSIXs. `dmrun.binPath`, `dmrun.lspPath`, and `dmrun.dapPath` default to `"builtin"` and resolve in this order:
1. Custom executable path when set to anything other than `"builtin"` (or empty)
2. Bundled binaries shipped inside platform-specific VSIX packages (`bin/`)
3. Managed toolchain in VS Code global storage
4. Workspace / sibling DMRun `target/` build output
5. Standard OS install locations (`%LOCALAPPDATA%\DMRun`, `/Applications/DMRun.app/Contents/MacOS`, `~/.local/bin`, `~/.cargo/bin`) and `PATH`

## Build, Package & Local Install (Windows / macOS / Linux)

```sh
cargo build --release -p dmrun-lsp
node tools/vscode-dmrun/build.mjs
node tools/vscode-dmrun/install-local.mjs           # auto-detects VS Code / Cursor / VSCodium / Windsurf
```

To build a platform-specific VSIX with bundled Rust binaries:

```sh
node tools/vscode-dmrun/package-vsix.mjs --target linux-x64 --bin-dir target/release
```

## Publishing to VS Code Marketplace & Open VSX

Push a tag matching `vscode-v*` (e.g., `vscode-v0.1.0`) or run the **Release VS Code Extension & DMRun LSP** workflow manually in GitHub Actions:
- Builds `dmrun-lsp` & `dmrun-dap` for `win32-x64`, `win32-arm64`, `darwin-x64`, `darwin-arm64`, `linux-x64`, and `linux-arm64`.
- Packages platform-specific `.vsix` files + standalone LSP archives + `SHA256SUMS.txt` on GitHub Releases.
- Publishes automatically to Visual Studio Code Marketplace when `VSCE_PAT` is set, and to Open VSX Registry (Cursor / VSCodium / Windsurf) when `OVSX_PAT` is set.

## Tests

```sh
cargo test -p dmrun-lsp
node tools/vscode-dmrun/test/extension.test.mjs
```

## Disclaimer

DMRun is an independent open-source project and is not affiliated with, endorsed by, or sponsored by BYOND or Dantom. "DreamMaker" and "BYOND" are referenced solely to describe file-format and language compatibility.
