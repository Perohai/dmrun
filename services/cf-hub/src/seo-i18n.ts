// 7-Language Localization & hreflang Routing for DMRun Edge SSR SEO Pages.
// Matches client/src/i18n-locales.ts exactly: zh-Hans, zh-Hant, en, ja, ko, ru, es.

export type SeoLocale = "zh-Hans" | "zh-Hant" | "en" | "ja" | "ko" | "ru" | "es";

export interface SeoLocaleMeta {
  readonly code: SeoLocale;
  readonly slug: string;
  readonly hreflang: string;
  readonly nativeName: string;
  readonly shortCode: string;
}

export const SEO_LOCALES: readonly SeoLocaleMeta[] = [
  { code: "zh-Hans", slug: "zh-hans", hreflang: "zh-Hans", nativeName: "简体中文", shortCode: "简中" },
  { code: "zh-Hant", slug: "zh-hant", hreflang: "zh-Hant", nativeName: "繁體中文", shortCode: "繁中" },
  { code: "en", slug: "en", hreflang: "en", nativeName: "English", shortCode: "EN" },
  { code: "ja", slug: "ja", hreflang: "ja", nativeName: "日本語", shortCode: "日本語" },
  { code: "ko", slug: "ko", hreflang: "ko", nativeName: "한국어", shortCode: "한국어" },
  { code: "ru", slug: "ru", hreflang: "ru", nativeName: "Русский", shortCode: "RU" },
  { code: "es", slug: "es", hreflang: "es", nativeName: "Español", shortCode: "ES" },
];

const SLUG_TO_LOCALE: Readonly<Record<string, SeoLocale>> = {
  "zh-hans": "zh-Hans",
  "zh-hant": "zh-Hant",
  en: "en",
  ja: "ja",
  ko: "ko",
  ru: "ru",
  es: "es",
};

export function seoLocaleMeta(locale: SeoLocale): SeoLocaleMeta {
  return SEO_LOCALES.find((l) => l.code === locale) ?? SEO_LOCALES[2]!;
}

export function normalizeSeoLocale(raw: string | null | undefined, fallback: SeoLocale = "en"): SeoLocale {
  if (!raw || typeof raw !== "string") return fallback;
  const norm = raw.trim().toLowerCase().replace(/_/g, "-");
  if (!norm) return fallback;
  if (
    norm === "zh-hant" ||
    norm === "zh-tw" ||
    norm === "zh-hk" ||
    norm === "zh-mo" ||
    norm.startsWith("zh-hant-")
  ) {
    return "zh-Hant";
  }
  if (norm === "zh" || norm === "zh-hans" || norm === "zh-cn" || norm === "zh-sg" || norm.startsWith("zh-")) {
    return "zh-Hans";
  }
  if (norm === "en" || norm.startsWith("en-")) return "en";
  if (norm === "ja" || norm.startsWith("ja-") || norm === "jp") return "ja";
  if (norm === "ko" || norm.startsWith("ko-") || norm === "kr") return "ko";
  if (norm === "ru" || norm.startsWith("ru-")) return "ru";
  if (norm === "es" || norm.startsWith("es-")) return "es";
  return fallback;
}

export interface ParsedLocaleRoute {
  explicitLocale: SeoLocale | null;
  redirectToSlug: string | null;
  basePath: string;
}

/**
 * Extract an optional `/<locale-slug>` prefix from a URL pathname.
 * Recognizes `/zh-hans/...`, `/zh-hant/...`, `/en/...`, `/ja/...`, `/ko/...`, `/ru/...`, `/es/...`
 * and marks `/zh/...` or `/zh-cn/...` for 301 normalization to `/zh-hans/...`.
 */
export function extractSeoLocaleRoute(pathname: string): ParsedLocaleRoute {
  const match = /^\/([a-zA-Z]{2}(?:-[a-zA-Z]{2,4})?)(\/.*|$)/.exec(pathname);
  if (!match) {
    return { explicitLocale: null, redirectToSlug: null, basePath: pathname };
  }
  const seg = match[1]!.toLowerCase();
  const rest = match[2] || "/";
  const mapped = SLUG_TO_LOCALE[seg];
  if (mapped) {
    return { explicitLocale: mapped, redirectToSlug: null, basePath: rest === "" ? "/" : rest };
  }
  if (seg === "zh" || seg === "zh-cn" || seg === "zh-sg") {
    return { explicitLocale: "zh-Hans", redirectToSlug: "zh-hans", basePath: rest === "" ? "/" : rest };
  }
  if (seg === "zh-tw" || seg === "zh-hk") {
    return { explicitLocale: "zh-Hant", redirectToSlug: "zh-hant", basePath: rest === "" ? "/" : rest };
  }
  return { explicitLocale: null, redirectToSlug: null, basePath: pathname };
}

export function detectSeoLocale(request: Request, explicitLocale: SeoLocale | null): SeoLocale {
  if (explicitLocale) return explicitLocale;
  const url = new URL(request.url);
  const queryLang = url.searchParams.get("lang");
  if (queryLang) {
    return normalizeSeoLocale(queryLang, "en");
  }
  const accept = request.headers.get("Accept-Language");
  if (!accept) return "en";
  const parts = accept
    .split(",")
    .map((part) => {
      const [tagPart, ...params] = part.trim().split(";");
      let q = 1;
      for (const p of params) {
        const kv = p.trim().split("=");
        if (kv[0] === "q" && kv[1]) {
          const parsed = Number.parseFloat(kv[1]);
          if (Number.isFinite(parsed)) q = parsed;
        }
      }
      return { tag: (tagPart || "").trim(), q };
    })
    .filter((item) => item.tag.length > 0 && item.q > 0)
    .sort((a, b) => b.q - a.q);

  for (const item of parts) {
    const tag = item.tag.toLowerCase();
    if (tag === "*") return "en";
    const resolved = normalizeSeoLocale(tag, "en");
    if (
      resolved !== "en" ||
      tag === "en" ||
      tag.startsWith("en-")
    ) {
      return resolved;
    }
  }
  return "en";
}

