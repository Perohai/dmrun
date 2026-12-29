# Changelog

All notable changes to the DMRun VS Code extension will be documented in this file.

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
