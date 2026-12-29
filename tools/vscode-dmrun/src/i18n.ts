import * as vscode from "vscode";
import {
  MESSAGES_ES,
  MESSAGES_JA,
  MESSAGES_KO,
  MESSAGES_PT_BR,
  MESSAGES_RU,
  MESSAGES_ZH_TW
} from "./locales";

export type Locale = "en" | "zh-cn" | "zh-tw" | "ja" | "ko" | "ru" | "es" | "pt-br";
export const SUPPORTED_LOCALES: readonly Locale[] = [
  "en",
  "zh-cn",
  "zh-tw",
  "ja",
  "ko",
  "ru",
  "es",
  "pt-br"
];

export const MESSAGES_EN = {
  // General & Status Bar
  "status.title": "DMRun Studio",
  "status.tooltip": "Click to open DMRun Studio ({studioUrl})\nLSP: {lspSummary}\nAdmin Reload: {adminUrl}/admin/reload",
  "lsp.notFound": "DMRun: Could not locate 'dmrun-lsp'. Build it (`cargo build --release -p dmrun-lsp`) or set `dmrun.lspPath`.",
  "lsp.notFoundShort": "dmrun-lsp not found",
  "lsp.started": "DMRun: Language server started ({name} {version}).",
  "lsp.startFailed": "DMRun: Failed to start dmrun-lsp: {error}",
  "dap.notFound": "DMRun: Could not locate 'dmrun-dap'. Build with `cargo build --release -p dmrun-lsp` or set `dmrun.dapPath`.",
  "bin.notFound": "DMRun: Could not locate 'dmrun' binary. Build with `cargo build --release -p dmrun` or set `dmrun.binPath`.",

  // Studio
  "studio.notResponding": "DMRun Studio is not responding at {url}.",
  "studio.launchBtn": "Launch dmrun studio in Terminal",
  "studio.openAnywayBtn": "Open URL Anyway",
  "studio.starting": "DMRun Studio starting in terminal — open {url} once ready.",

  // Hot Reload
  "reload.forbidden": "DMRun Hot Reload forbidden (HTTP 403). Check `dmrun.adminToken` (DMRUN_ADMIN_TOKEN).",
  "reload.unavailable": "DMRun Hot Reload unavailable (HTTP 404). Start the server with `--hot-reload`.",
  "reload.httpFailed": "DMRun Hot Reload failed (HTTP {status}): {body}",
  "reload.failed": "DMRun Hot Reload failed ({ms}): {error}",
  "reload.success": "DMRun Hot Reload: {summary} in {ms}{suffix}",
  "reload.rebootSuffix": " ({count} structural change requires reboot)",
  "reload.unreachable": "DMRun Hot Reload could not reach {endpoint}: {error}",
  "reload.procs": "{count} proc(s)",
  "reload.assets": "{count} asset(s)",
  "reload.skin": "skin",

  // Run World
  "run.noDme": "DMRun: No .dme file found in the current workspace.",
  "run.pickDme": "Select a .dme world to launch with DMRun (--lenient --hot-reload)",

  // Object Tree & Assets
  "tree.globalProcs": "Global Procs",
  "tree.globalVars": "Global Vars",
  "tree.macros": "Macros (#define)",
  "tree.dmiGroup": "DMI Sprite Sheets (.dmi)",
  "tree.dmmGroup": "DMM Maps (.dmm)",
  "tree.builtinsMsg": "DM Object Tree: Built-in types/members {state}.",
  "tree.inheritedMsg": "DM Object Tree: Inherited members {state}.",
  "tree.shown": "shown",
  "tree.hidden": "hidden",
  "tree.filterTitle": "Filter DM Object Tree",
  "tree.filterPrompt": "Enter type path substring (leave empty to clear filter)",
  "tree.notInType": "Cursor is not inside a DM type definition.",
  "tree.assetsFilterTitle": "Filter Workspace Assets (.dmi / .dmm)",
  "tree.assetsFilterPrompt": "Enter filename substring (leave empty to clear)",
  "tree.gotoDef": "Go to Definition",
  "tree.openDmiEditor": "Open in DMRun DMI Editor",
  "tree.previewDmm": "Preview DMM Map",

  // Create DMI Wizard
  "dmi.createLabel": "Create DMI",
  "dmi.pickDims": "Select DMI cell dimensions",
  "dmi.dim32Desc": "Standard SS13 tile / item icon",
  "dmi.dim64Desc": "Large sprite / vehicle / boss",
  "dmi.dim16Desc": "Small HUD / mini icon",
  "dmi.dim48Desc": "Tall mob / medium machinery",
  "dmi.dimCustomLabel": "Custom...",
  "dmi.dimCustomDesc": "Enter custom width×height",
  "dmi.dimCustomTitle": "Custom DMI Dimensions",
  "dmi.dimCustomPrompt": "Enter WIDTHxHEIGHT (e.g. 32x64)",
  "dmi.dimInvalid": "Invalid dimensions format. Use WIDTHxHEIGHT (e.g. 32x32).",
  "dmi.stateTitle": "Initial Icon State Name",
  "dmi.statePrompt": "Leave empty for default state",
  "dmi.pickDirs": "Select number of directions",
  "dmi.dir1Desc": "Single direction (South)",
  "dmi.dir4Desc": "4 cardinal directions (S, N, E, W)",
  "dmi.dir8Desc": "8 directions (including diagonals)",
  "dmi.createFailed": "Failed to create DMI: {error}",
  "dmi.copiedSnippet": "Copied DM icon snippet for \"{target}\"",
  "dmi.saveReloadFailed": "DMRun DMI Save & Hot Reload failed: {error}",
  "dmi.importLabel": "Import into Current Frame",
  "dmi.importFailed": "Failed to read image: {error}",
  "dmi.exportLabel": "Export PNG",
  "dmi.exportedPng": "Exported PNG to {file}",
  "dmi.exportFailed": "Failed to export PNG: {error}",

  // DMM Preview
  "dmm.panelTitle": "Map: {name}",
  "dmm.openLabel": "Preview DMM Map",
  "dmm.noDef": "DMRun: No definition found for {path}",

  // DMI Editor Webview UI
  "web.dmi.loading": "Loading DMI...",
  "web.dmi.copySnippet": "Copy DM Snippet",
  "web.dmi.copySnippetTip": "Copy icon & icon_state DM snippet",
  "web.dmi.importPng": "Import PNG",
  "web.dmi.importPngTip": "Import PNG into active frame",
  "web.dmi.exportPng": "Export PNG",
  "web.dmi.exportPngTip": "Export active frame as PNG",
  "web.dmi.saveReload": "Save & Hot Reload",
  "web.dmi.saveReloadTip": "Save DMI and hot-reload DMRun server",
  "web.dmi.filterPlaceholder": "Filter icon states...",
  "web.dmi.addState": "+ State",
  "web.dmi.dupState": "Dup",
  "web.dmi.delState": "Del",
  "web.dmi.moveUp": "Move state up",
  "web.dmi.moveDown": "Move state down",
  "web.dmi.pencil": "Pencil",
  "web.dmi.eraser": "Eraser",
  "web.dmi.fill": "Fill",
  "web.dmi.dropper": "Pick",
  "web.dmi.line": "Line",
  "web.dmi.rect": "Rect",
  "web.dmi.undo": "Undo",
  "web.dmi.redo": "Redo",
  "web.dmi.mirrorX": "Mir-X",
  "web.dmi.mirrorY": "Mir-Y",
  "web.dmi.grid": "Grid",
  "web.dmi.onion": "Onion",
  "web.dmi.flipH": "FlipH",
  "web.dmi.flipV": "FlipV",
  "web.dmi.rotCW": "Rot90",
  "web.dmi.clear": "Clear",
  "web.dmi.zoom": "Zoom",
  "web.dmi.ready": "Ready (DMRun lossless Rust DMI codec)",
  "web.dmi.unsaved": "Unsaved changes (Ctrl+S to save)",
  "web.dmi.savingReload": "Saving & Hot Reloading...",
  "web.dmi.loaded": "Loaded ({bytes} B)",
  "web.dmi.saved": "Saved ({bytes} B, {count} state(s))",
  "web.dmi.animPreview": "Animation Preview",
  "web.dmi.pause": "Pause",
  "web.dmi.play": "Play",
  "web.dmi.frameLabel": "Frame {cur}/{total}",
  "web.dmi.dirLabel": "Dir: {label} ({byond})",
  "web.dmi.direction": "Direction",
  "web.dmi.dir1": "1 dir",
  "web.dmi.dir4": "4 dirs",
  "web.dmi.dir8": "8 dirs",
  "web.dmi.stateProps": "State Properties",
  "web.dmi.name": "Name",
  "web.dmi.loop": "Loop",
  "web.dmi.hotspot": "Hotspot",
  "web.dmi.rewind": "Rewind",
  "web.dmi.movement": "Movement",
  "web.dmi.addFrame": "+ Frame",
  "web.dmi.dupFrame": "Dup Frame",
  "web.dmi.delFrame": "Del Frame",
  "web.dmi.colorPalette": "Color & Palette",
  "web.dmi.sheetColors": "Sheet Colors",
  "web.dmi.stateCount": "{count} state(s)",
  "web.dmi.sheetDims": "{w}×{h} (sheet {sw}×{sh})",
  "web.dmi.defaultEmptyState": "(default empty state)",
  "web.dmi.delayTip": "Frame delay in deciseconds (1 = 100ms)",
  "web.dmi.dirS": "S",
  "web.dmi.dirN": "N",
  "web.dmi.dirE": "E",
  "web.dmi.dirW": "W",
  "web.dmi.dirSE": "SE",
  "web.dmi.dirSW": "SW",
  "web.dmi.dirNE": "NE",
  "web.dmi.dirNW": "NW",

  // DMM Preview Webview UI
  "web.dmm.loading": "Loading map & sprites...",
  "web.dmm.openRaw": "Open Raw .dmm",
  "web.dmm.zoom": "Zoom",
  "web.dmm.fit": "Fit",
  "web.dmm.reset1x": "100%",
  "web.dmm.panMode": "Pan",
  "web.dmm.panHint": "Wheel: zoom · Right/Middle drag or Space+drag: pan · Click: inspect",
  "web.dmm.layerArea": "Areas",
  "web.dmm.layerTurf": "Turfs",
  "web.dmm.layerObj": "Objs",
  "web.dmm.layerMob": "Mobs",
  "web.dmm.layerHelper": "Helpers",
  "web.dmm.layerGrid": "Grid",
  "web.dmm.minimap": "Minimap",
  "web.dmm.spritesProgress": "Sprites: {loaded}/{total}",
  "web.dmm.spritesReady": "{total} DMI sheet(s)",
  "web.dmm.noDme": "No .dme indexed (fallback colors)",
  "web.dmm.openDmi": "Edit DMI",
  "web.dmm.searchTitle": "Search Prefabs in Map",
  "web.dmm.searchBtn": "Find",
  "web.dmm.clearSearch": "Clear",
  "web.dmm.legend": "Legend",
  "web.dmm.clickHint": "Click any tile on the map to inspect its prefab stack, rendered sprites, and variable overrides.",
  "web.dmm.counts": "{turfs} turfs · {objs} objs · {mobs} mobs",
  "web.dmm.tileHeader": "Tile ({x}, {y}, {z}) · key={key}",
  "web.dmm.gotoTip": "Click to jump to DM definition",
  "web.dmm.searchHeader": "Search '{query}': {count} match(es)",
  "web.dmm.errorPrefix": "Error: ",
  "toolchain.downloadBtn": "Download Toolchain",
  "toolchain.selectBtn": "Locate Binary...",
  "toolchain.downloading": "Downloading DMRun toolchain ({platform})...",
  "toolchain.downloaded": "DMRun toolchain installed to {dir}. Restarting language server...",
  "toolchain.downloadFailed": "Failed to download DMRun toolchain: {error}",
  "toolchain.unsupported": "No prebuilt DMRun toolchain asset is available for {platform}. Build from source with `cargo build --release -p dmrun-lsp` or set `dmrun.lspPath`.",

  // Control Center Sidebar & DME Selection
  "dme.selectPlaceholder": "Select active .dme project for DMRun LSP, Launch & Debug",
  "panel.noDme": "No .dme found",
  "panel.none": "None",
  "panel.autoTag": "auto",
  "panel.lspRunning": "Running",
  "panel.lspStarting": "Starting...",
  "panel.lspStopped": "Stopped",
  "panel.lspMissing": "Not installed",
  "panel.secActions": "Quick Actions",
  "panel.actRunWorld": "Launch World (Hot Reload)",
  "panel.actRunWorldTip": "Start DMRun server with --lenient --hot-reload and active defines, then open Web Client in browser",
  "panel.actOpenWebClient": "Open Web Client",
  "panel.actOpenWebClientTip": "Open the running DMRun world in your browser (external browser recommended for full WebGPU/WebGL2)",
  "panel.browserExternal": "Browser",
  "panel.browserBuiltin": "VS Code",
  "panel.actDebugWorld": "Debug World (F5)",
  "panel.actDebugWorldTip": "Start DMRun DAP debugger with breakpoints & active defines",
  "panel.actHotReload": "Hot Reload Server",
  "panel.actOpenStudio": "Open DMRun Studio",
  "panel.actPreviewDmm": "Preview DMM Map",
  "panel.actPreviewDmmTip": "Open full-icon interactive DMM map viewer",
  "panel.actCreateDmi": "New DMI Sprite Sheet",
  "panel.actCreateDmiTip": "Create a new .dmi sprite sheet and open pixel editor",
  "panel.secEnv": "Project & Toolchain",
  "panel.envDme": "Active .dme",
  "panel.envDefines": "Defines (-D)",
  "panel.envDefinesTip": "Preprocessor defines (auto-detects -D CBT for SS13 / TG codebases). Click to configure.",
  "panel.envLsp": "Language Server",
  "panel.envLspRestartTip": "Click to restart dmrun-lsp",
  "panel.envLspDownloadTip": "Click to download prebuilt DMRun toolchain",
  "panel.actRestartLsp": "Restart Language Server",
  "panel.actDownloadToolchain": "Download / Update Toolchain",
  "panel.actSettings": "DMRun Settings",
  "panel.envWorldPort": "World Port",
  "panel.envStudioPort": "Studio Port",
  "panel.envPortTip": "Click to change port number (e.g. 8888) or full URL",
  "panel.envRuntime": "Server Runtime (dmrun)",
  "panel.runtimeReady": "Ready",
  "panel.envRuntimeReadyTip": "dmrun runtime found — click to configure path or download update",
  "panel.envRuntimeDownloadTip": "Click to download prebuilt DMRun server runtime (no repo required)",
  "panel.actDownloadRuntime": "Download / Update Server Runtime",
  "port.worldTitle": "Set DMRun World Server Port / URL",
  "port.studioTitle": "Set DMRun Studio Port / URL",
  "port.prompt": "Enter a port number (e.g. 8888) or full URL (current: {current})",
  "port.invalid": "Invalid port or URL. Enter a port (1-65535) or an http(s):// URL.",
  "port.updated": "DMRun endpoint updated to {url}.",
  "runtime.downloadBtn": "Download DMRun Runtime",
  "runtime.downloading": "Downloading DMRun runtime ({platform})...",
  "runtime.downloaded": "DMRun server runtime installed at {file}.",
  "runtime.downloadFailed": "Failed to download DMRun runtime: {error}",
  "runtime.unsupported": "No prebuilt DMRun runtime is available for {platform}. Set `dmrun.binPath` or build from source.",
  "webClient.waiting": "Starting {label} — will open {url} once ready...",
  "webClient.notResponding": "DMRun world server is not responding at {url}.",
  "webClient.launchBtn": "Launch World Now",
  "webClient.openAnywayBtn": "Open Anyway"
} as const;