export function localizedHref(basePath: string, explicitLocale: SeoLocale | null, targetLocale?: SeoLocale): string {
  const clean = basePath.startsWith("/") ? basePath : `/${basePath}`;
  const loc = targetLocale ?? explicitLocale;
  if (!loc) return clean;
  const slug = seoLocaleMeta(loc).slug;
  return clean === "/" ? `/${slug}/` : `/${slug}${clean}`;
}

export interface SeoDict {
  navLauncher: string;
  navServers: string;
  navGames: string;
  navDownload: string;
  navChangelog: string;
  navMirrors: string;
  themeToggle: string;
  langLabel: string;
  openWebLauncher: string;
  downloadClient: string;
  browseGames: string;
  allServers: string;
  playInBrowser: string;
  serverDetails: string;
  connect: string;
  latestBadge: string;
  onlineBadge: string;
  offlineBadge: string;
  playersWord: string;
  serversWord: string;
  colServer: string;
  colPlayers: string;
  colCodebase: string;
  colJoin: string;
  footerNotice: string;
  // Servers page
  serversTitle: string;
  serversH1: string;
  serversLead: string;
  serversNativeHeading: string;
  serversHubHeading: string;
  serversHubLead: string;
  serversEmptyNative: string;
  serversEmptyHub: string;
  statLiveSfw: string;
  statPlayersOnline: string;
  statNativeWorlds: string;
  statHubWorlds: string;
  // Server detail
  serverNotFoundTitle: string;
  serverNotFoundH1: string;
  serverNotFoundLead: string;
  serverAddressLabel: string;
  serverLastSeenLabel: string;
  // Games
  gamesTitle: string;
  gamesH1: string;
  gamesLead: string;
  gamesSearchPlaceholder: string;
  gamesSearchBtn: string;
  gamesFeaturedHeading: string;
  gamesSs13Desc: string;
  gamesSs13Btn: string;
  gamesNativeTitle: string;
  gamesNativeDesc: string;
  gamesNativeBtn: string;
  gameInvalidTitle: string;
  gameInvalidH1: string;
  gameInvalidLead: string;
  gameBackBtn: string;
  gameOnlineHeading: string;
  // Download
  downloadTitle: string;
  downloadH1: string;
  downloadLead: string;
  downloadBrowserBtn: string;
  downloadInstallersHeading: string;
  downloadGlobalBtn: string;
  downloadChinaBtn: string;
  downloadWhatsNewHeading: string;
  downloadViewAllChangelog: string;
  downloadToolingHeading: string;
  downloadVscodeDesc: string;
  downloadMcpDesc: string;
  downloadLatestLabel: string;
  downloadReleasedLabel: string;
  downloadLicenseLabel: string;
  downloadEmpty: string;
  // Changelog
  changelogTitle: string;
  changelogH1: string;
  changelogLead: string;
  changelogRecentHeading: string;
  changelogFilterAll: string;
  changelogFilterClient: string;
  changelogFilterTooling: string;
  changelogKindClient: string;
  changelogKindTooling: string;
  changelogReadDetails: string;
  changelogAllReleasesBtn: string;
  changelogPrevPage: string;
  changelogNextPage: string;
  changelogPageInfo: string;
  changelogBackToList: string;
  changelogPrevRelease: string;
  changelogNextRelease: string;
  changelogAssetsHeading: string;
  changelogNotFoundTitle: string;
  changelogNotFoundH1: string;
  changelogNotFoundLead: string;
  // Mirrors
  mirrorsTitle: string;
  mirrorsH1: string;
  mirrorsLead: string;
  mirrorsNodesHeading: string;
  mirrorsPrimaryTitle: string;
  mirrorsPrimaryDesc: string;
  mirrorsPrimaryBadge: string;
  mirrorsVerifiedBadge: string;
  mirrorsRegionLabel: string;
  mirrorsOpenMirrorBtn: string;
  mirrorsOpenPrimaryBtn: string;
  mirrorsHostBtn: string;
}

const EN: SeoDict = {
  navLauncher: "Launcher",
  navServers: "Servers",
  navGames: "Games",
  navDownload: "Download",
  navChangelog: "Changelog",
  navMirrors: "Mirrors",
  themeToggle: "Toggle light / dark theme",
  langLabel: "Language",
  openWebLauncher: "Open Web Launcher",
  downloadClient: "Download Client",
  browseGames: "Browse Games",
  allServers: "All Servers",
  playInBrowser: "Play in Browser",
  serverDetails: "Details",
  connect: "Connect",
  latestBadge: "Latest",
  onlineBadge: "Online",
  offlineBadge: "Offline",
  playersWord: "players",
  serversWord: "servers",
  colServer: "Server",
  colPlayers: "Players",
  colCodebase: "Codebase",
  colJoin: "Join",
  footerNotice: "DMRun — Open-source Space Station 13 & DreamMaker engine, web client, and live directory. Independent project, not affiliated with BYOND.",
  serversTitle: "Live Space Station 13 (SS13) & DreamMaker Server List — DMRun",
  serversH1: "Live Space Station 13 & DreamMaker Servers",
  serversLead: "Real-time directory of DMRun native community worlds (zero-install browser & desktop) and public SFW Space Station 13 servers from the BYOND Hub.",
  serversNativeHeading: "DMRun Native Community Worlds",
  serversHubHeading: "Space Station 13 Hub Directory (SFW)",
  serversHubLead: "Public non-adult servers synced from Space Station 13. Connect via the DMRun Desktop Client or Web Launcher.",
  serversEmptyNative: "No DMRun native servers currently broadcasting.",
  serversEmptyHub: "No live public servers returned right now. Open the DMRun Web Launcher to refresh.",
  statLiveSfw: "live SFW servers",
  statPlayersOnline: "players online",
  statNativeWorlds: "DMRun native",
  statHubWorlds: "SS13 Hub",
  serverNotFoundTitle: "Server Not Found — DMRun",
  serverNotFoundH1: "Server Not Found",
  serverNotFoundLead: "No community server with that ID is currently registered in the DMRun directory.",
  serverAddressLabel: "Address",
  serverLastSeenLabel: "Last seen",
  gamesTitle: "DreamMaker & Space Station 13 Games Hub — DMRun",
  gamesH1: "DreamMaker & Space Station 13 Games",
  gamesLead: "Explore Space Station 13 worlds, DMRun native community realms, and live BYOND Hub games on Windows, Linux, and WebGPU/WebGL2 browsers.",
  gamesSearchPlaceholder: "Enter BYOND game path, e.g. Exadv1/SpaceStation13",
  gamesSearchBtn: "Browse Servers",
  gamesFeaturedHeading: "Featured Worlds",
  gamesSs13Desc: "The classic multiplayer sci-fi space station simulation and roleplay sandbox with dozens of active codebases (/tg/station, Goonstation, Monkestation, CM-SS13, NovaSector, and more).",
  gamesSs13Btn: "View Live SS13 Servers",
  gamesNativeTitle: "DMRun Native Community Worlds",
  gamesNativeDesc: "64-bit GPU-accelerated DreamMaker worlds with zero-install WebGPU/WebGL2 browser play, soft shadows, and full TGUI windows.",
  gamesNativeBtn: "Browse Native Directory",
  gameInvalidTitle: "Invalid Game Path — DMRun",
  gameInvalidH1: "Invalid Game Path",
  gameInvalidLead: "Expected a valid BYOND Hub game path such as Exadv1/SpaceStation13.",
  gameBackBtn: "Back to Games",
  gameOnlineHeading: "Online SFW Servers",
  downloadTitle: "Download DMRun — Space Station 13 & DreamMaker Client (Windows & Linux)",
  downloadH1: "Download DMRun Client & Engine",
  downloadLead: "Free, MIT open-source 64-bit Space Station 13 & DreamMaker client for Windows and Linux — featuring Vulkan/DX12 GPU rendering, soft shadows, built-in replays, and zero-install WebGPU play.",
  downloadBrowserBtn: "Play in Browser (Zero Install)",
  downloadInstallersHeading: "Desktop Installers",
  downloadGlobalBtn: "Download (Global)",
  downloadChinaBtn: "China Mirror",
  downloadWhatsNewHeading: "What's New",
  downloadViewAllChangelog: "Full Changelog & Release History",
  downloadToolingHeading: "Editor Extensions & AI Assistants",
  downloadVscodeDesc: "DreamMaker language intelligence, live debugging, built-in map viewer, and sprite pixel editor.",
  downloadMcpDesc: "Install DMRun's Antigravity plugin with automatic updates or connect any MCP coding assistant.",
  downloadLatestLabel: "Latest",
  downloadReleasedLabel: "Released",
  downloadLicenseLabel: "License",
  downloadEmpty: "Direct installers are available on GitHub Releases or inside the DMRun Web Launcher.",
  changelogTitle: "DMRun Changelog & Release Notes — Space Station 13 Engine",
  changelogH1: "Changelog & Release Notes",
  changelogLead: "Complete update history for the DMRun 64-bit engine, native desktop & WebGPU clients, BYOND 516 compatibility, and developer extensions.",
  changelogRecentHeading: "Releases",
  changelogFilterAll: "All Releases",
  changelogFilterClient: "Client & Engine",
  changelogFilterTooling: "IDE & MCP",
  changelogKindClient: "Client & Engine",
  changelogKindTooling: "IDE & MCP",
  changelogReadDetails: "Release Page",
  changelogAllReleasesBtn: "GitHub Releases",
  changelogPrevPage: "Newer Releases",
  changelogNextPage: "Older Releases",
  changelogPageInfo: "Page",
  changelogBackToList: "All Releases",
  changelogPrevRelease: "Newer",
  changelogNextRelease: "Older",
  changelogAssetsHeading: "Downloads for this release",
  changelogNotFoundTitle: "Release Not Found — DMRun Changelog",
  changelogNotFoundH1: "Release Not Found",
  changelogNotFoundLead: "The requested DMRun release tag was not found.",
  mirrorsTitle: "DMRun Global & Regional Mirrors",
  mirrorsH1: "Global & Regional Mirrors",
  mirrorsLead: "Cryptographically verified community mirrors accelerate Web Launcher access, live server discovery, and desktop client downloads.",
  mirrorsNodesHeading: "Verified Nodes",
  mirrorsPrimaryTitle: "DMRun Primary Hub (Global)",
  mirrorsPrimaryDesc: "Official Cloudflare edge hub, Web Launcher, live server directory, and release distribution.",
  mirrorsPrimaryBadge: "Primary",
  mirrorsVerifiedBadge: "Verified",
  mirrorsRegionLabel: "Region",
  mirrorsOpenMirrorBtn: "Open Mirror Launcher",
  mirrorsOpenPrimaryBtn: "Primary Hub (dmrun.org)",
  mirrorsHostBtn: "Host a Mirror",
};