export type MessageKey = keyof typeof MESSAGES_EN;

export const MESSAGES_ZH_CN: Record<MessageKey, string> = {
  // 通用与状态栏
  "status.title": "DMRun 工坊",
  "status.tooltip": "点击打开 DMRun Studio ({studioUrl})\n语言服务: {lspSummary}\n热重载端点: {adminUrl}/admin/reload",
  "lsp.notFound": "DMRun: 未找到 'dmrun-lsp'。请先执行 `cargo build --release -p dmrun-lsp` 或在设置中指定 `dmrun.lspPath`。",
  "lsp.notFoundShort": "未找到 dmrun-lsp",
  "lsp.started": "DMRun: 语言服务器已启动 ({name} {version})。",
  "lsp.startFailed": "DMRun: 启动 dmrun-lsp 失败: {error}",
  "dap.notFound": "DMRun: 未找到 'dmrun-dap'。请先执行 `cargo build --release -p dmrun-lsp` 或设置 `dmrun.dapPath`。",
  "bin.notFound": "DMRun: 未找到 'dmrun' 主程序。请先执行 `cargo build --release -p dmrun` 或设置 `dmrun.binPath`。",

  // Studio
  "studio.notResponding": "DMRun Studio 在 {url} 未响应。",
  "studio.launchBtn": "在终端中启动 dmrun studio",
  "studio.openAnywayBtn": "仍然打开网址",
  "studio.starting": "正在终端启动 DMRun Studio，就绪后可访问 {url}。",

  // 热重载
  "reload.forbidden": "DMRun 热重载被拒绝 (HTTP 403)。请检查 `dmrun.adminToken` (DMRUN_ADMIN_TOKEN)。",
  "reload.unavailable": "DMRun 热重载不可用 (HTTP 404)。请确保服务器以 `--hot-reload` 启动。",
  "reload.httpFailed": "DMRun 热重载失败 (HTTP {status}): {body}",
  "reload.failed": "DMRun 热重载失败 ({ms}): {error}",
  "reload.success": "DMRun 热重载完成: {summary}，耗时 {ms}{suffix}",
  "reload.rebootSuffix": "（{count} 处结构性变更需要重启生效）",
  "reload.unreachable": "DMRun 热重载无法连接 {endpoint}: {error}",
  "reload.procs": "{count} 个 proc",
  "reload.assets": "{count} 个资源",
  "reload.skin": "皮肤",

  // 运行世界
  "run.noDme": "DMRun: 当前工作区未找到 .dme 文件。",
  "run.pickDme": "选择要以热重载模式启动的 .dme 世界 (--lenient --hot-reload)",

  // 对象树与资源树
  "tree.globalProcs": "全局过程 (Global Procs)",
  "tree.globalVars": "全局变量 (Global Vars)",
  "tree.macros": "宏定义 (#define)",
  "tree.dmiGroup": "DMI 精灵表 (.dmi)",
  "tree.dmmGroup": "DMM 地图 (.dmm)",
  "tree.builtinsMsg": "DM 对象树: 已{state}内置类型与成员。",
  "tree.inheritedMsg": "DM 对象树: 已{state}继承的变量与过程。",
  "tree.shown": "显示",
  "tree.hidden": "隐藏",
  "tree.filterTitle": "筛选 DM 对象树",
  "tree.filterPrompt": "输入类型路径关键词（留空清除筛选）",
  "tree.notInType": "当前光标不在 DM 类型定义块内。",
  "tree.assetsFilterTitle": "筛选工作区资源 (.dmi / .dmm)",
  "tree.assetsFilterPrompt": "输入文件名关键词（留空清除筛选）",
  "tree.gotoDef": "转到定义",
  "tree.openDmiEditor": "在 DMRun DMI 编辑器中打开",
  "tree.previewDmm": "预览 DMM 地图",

  // 新建 DMI 向导
  "dmi.createLabel": "创建 DMI",
  "dmi.pickDims": "选择 DMI 单个图标尺寸",
  "dmi.dim32Desc": "标准 SS13 地格 / 物品图标",
  "dmi.dim64Desc": "大型精灵 / 载具 / Boss",
  "dmi.dim16Desc": "迷你 HUD / 小图标",
  "dmi.dim48Desc": "高大生物 / 中型机械",
  "dmi.dimCustomLabel": "自定义...",
  "dmi.dimCustomDesc": "手动输入 宽×高",
  "dmi.dimCustomTitle": "自定义 DMI 尺寸",
  "dmi.dimCustomPrompt": "请输入 宽x高（例如 32x64）",
  "dmi.dimInvalid": "尺寸格式无效，请使用 宽x高（例如 32x32）。",
  "dmi.stateTitle": "初始 icon_state 名称",
  "dmi.statePrompt": "留空则创建默认空状态",
  "dmi.pickDirs": "选择方向数量",
  "dmi.dir1Desc": "单方向（南）",
  "dmi.dir4Desc": "四方向（南、北、东、西）",
  "dmi.dir8Desc": "八方向（含斜向）",
  "dmi.createFailed": "创建 DMI 失败: {error}",
  "dmi.copiedSnippet": "已复制 \"{target}\" 的 DM 图标代码片段",
  "dmi.saveReloadFailed": "DMRun DMI 保存并热重载失败: {error}",
  "dmi.importLabel": "导入到当前帧",
  "dmi.importFailed": "读取图片失败: {error}",
  "dmi.exportLabel": "导出 PNG",
  "dmi.exportedPng": "已导出 PNG 到 {file}",
  "dmi.exportFailed": "导出 PNG 失败: {error}",

  // DMM 预览
  "dmm.panelTitle": "地图: {name}",
  "dmm.openLabel": "预览 DMM 地图",
  "dmm.noDef": "DMRun: 未找到 {path} 的定义",

  // DMI 编辑器 Webview 界面
  "web.dmi.loading": "正在加载 DMI...",
  "web.dmi.copySnippet": "复制 DM 代码",
  "web.dmi.copySnippetTip": "复制 icon 与 icon_state 代码片段",
  "web.dmi.importPng": "导入 PNG",
  "web.dmi.importPngTip": "导入 PNG 到当前帧",
  "web.dmi.exportPng": "导出 PNG",
  "web.dmi.exportPngTip": "将当前帧导出为 PNG",
  "web.dmi.saveReload": "保存并热重载",
  "web.dmi.saveReloadTip": "保存 DMI 并立即热重载 DMRun 服务器",
  "web.dmi.filterPlaceholder": "搜索 icon_state...",
  "web.dmi.addState": "+ 状态",
  "web.dmi.dupState": "复制",
  "web.dmi.delState": "删除",
  "web.dmi.moveUp": "上移状态",
  "web.dmi.moveDown": "下移状态",
  "web.dmi.pencil": "画笔",
  "web.dmi.eraser": "橡皮",
  "web.dmi.fill": "填充",
  "web.dmi.dropper": "吸管",
  "web.dmi.line": "直线",
  "web.dmi.rect": "矩形",
  "web.dmi.undo": "撤销",
  "web.dmi.redo": "重做",
  "web.dmi.mirrorX": "左右镜像",
  "web.dmi.mirrorY": "上下镜像",
  "web.dmi.grid": "网格",
  "web.dmi.onion": "洋葱皮",
  "web.dmi.flipH": "水平翻转",
  "web.dmi.flipV": "垂直翻转",
  "web.dmi.rotCW": "顺转90°",
  "web.dmi.clear": "清空",
  "web.dmi.zoom": "缩放",
  "web.dmi.ready": "就绪（DMRun 纯 Rust 无损 DMI 编解码）",
  "web.dmi.unsaved": "有未保存更改（按 Ctrl+S 保存）",
  "web.dmi.savingReload": "正在保存并热重载...",
  "web.dmi.loaded": "已加载 ({bytes} B)",
  "web.dmi.saved": "已保存 ({bytes} B，共 {count} 个状态)",
  "web.dmi.animPreview": "动画预览",
  "web.dmi.pause": "暂停",
  "web.dmi.play": "播放",
  "web.dmi.frameLabel": "第 {cur}/{total} 帧",
  "web.dmi.dirLabel": "方向: {label} ({byond})",
  "web.dmi.direction": "方向",
  "web.dmi.dir1": "1 方向",
  "web.dmi.dir4": "4 方向",
  "web.dmi.dir8": "8 方向",
  "web.dmi.stateProps": "状态属性",
  "web.dmi.name": "名称",
  "web.dmi.loop": "循环",
  "web.dmi.hotspot": "热点",
  "web.dmi.rewind": "往返播放",
  "web.dmi.movement": "移动状态",
  "web.dmi.addFrame": "+ 加帧",
  "web.dmi.dupFrame": "复制帧",
  "web.dmi.delFrame": "删帧",
  "web.dmi.colorPalette": "颜色与调色板",
  "web.dmi.sheetColors": "当前图集色盘",
  "web.dmi.stateCount": "{count} 个状态",
  "web.dmi.sheetDims": "{w}×{h}（图集 {sw}×{sh}）",
  "web.dmi.defaultEmptyState": "（默认空状态）",
  "web.dmi.delayTip": "帧延迟（单位 0.1 秒，1 = 100ms）",
  "web.dmi.dirS": "南",
  "web.dmi.dirN": "北",
  "web.dmi.dirE": "东",
  "web.dmi.dirW": "西",
  "web.dmi.dirSE": "东南",
  "web.dmi.dirSW": "西南",
  "web.dmi.dirNE": "东北",
  "web.dmi.dirNW": "西北",

  // DMM 预览 Webview 界面
  "web.dmm.loading": "正在加载地图与图标...",
  "web.dmm.openRaw": "打开源码 .dmm",
  "web.dmm.zoom": "缩放",
  "web.dmm.fit": "适应窗口",
  "web.dmm.reset1x": "100%",
  "web.dmm.panMode": "抓手平移",
  "web.dmm.panHint": "滚轮缩放 · 右键/中键或按住空格拖拽平移 · 左键点击检视地格",
  "web.dmm.layerArea": "区域",
  "web.dmm.layerTurf": "地格",
  "web.dmm.layerObj": "物体",
  "web.dmm.layerMob": "生物",
  "web.dmm.layerHelper": "辅助标记",
  "web.dmm.layerGrid": "网格",
  "web.dmm.minimap": "小地图",
  "web.dmm.spritesProgress": "图集加载: {loaded}/{total}",
  "web.dmm.spritesReady": "已加载 {total} 个 DMI",
  "web.dmm.noDme": "未索引 .dme（颜色回退模式）",
  "web.dmm.openDmi": "编辑 DMI",
  "web.dmm.searchTitle": "在地图中搜索预设",
  "web.dmm.searchBtn": "搜索",
  "web.dmm.clearSearch": "清除",
  "web.dmm.legend": "图例",
  "web.dmm.clickHint": "点击地图上的任意地格，即可查看该格的完整精灵图标、预设栈与变量覆盖。",
  "web.dmm.counts": "{turfs} 地格 · {objs} 物品 · {mobs} 生物",
  "web.dmm.tileHeader": "坐标 ({x}, {y}, {z}) · 键={key}",
  "web.dmm.gotoTip": "点击跳转到 DM 源码定义",
  "web.dmm.searchHeader": "搜索 '{query}': 共 {count} 处匹配",
  "web.dmm.errorPrefix": "错误: ",
  "toolchain.downloadBtn": "自动下载工具链",
  "toolchain.selectBtn": "手动选择程序...",
  "toolchain.downloading": "正在下载 DMRun 工具链 ({platform})...",
  "toolchain.downloaded": "DMRun 工具链已安装至 {dir}，正在重启语言服务器...",
  "toolchain.downloadFailed": "下载 DMRun 工具链失败: {error}",
  "toolchain.unsupported": "当前平台 ({platform}) 暂无预编译 DMRun 工具链。请使用 `cargo build --release -p dmrun-lsp` 编译或设置 `dmrun.lspPath`。",

  // 控制中心侧边栏与 .dme 选择
  "dme.selectPlaceholder": "选择当前工作区使用的主 .dme 工程（LSP / 启动 / 调试共用）",
  "panel.noDme": "未检测到 .dme",
  "panel.none": "无",
  "panel.autoTag": "自动",
  "panel.lspRunning": "运行中",
  "panel.lspStarting": "启动中...",
  "panel.lspStopped": "已停止",
  "panel.lspMissing": "未安装",
  "panel.secActions": "一键操作",
  "panel.actRunWorld": "一键启动世界 (热重载)",
  "panel.actRunWorldTip": "以 --lenient --hot-reload 及当前宏定义启动 DMRun 服务器，就绪后自动在浏览器打开 Web 端",
  "panel.actOpenWebClient": "打开 Web 客户端",
  "panel.actOpenWebClientTip": "在浏览器中打开当前运行的世界（默认外部浏览器，支持完整 WebGPU/WebGL2；可在设置中改内置）",
  "panel.browserExternal": "外部浏览器",
  "panel.browserBuiltin": "内置浏览器",
  "panel.actDebugWorld": "调试世界 (F5)",
  "panel.actDebugWorldTip": "启动 DMRun DAP 断点调试会话",
  "panel.actHotReload": "触发服务器热重载",
  "panel.actOpenStudio": "打开 DMRun Studio",
  "panel.actPreviewDmm": "预览 DMM 地图",
  "panel.actPreviewDmmTip": "打开完整图标交互式 DMM 地图视图",
  "panel.actCreateDmi": "新建 DMI 精灵图集",
  "panel.actCreateDmiTip": "创建新的 .dmi 文件并打开内置像素编辑器",
  "panel.secEnv": "工程与工具链",
  "panel.envDme": "当前 .dme",
  "panel.envDefines": "编译宏 (-D)",
  "panel.envDefinesTip": "预处理宏定义（SS13/TG 代码库默认自动注入 -D CBT）。点击打开设置。",
  "panel.envLsp": "语言服务器",
  "panel.envLspRestartTip": "点击重启 dmrun-lsp",
  "panel.envLspDownloadTip": "点击下载预编译 DMRun 工具链",
  "panel.actRestartLsp": "重启语言服务器",
  "panel.actDownloadToolchain": "下载 / 更新工具链",
  "panel.actSettings": "打开 DMRun 设置",
  "panel.envWorldPort": "世界端口",
  "panel.envStudioPort": "Studio 端口",
  "panel.envPortTip": "点击自由修改端口号（如 8888）或完整地址",
  "panel.envRuntime": "引擎运行时 (dmrun)",
  "panel.runtimeReady": "已就绪",
  "panel.envRuntimeReadyTip": "已找到 dmrun 服务器程序，点击可调整路径",
  "panel.envRuntimeDownloadTip": "点击自动下载预编译 DMRun 服务器运行时（无需本地仓库）",
  "panel.actDownloadRuntime": "下载 / 更新引擎运行时 (dmrun)",
  "port.worldTitle": "设置 DMRun 世界服务器端口 / 地址",
  "port.studioTitle": "设置 DMRun Studio 端口 / 地址",
  "port.prompt": "输入新端口号（如 8888）或完整 URL（当前：{current}）",
  "port.invalid": "端口或地址格式无效，请输入 1–65535 之间的端口或 http(s):// 地址。",
  "port.updated": "DMRun 服务地址已更新为 {url}。",
  "runtime.downloadBtn": "自动下载 DMRun 运行时",
  "runtime.downloading": "正在下载 DMRun 引擎运行时 ({platform})...",
  "runtime.downloaded": "DMRun 引擎运行时已安装至 {file}。",
  "runtime.downloadFailed": "下载 DMRun 运行时失败: {error}",
  "runtime.unsupported": "当前平台 ({platform}) 暂无预编译 DMRun 运行时，请手动设置 `dmrun.binPath` 或从源码编译。",
  "webClient.waiting": "正在启动 {label}，就绪后将自动打开 {url}...",
  "webClient.notResponding": "DMRun 世界服务器在 {url} 尚未响应。",
  "webClient.launchBtn": "立即启动世界",
  "webClient.openAnywayBtn": "仍然打开"
};