const ZH_HANS: SeoDict = {
  navLauncher: "启动器",
  navServers: "服务器",
  navGames: "游戏大厅",
  navDownload: "客户端下载",
  navChangelog: "更新日志",
  navMirrors: "镜像节点",
  themeToggle: "切换浅色 / 深色主题",
  langLabel: "切换语言",
  openWebLauncher: "打开网页启动器",
  downloadClient: "下载桌面客户端",
  browseGames: "浏览游戏大厅",
  allServers: "全部服务器",
  playInBrowser: "网页直玩",
  serverDetails: "站点详情",
  connect: "直连",
  latestBadge: "最新版",
  onlineBadge: "在线",
  offlineBadge: "离线",
  playersWord: "名玩家",
  serversWord: "个服务器",
  colServer: "服务器",
  colPlayers: "在线人数",
  colCodebase: "代码库",
  colJoin: "连接",
  footerNotice: "DMRun — 开源 Space Station 13 / DreamMaker 64 位引擎、网页客户端与社区服务器目录。独立开源项目，与 BYOND 无隶属关系。",
  serversTitle: "Space Station 13 (SS13) 与 DreamMaker 实时服务器列表 — DMRun",
  serversH1: "实时 SS13 / DreamMaker 服务器目录",
  serversLead: "实时汇聚 DMRun 原生社区世界（支持免安装网页直玩与原生桌面端）及 BYOND Hub 公开非成人 Space Station 13 服务器。",
  serversNativeHeading: "DMRun 原生社区服务器",
  serversHubHeading: "Space Station 13 公共大厅（非成人）",
  serversHubLead: "同步自 Space Station 13 公共大厅的实时非成人服务器，可通过 DMRun 桌面客户端或启动器直连。",
  serversEmptyNative: "当前暂无广播中的 DMRun 原生服务器。",
  serversEmptyHub: "暂未拉取到公开服务器列表，请打开 DMRun 启动器刷新。",
  statLiveSfw: "个在线公开服",
  statPlayersOnline: "名在线玩家",
  statNativeWorlds: "个 DMRun 原生服",
  statHubWorlds: "个 SS13 大厅服",
  serverNotFoundTitle: "未找到服务器 — DMRun",
  serverNotFoundH1: "未找到该服务器",
  serverNotFoundLead: "DMRun 社区目录中当前没有该 ID 对应的服务器。",
  serverAddressLabel: "服务器地址",
  serverLastSeenLabel: "最近在线",
  gamesTitle: "DreamMaker 与 Space Station 13 游戏目录 — DMRun",
  gamesH1: "DreamMaker 与 SS13 游戏大厅",
  gamesLead: "探索 Space Station 13、DMRun 原生社区世界以及 BYOND Hub 活跃游戏，支持 Windows、Linux 与 WebGPU/WebGL2 浏览器直玩。",
  gamesSearchPlaceholder: "输入 BYOND 游戏路径，例如 Exadv1/SpaceStation13",
  gamesSearchBtn: "查看在线服",
  gamesFeaturedHeading: "精选游戏与世界",
  gamesSs13Desc: "经典多人科幻空间站模拟与角色扮演沙盒，涵盖 /tg/station、Goonstation、Monkestation、CM-SS13、NovaSector 等数十个活跃代码库。",
  gamesSs13Btn: "查看 SS13 实时服务器",
  gamesNativeTitle: "DMRun 原生社区世界",
  gamesNativeDesc: "基于 64 位 Rust 引擎与 GPU 渲染的现代 DreamMaker 世界，支持免安装网页游玩、柔和光影与完整 TGUI 窗口。",
  gamesNativeBtn: "浏览原生社区目录",
  gameInvalidTitle: "游戏路径无效 — DMRun",
  gameInvalidH1: "无效的游戏路径",
  gameInvalidLead: "请输入有效的 BYOND Hub 游戏路径，例如 Exadv1/SpaceStation13。",
  gameBackBtn: "返回游戏目录",
  gameOnlineHeading: "在线公开服务器（非成人）",
  downloadTitle: "下载 DMRun 客户端与引擎 — Space Station 13 / DreamMaker (Windows & Linux)",
  downloadH1: "下载 DMRun 桌面客户端与引擎",
  downloadLead: "免费开源（MIT）的 64 位 Space Station 13 / DreamMaker 现代客户端，支持 Vulkan / DX12 硬件加速、柔和阴影、内置回放与免安装网页畅玩。",
  downloadBrowserBtn: "网页免安装直玩",
  downloadInstallersHeading: "桌面端安装包",
  downloadGlobalBtn: "全球线路下载",
  downloadChinaBtn: "国内加速镜像",
  downloadWhatsNewHeading: "最新版本亮点",
  downloadViewAllChangelog: "查看全部历史更新日志",
  downloadToolingHeading: "编辑器扩展与 AI 编程助手",
  downloadVscodeDesc: "提供 DreamMaker 代码智能补全、断点调试、内置地图浏览器与像素精灵编辑器。",
  downloadMcpDesc: "一行安装带自动更新的 Antigravity 插件，或直接接入任意支持 MCP 的 AI 编程助手。",
  downloadLatestLabel: "最新版本",
  downloadReleasedLabel: "发布日期",
  downloadLicenseLabel: "开源协议",
  downloadEmpty: "可通过 GitHub Releases 或 DMRun 启动器直接获取安装包。",
  changelogTitle: "DMRun 更新日志与版本历史 — Space Station 13 现代引擎",
  changelogH1: "更新日志与版本历史",
  changelogLead: "完整记录 DMRun 64 位服务端引擎、原生 GPU 桌面端、网页客户端、BYOND 516 协议兼容与编辑器扩展的每一版更新。",
  changelogRecentHeading: "发布版本",
  changelogFilterAll: "全部版本",
  changelogFilterClient: "客户端与引擎",
  changelogFilterTooling: "IDE 与 MCP 插件",
  changelogKindClient: "客户端与引擎",
  changelogKindTooling: "IDE 与 MCP",
  changelogReadDetails: "版本详情",
  changelogAllReleasesBtn: "GitHub Releases",
  changelogPrevPage: "上一页（更新）",
  changelogNextPage: "下一页（更早）",
  changelogPageInfo: "页码",
  changelogBackToList: "返回全部更新日志",
  changelogPrevRelease: "更新版本",
  changelogNextRelease: "更早版本",
  changelogAssetsHeading: "本版本下载文件",
  changelogNotFoundTitle: "未找到该版本 — DMRun 更新日志",
  changelogNotFoundH1: "未找到该版本",
  changelogNotFoundLead: "未找到对应的 DMRun 发布版本号。",
  mirrorsTitle: "DMRun 全球与国内加速镜像站列表",
  mirrorsH1: "全球与区域加速镜像节点",
  mirrorsLead: "经 Ed25519 公钥校验的社区边缘镜像节点，为国内与海外玩家加速网页启动器访问、服务器目录拉取与客户端下载。",
  mirrorsNodesHeading: "已验签在线节点",
  mirrorsPrimaryTitle: "DMRun 全球主站（Primary Hub）",
  mirrorsPrimaryDesc: "官方 Cloudflare 全球边缘节点，提供启动器、实时目录与发布分发。",
  mirrorsPrimaryBadge: "主站",
  mirrorsVerifiedBadge: "已验签",
  mirrorsRegionLabel: "区域",
  mirrorsOpenMirrorBtn: "打开此镜像启动器",
  mirrorsOpenPrimaryBtn: "访问主站 (dmrun.org)",
  mirrorsHostBtn: "搭建社区镜像",
};

const ZH_HANT: SeoDict = {
  ...ZH_HANS,
  navLauncher: "啟動器",
  navServers: "伺服器",
  navGames: "遊戲大廳",
  navDownload: "客戶端下載",
  navChangelog: "更新日誌",
  navMirrors: "鏡像節點",
  themeToggle: "切換淺色 / 深色主題",
  langLabel: "切換語言",
  openWebLauncher: "開啟網頁啟動器",
  downloadClient: "下載桌面客戶端",
  browseGames: "瀏覽遊戲大廳",
  allServers: "全部伺服器",
  playInBrowser: "網頁直玩",
  serverDetails: "站點詳情",
  connect: "直連",
  latestBadge: "最新版",
  onlineBadge: "在線",
  offlineBadge: "離線",
  playersWord: "名玩家",
  serversWord: "個伺服器",
  colServer: "伺服器",
  colPlayers: "在線人數",
  colCodebase: "程式碼庫",
  colJoin: "連線",
  footerNotice: "DMRun — 開源 Space Station 13 / DreamMaker 64 位元引擎、網頁客戶端與社群伺服器目錄。獨立開源專案，與 BYOND 無隸屬關係。",
  serversTitle: "Space Station 13 (SS13) 與 DreamMaker 即時伺服器列表 — DMRun",
  serversH1: "即時 SS13 / DreamMaker 伺服器目錄",
  serversLead: "即時匯聚 DMRun 原生社群世界（免安裝網頁直玩與桌面端）與 BYOND Hub 公開非成人 Space Station 13 伺服器。",
  serversNativeHeading: "DMRun 原生社群伺服器",
  serversHubHeading: "Space Station 13 公共大廳（非成人）",
  gamesTitle: "DreamMaker 與 Space Station 13 遊戲目錄 — DMRun",
  gamesH1: "DreamMaker 與 SS13 遊戲大廳",
  downloadTitle: "下載 DMRun 客戶端與引擎 — Space Station 13 / DreamMaker",
  downloadH1: "下載 DMRun 桌面客戶端與引擎",
  downloadBrowserBtn: "網頁免安裝直玩",
  downloadInstallersHeading: "桌面端安裝包",
  downloadGlobalBtn: "全球線路下載",
  downloadChinaBtn: "區域加速鏡像",
  downloadWhatsNewHeading: "最新版本亮點",
  downloadViewAllChangelog: "查看全部歷史更新日誌",
  changelogTitle: "DMRun 更新日誌與版本歷史 — Space Station 13 現代引擎",
  changelogH1: "更新日誌與版本歷史",
  changelogLead: "完整記錄 DMRun 64 位元引擎、原生桌面端、網頁客戶端、BYOND 516 相容與開發者擴充功能的每次更新。",
  changelogRecentHeading: "發布版本",
  changelogFilterAll: "全部版本",
  changelogFilterClient: "客戶端與引擎",
  changelogFilterTooling: "IDE 與 MCP 外掛",
  changelogKindClient: "客戶端與引擎",
  changelogKindTooling: "IDE 與 MCP",
  changelogReadDetails: "版本詳情",
  changelogPrevPage: "上一頁（更新）",
  changelogNextPage: "下一頁（更早）",
  changelogPageInfo: "頁碼",
  changelogBackToList: "返回全部更新日誌",
  changelogPrevRelease: "更新版本",
  changelogNextRelease: "更早版本",
  changelogAssetsHeading: "本版本下載檔案",
  mirrorsTitle: "DMRun 全球與區域加速鏡像站",
  mirrorsH1: "全球與區域加速鏡像節點",
  mirrorsNodesHeading: "已驗證在線節點",
  mirrorsPrimaryTitle: "DMRun 全球主站（Primary Hub）",
  mirrorsPrimaryBadge: "主站",
  mirrorsVerifiedBadge: "已驗證",
  mirrorsRegionLabel: "區域",
  mirrorsOpenMirrorBtn: "開啟此鏡像啟動器",
  mirrorsHostBtn: "架設社群鏡像",
};