const LOCALE_TABLES: Record<Locale, Record<MessageKey, string>> = {
  en: MESSAGES_EN,
  "zh-cn": MESSAGES_ZH_CN,
  "zh-tw": MESSAGES_ZH_TW,
  ja: MESSAGES_JA,
  ko: MESSAGES_KO,
  ru: MESSAGES_RU,
  es: MESSAGES_ES,
  "pt-br": MESSAGES_PT_BR
};

function matchLocaleTag(raw: string): Locale | null {
  const tag = raw.trim().toLowerCase().replace(/_/g, "-");
  if (!tag || tag === "auto") {
    return null;
  }
  if (tag === "zh-tw" || tag === "zh-hk" || tag === "zh-mo" || tag === "zh-hant" || tag.startsWith("zh-hant-")) {
    return "zh-tw";
  }
  if (tag === "zh" || tag === "zh-cn" || tag === "zh-sg" || tag === "zh-hans" || tag.startsWith("zh-")) {
    return "zh-cn";
  }
  if (tag === "ja" || tag.startsWith("ja-")) {
    return "ja";
  }
  if (tag === "ko" || tag.startsWith("ko-")) {
    return "ko";
  }
  if (tag === "ru" || tag.startsWith("ru-")) {
    return "ru";
  }
  if (tag === "es" || tag.startsWith("es-")) {
    return "es";
  }
  if (tag === "pt" || tag === "pt-br" || tag.startsWith("pt-")) {
    return "pt-br";
  }
  if (tag === "en" || tag.startsWith("en-")) {
    return "en";
  }
  return null;
}