const JA: SeoDict = {
  ...EN,
  navLauncher: "ランチャー",
  navServers: "サーバー",
  navGames: "ゲーム",
  navDownload: "ダウンロード",
  navChangelog: "更新履歴",
  navMirrors: "ミラー",
  themeToggle: "ライト / ダーク切替",
  langLabel: "言語",
  openWebLauncher: "Web ランチャーを開く",
  downloadClient: "デスクトップ版をダウンロード",
  browseGames: "ゲーム一覧",
  allServers: "すべてのサーバー",
  playInBrowser: "ブラウザでプレイ",
  serverDetails: "詳細",
  connect: "接続",
  latestBadge: "最新",
  onlineBadge: "オンライン",
  offlineBadge: "オフライン",
  playersWord: "人",
  serversWord: "サーバー",
  colServer: "サーバー",
  colPlayers: "プレイヤー",
  colCodebase: "コードベース",
  colJoin: "参加",
  footerNotice: "DMRun — オープンソースの Space Station 13 / DreamMaker 64ビットエンジン・Webクライアント・サーバーディレクトリ。BYOND とは無関係の独立プロジェクトです。",
  serversTitle: "Space Station 13 (SS13) & DreamMaker ライブサーバー一覧 — DMRun",
  serversH1: "Space Station 13 & DreamMaker サーバー一覧",
  serversLead: "インストール不要のブラウザ版・デスクトップ版に対応した DMRun コミュニティサーバーと、BYOND Hub 公開 SFW サーバーをリアルタイム表示します。",
  serversNativeHeading: "DMRun ネイティブサーバー",
  serversHubHeading: "Space Station 13 ハブ一覧 (SFW)",
  gamesTitle: "DreamMaker & Space Station 13 ゲーム一覧 — DMRun",
  gamesH1: "DreamMaker & Space Station 13 ゲームハブ",
  gamesSearchPlaceholder: "BYOND ゲームパスを入力（例: Exadv1/SpaceStation13）",
  gamesSearchBtn: "サーバーを表示",
  downloadTitle: "DMRun ダウンロード — Space Station 13 & DreamMaker クライアント",
  downloadH1: "DMRun クライアント & エンジンをダウンロード",
  downloadBrowserBtn: "ブラウザで今すぐプレイ",
  downloadInstallersHeading: "デスクトップ版インストーラー",
  downloadGlobalBtn: "グローバルダウンロード",
  downloadChinaBtn: "地域ミラー",
  downloadWhatsNewHeading: "最新バージョンの変更点",
  downloadViewAllChangelog: "すべての更新履歴を見る",
  changelogTitle: "DMRun 更新履歴・リリースノート — Space Station 13 エンジン",
  changelogH1: "更新履歴 & リリースノート",
  changelogLead: "DMRun 64ビットエンジン、ネイティブGPUクライアント、WebGPUクライアント、BYOND 516 互換性、開発ツールの全リリース履歴。",
  changelogRecentHeading: "リリース一覧",
  changelogFilterAll: "すべて",
  changelogFilterClient: "クライアント & エンジン",
  changelogFilterTooling: "IDE & MCP",
  changelogKindClient: "クライアント & エンジン",
  changelogKindTooling: "IDE & MCP",
  changelogReadDetails: "リリース詳細",
  changelogPrevPage: "新しいリリース",
  changelogNextPage: "過去のリリース",
  changelogPageInfo: "ページ",
  changelogBackToList: "更新履歴一覧へ",
  changelogPrevRelease: "新しい版",
  changelogNextRelease: "前の版",
  changelogAssetsHeading: "このバージョンのダウンロード",
  mirrorsTitle: "DMRun グローバル・地域ミラー一覧",
  mirrorsH1: "グローバル & 地域ミラーノード",
  mirrorsNodesHeading: "検証済みノード",
};

const KO: SeoDict = {
  ...EN,
  navLauncher: "런처",
  navServers: "서버",
  navGames: "게임",
  navDownload: "다운로드",
  navChangelog: "업데이트 내역",
  navMirrors: "미러",
  themeToggle: "라이트 / 다크 테마 전환",
  langLabel: "언어",
  openWebLauncher: "웹 런처 열기",
  downloadClient: "데스크톱 클라이언트 다운로드",
  browseGames: "게임 둘러보기",
  allServers: "전체 서버",
  playInBrowser: "브라우저에서 플레이",
  serverDetails: "상세 정보",
  connect: "접속",
  latestBadge: "최신",
  onlineBadge: "온라인",
  offlineBadge: "오프라인",
  playersWord: "명",
  serversWord: "개 서버",
  colServer: "서버",
  colPlayers: "접속자",
  colCodebase: "코드베이스",
  colJoin: "접속",
  footerNotice: "DMRun — 오픈소스 Space Station 13 / DreamMaker 64비트 엔진, 웹 클라이언트 및 서버 디렉터리. BYOND와 무관한 독립 프로젝트입니다.",
  serversTitle: "Space Station 13 (SS13) & DreamMaker 실시간 서버 목록 — DMRun",
  serversH1: "실시간 Space Station 13 & DreamMaker 서버 목록",
  serversLead: "브라우저 무설치 플레이를 지원하는 DMRun 커뮤니티 서버와 BYOND Hub 공개 SFW Space Station 13 서버를 실시간으로 확인하세요.",
  serversNativeHeading: "DMRun 네이티브 커뮤니티 서버",
  serversHubHeading: "Space Station 13 허브 목록 (SFW)",
  gamesTitle: "DreamMaker & Space Station 13 게임 디렉터리 — DMRun",
  gamesH1: "DreamMaker & Space Station 13 게임 허브",
  gamesSearchPlaceholder: "BYOND 게임 경로 입력 (예: Exadv1/SpaceStation13)",
  gamesSearchBtn: "서버 보기",
  downloadTitle: "DMRun 다운로드 — Space Station 13 & DreamMaker 클라이언트",
  downloadH1: "DMRun 클라이언트 & 엔진 다운로드",
  downloadBrowserBtn: "브라우저로 바로 플레이",
  downloadInstallersHeading: "데스크톱 설치 파일",
  downloadGlobalBtn: "글로벌 다운로드",
  downloadChinaBtn: "지역 미러",
  downloadWhatsNewHeading: "최신 버전 변경 사항",
  downloadViewAllChangelog: "전체 업데이트 내역 보기",
  changelogTitle: "DMRun 업데이트 내역 및 릴리스 노트 — Space Station 13 엔진",
  changelogH1: "업데이트 내역 & 릴리스 노트",
  changelogLead: "DMRun 64비트 엔진, GPU 데스크톱/웹 클라이언트, BYOND 516 호환성 및 개발자 확장의 전체 버전 기록.",
  changelogRecentHeading: "릴리스 목록",
  changelogFilterAll: "전체",
  changelogFilterClient: "클라이언트 & 엔진",
  changelogFilterTooling: "IDE & MCP",
  changelogKindClient: "클라이언트 & 엔진",
  changelogKindTooling: "IDE & MCP",
  changelogReadDetails: "릴리스 상세",
  changelogPrevPage: "최신 릴리스",
  changelogNextPage: "이전 릴리스",
  changelogPageInfo: "페이지",
  changelogBackToList: "전체 목록으로",
  changelogPrevRelease: "다음 버전",
  changelogNextRelease: "이전 버전",
  changelogAssetsHeading: "이 버전 다운로드",
  mirrorsTitle: "DMRun 글로벌 및 지역 미러",
  mirrorsH1: "글로벌 & 지역 미러 노드",
  mirrorsNodesHeading: "검증된 노드",
};

const RU: SeoDict = {
  ...EN,
  navLauncher: "Лаунчер",
  navServers: "Серверы",
  navGames: "Игры",
  navDownload: "Скачать",
  navChangelog: "Обновления",
  navMirrors: "Зеркала",
  themeToggle: "Светлая / тёмная тема",
  langLabel: "Язык",
  openWebLauncher: "Открыть веб-лаунчер",
  downloadClient: "Скачать клиент",
  browseGames: "Каталог игр",
  allServers: "Все серверы",
  playInBrowser: "Играть в браузере",
  serverDetails: "Подробнее",
  connect: "Подключиться",
  latestBadge: "Последняя",
  onlineBadge: "Онлайн",
  offlineBadge: "Офлайн",
  playersWord: "игроков",
  serversWord: "серверов",
  colServer: "Сервер",
  colPlayers: "Игроки",
  colCodebase: "Сборка",
  colJoin: "Вход",
  footerNotice: "DMRun — открытый 64-битный движок Space Station 13 и DreamMaker, веб-клиент и мониторинг серверов. Независимый проект, не связанный с BYOND.",
  serversTitle: "Список серверов Space Station 13 (SS13) и DreamMaker онлайн — DMRun",
  serversH1: "Серверы Space Station 13 и DreamMaker онлайн",
  serversLead: "Мониторинг серверов DMRun (игра в браузере и на ПК без BYOND) и публичных SFW-серверов Space Station 13 из BYOND Hub в реальном времени.",
  serversNativeHeading: "Нативные серверы DMRun",
  serversHubHeading: "Мониторинг Space Station 13 Hub (SFW)",
  serversHubLead: "Публичные SFW-серверы Space Station 13. Подключайтесь через десктопный клиент DMRun или веб-лаунчер.",
  gamesTitle: "Игры DreamMaker и Space Station 13 — DMRun",
  gamesH1: "Каталог игр DreamMaker и SS13",
  gamesSearchPlaceholder: "Путь игры BYOND, например Exadv1/SpaceStation13",
  gamesSearchBtn: "Показать серверы",
  gamesFeaturedHeading: "Популярные игры",
  gamesSs13Btn: "Серверы SS13 онлайн",
  gamesNativeTitle: "Миры на движке DMRun",
  gamesNativeBtn: "Открыть каталог",
  downloadTitle: "Скачать DMRun — современный клиент Space Station 13 и DreamMaker (Windows и Linux)",
  downloadH1: "Скачать клиент и движок DMRun",
  downloadLead: "Бесплатный открытый 64-битный клиент Space Station 13 и DreamMaker с ускорением Vulkan/DX12, мягкими тенями, реплеями и запуском в браузере.",
  downloadBrowserBtn: "Играть в браузере",
  downloadInstallersHeading: "Установщики для ПК",
  downloadGlobalBtn: "Скачать (Global)",
  downloadChinaBtn: "Региональное зеркало",
  downloadWhatsNewHeading: "Что нового",
  downloadViewAllChangelog: "Вся история обновлений",
  changelogTitle: "История обновлений DMRun (Changelog) — движок Space Station 13",
  changelogH1: "История обновлений и релизы",
  changelogLead: "Полный список изменений 64-битного движка DMRun, десктопного и WebGPU клиентов, совместимости с BYOND 516 и расширений для редакторов.",
  changelogRecentHeading: "Релизы",
  changelogFilterAll: "Все релизы",
  changelogFilterClient: "Клиент и движок",
  changelogFilterTooling: "IDE и MCP",
  changelogKindClient: "Клиент и движок",
  changelogKindTooling: "IDE и MCP",
  changelogReadDetails: "Страница релиза",
  changelogPrevPage: "Новее",
  changelogNextPage: "Старее",
  changelogPageInfo: "Страница",
  changelogBackToList: "Все релизы",
  changelogPrevRelease: "Новее",
  changelogNextRelease: "Старее",
  changelogAssetsHeading: "Файлы релиза",
  mirrorsTitle: "Зеркала DMRun — ускорение загрузки",
  mirrorsH1: "Глобальные и региональные зеркала",
  mirrorsNodesHeading: "Проверенные узлы",
};