export function resolveLocale(setting?: string, envLang?: string): Locale {
  return (
    matchLocaleTag(setting ?? "") ??
    matchLocaleTag(envLang ?? vscode.env?.language ?? "en") ??
    "en"
  );
}

export function getActiveLocale(): Locale {
  const cfg = vscode.workspace?.getConfiguration?.("dmrun");
  const pref = cfg?.get<string>("language", "auto");
  return resolveLocale(pref, vscode.env?.language);
}

export function t(
  key: MessageKey,
  vars?: Record<string, string | number>,
  localeOverride?: Locale
): string {
  const locale = localeOverride ?? getActiveLocale();
  const table = LOCALE_TABLES[locale] ?? MESSAGES_EN;
  let text: string = table[key] ?? MESSAGES_EN[key] ?? key;
  if (vars) {
    for (const [k, v] of Object.entries(vars)) {
      text = text.replace(new RegExp(`\\{${k}\\}`, "g"), String(v));
    }
  }
  return text;
}

export function getWebviewMessages(
  prefix: "web.dmi." | "web.dmm.",
  localeOverride?: Locale
): Record<string, string> {
  const locale = localeOverride ?? getActiveLocale();
  const table = LOCALE_TABLES[locale] ?? MESSAGES_EN;
  const out: Record<string, string> = {};
  for (const key of Object.keys(MESSAGES_EN) as MessageKey[]) {
    if (key.startsWith(prefix)) {
      out[key.slice(prefix.length)] = table[key];
    }
  }
  return out;
}