const ES: SeoDict = {
  ...EN,
  navLauncher: "Lanzador",
  navServers: "Servidores",
  navGames: "Juegos",
  navDownload: "Descargar",
  navChangelog: "Cambios",
  navMirrors: "Espejos",
  themeToggle: "Cambiar tema claro / oscuro",
  langLabel: "Idioma",
  openWebLauncher: "Abrir lanzador web",
  downloadClient: "Descargar cliente",
  browseGames: "Explorar juegos",
  allServers: "Todos los servidores",
  playInBrowser: "Jugar en navegador",
  serverDetails: "Detalles",
  connect: "Conectar",
  latestBadge: "Última",
  onlineBadge: "En línea",
  offlineBadge: "Desconectado",
  playersWord: "jugadores",
  serversWord: "servidores",
  colServer: "Servidor",
  colPlayers: "Jugadores",
  colCodebase: "Código base",
  colJoin: "Unirse",
  footerNotice: "DMRun — Motor abierto de 64 bits para Space Station 13 y DreamMaker, cliente web y directorio en vivo. Proyecto independiente, sin afiliación con BYOND.",
  serversTitle: "Lista de servidores Space Station 13 (SS13) y DreamMaker — DMRun",
  serversH1: "Servidores de Space Station 13 y DreamMaker en vivo",
  serversLead: "Directorio en tiempo real de mundos nativos de DMRun (navegador y escritorio) y servidores públicos SFW de Space Station 13 del BYOND Hub.",
  serversNativeHeading: "Servidores nativos de DMRun",
  serversHubHeading: "Directorio de Space Station 13 (SFW)",
  gamesTitle: "Juegos de DreamMaker y Space Station 13 — DMRun",
  gamesH1: "Catálogo de juegos DreamMaker y SS13",
  gamesSearchPlaceholder: "Ruta de juego BYOND, ej. Exadv1/SpaceStation13",
  gamesSearchBtn: "Ver servidores",
  downloadTitle: "Descargar DMRun — Cliente de Space Station 13 y DreamMaker (Windows y Linux)",
  downloadH1: "Descargar cliente y motor DMRun",
  downloadBrowserBtn: "Jugar en navegador (sin instalar)",
  downloadInstallersHeading: "Instaladores de escritorio",
  downloadGlobalBtn: "Descargar (Global)",
  downloadChinaBtn: "Espejo regional",
  downloadWhatsNewHeading: "Novedades",
  downloadViewAllChangelog: "Historial completo de cambios",
  changelogTitle: "Historial de cambios y versiones de DMRun — Motor Space Station 13",
  changelogH1: "Historial de cambios y versiones",
  changelogLead: "Historial completo de mejoras del motor DMRun de 64 bits, cliente GPU de escritorio y WebGPU, compatibilidad con BYOND 516 y extensiones.",
  changelogRecentHeading: "Versiones",
  changelogFilterAll: "Todas",
  changelogFilterClient: "Cliente y motor",
  changelogFilterTooling: "IDE y MCP",
  changelogKindClient: "Cliente y motor",
  changelogKindTooling: "IDE y MCP",
  changelogReadDetails: "Ver versión",
  changelogPrevPage: "Más recientes",
  changelogNextPage: "Anteriores",
  changelogPageInfo: "Página",
  changelogBackToList: "Todas las versiones",
  changelogPrevRelease: "Más reciente",
  changelogNextRelease: "Anterior",
  changelogAssetsHeading: "Descargas de esta versión",
  mirrorsTitle: "Espejos globales y regionales de DMRun",
  mirrorsH1: "Nodos espejo globales y regionales",
  mirrorsNodesHeading: "Nodos verificados",
};

const DICTS: Readonly<Record<SeoLocale, SeoDict>> = {
  en: EN,
  "zh-Hans": ZH_HANS,
  "zh-Hant": ZH_HANT,
  ja: JA,
  ko: KO,
  ru: RU,
  es: ES,
};

export function seoDict(locale: SeoLocale): SeoDict {
  return DICTS[locale];
}
