// Edge-Rendered SEO Pages, 7-Language Localization, Dynamic Sitemap, Robots & Canonical Routing.
// Matches DMRun Flat Design System (client/src/theme-tokens.css + flat-theme.css) and all 7 Web Launcher locales.
// Zero module-level mutable request state; edge-cached via caches.default; strictly SFW-filtered.

import { readBoundedBytes } from "./bounded.ts";
import {
  DEFAULT_BYOND_GAME_PATH,
  handleByondHub,
  isAdultByondServer,
  validateByondGamePath,
} from "./byond-hub.ts";
import type { ByondHubResponse, ByondHubServer } from "./byond-hub.ts";
import { getNowMs } from "./crypto.ts";
import type { HubEnv, WorkerExecutionContextLike } from "./crypto.ts";
import { handleListServers } from "./directory.ts";
import type { DirectoryResponse, DirectoryServer } from "./directory.ts";
import { listHealthyMirrors } from "./mirrors.ts";
import type { PublicMirrorEntry } from "./mirrors.ts";
import { handleListReleaseHistory, handleListReleases, stripPgpSignature } from "./releases.ts";
import type { ReleaseArtifact, ReleaseHistoryEntry, ReleaseManifest } from "./releases.ts";
import {
  detectSeoLocale,
  extractSeoLocaleRoute,
  localizedHref,
  SEO_LOCALES,
  seoDict,
  seoLocaleMeta,
} from "./seo-i18n.ts";
import type { SeoLocale } from "./seo-i18n.ts";

export { extractSeoLocaleRoute };

declare module "./crypto.ts" {
  interface HubEnv {
    // Optional test-only hook overriding GitHub Releases list fetch for /changelog.
    fetchGithubReleases?: typeof fetch;
  }
}

const DEFAULT_CANONICAL_ORIGIN = "https://dmrun.org";
const SEO_PAGE_CACHE_CONTROL = "public, max-age=120, stale-while-revalidate=300";
const SEO_DOWNLOAD_CACHE_CONTROL = "public, max-age=300, stale-while-revalidate=600";
const SEO_SITEMAP_CACHE_CONTROL = "public, max-age=300, stale-while-revalidate=600";
const SEO_ROBOTS_CACHE_CONTROL = "public, max-age=3600, stale-while-revalidate=86400";
const CHANGELOG_CATALOG_FRESH_SECS = 600;
const CHANGELOG_CATALOG_STALE_SECS = 86_400;
const CHANGELOG_PAGE_SIZE = 12;
const SITEMAP_MAX_RELEASES = 40;
const MAX_SEO_LIVE_SERVERS = 60;
const MAX_HOME_LIVE_SERVERS = 10;
const MAX_GITHUB_RELEASES_BYTES = 2 * 1024 * 1024;
const GITHUB_RELEASES_TIMEOUT_MS = 8_000;

interface CloudflareCacheStorage {
  default?: Cache;
}

function getEdgeCache(): Cache | null {
  const g = globalThis as unknown as { caches?: CloudflareCacheStorage };
  return g.caches?.default ?? null;
}

export function resolveCanonicalOrigin(env: Pick<HubEnv, "HUB_ISSUER" | "GLOBAL_DL_ORIGIN">): string {
  const raw = env.GLOBAL_DL_ORIGIN?.trim() || env.HUB_ISSUER?.trim() || DEFAULT_CANONICAL_ORIGIN;
  try {
    const parsed = new URL(raw);
    if (parsed.protocol === "https:" || parsed.protocol === "http:") {
      const host = parsed.hostname.toLowerCase();
      if (host === "dmrun.org" || host === "www.dmrun.org" || host === "hub.dmrun.org" || host === "dl.dmrun.org") {
        return DEFAULT_CANONICAL_ORIGIN;
      }
      return parsed.origin;
    }
  } catch {
    // Fall back to default canonical origin.
  }
  return DEFAULT_CANONICAL_ORIGIN;
}

export function isSecondaryDmrunHost(hostname: string): boolean {
  const host = hostname.toLowerCase();
  return host === "hub.dmrun.org" || host === "dl.dmrun.org";
}

export function maybeRedirectWwwToCanonical(
  request: Request,
  env: Pick<HubEnv, "HUB_ISSUER" | "GLOBAL_DL_ORIGIN">,
): Response | null {
  if (request.method !== "GET" && request.method !== "HEAD") return null;
  const url = new URL(request.url);
  if (url.hostname.toLowerCase() !== "www.dmrun.org") return null;
  if (url.pathname.startsWith("/api/") || url.pathname.startsWith("/releases/") || url.pathname.startsWith("/dl/")) {
    return null;
  }
  const canonical = resolveCanonicalOrigin(env);
  return Response.redirect(`${canonical}${url.pathname}${url.search}`, 301);
}

export function escapeHtml(input: string): string {
  return input
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

export function escapeXml(input: string): string {
  return escapeHtml(input);
}

function safeJsonLd(value: unknown): string {
  return JSON.stringify(value)
    .replace(/</g, "\\u003c")
    .replace(/>/g, "\\u003e")
    .replace(/&/g, "\\u0026");
}

function safeHref(raw: string | null | undefined): string | null {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  if (trimmed.startsWith("/") && !trimmed.startsWith("//")) return trimmed;
  try {
    const parsed = new URL(trimmed);
    if (
      parsed.protocol === "https:" ||
      parsed.protocol === "http:" ||
      parsed.protocol === "byond:" ||
      parsed.protocol === "dmrun:"
    ) {
      return parsed.toString();
    }
  } catch {
    // Reject malformed URLs.
  }
  return null;
}

export function isAdultDirectoryEntry(server: DirectoryServer | ByondHubServer): boolean {
  if ("adult" in server && server.adult === true) return true;
  const statusText = "status_text" in server && typeof server.status_text === "string" ? server.status_text : "";
  const description = "description" in server && typeof server.description === "string"
    ? server.description
    : server.tagline;
  return isAdultByondServer(server.name, description, statusText, server.tags);
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "—";
  if (bytes >= 1024 * 1024) return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
  if (bytes >= 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${bytes} B`;
}

function formatIsoDate(msOrIso: number | string | undefined): string {
  if (typeof msOrIso === "number" && Number.isFinite(msOrIso) && msOrIso > 0) {
    return new Date(msOrIso).toISOString().slice(0, 10);
  }
  if (typeof msOrIso === "string" && msOrIso.trim()) {
    const parsed = Date.parse(msOrIso);
    if (Number.isFinite(parsed)) {
      return new Date(parsed).toISOString().slice(0, 10);
    }
  }
  return "";
}

function truncateText(text: string, maxLen: number): string {
  const clean = text.replace(/\s+/g, " ").trim();
  if (clean.length <= maxLen) return clean;
  return `${clean.slice(0, Math.max(1, maxLen - 1)).trimEnd()}…`;
}

export function renderSafeMarkdown(raw: string): string {
  const lines = raw.replace(/\r\n?/g, "\n").split("\n");
  const out: string[] = [];
  let inList = false;
  let para: string[] = [];

  const renderInline = (text: string): string => {
    const escaped = escapeHtml(text);
    const tokens: string[] = [];
    let withCode = escaped.replace(/`([^`\n]+)`/g, (_m, inner: string) => {
      const idx = tokens.length;
      tokens.push(`<code>${inner}</code>`);
      return `\u0000CODE${idx}\u0000`;
    });
    withCode = withCode.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_m, label: string, rawUrl: string) => {
      const unescapedUrl = rawUrl.replace(/&amp;/g, "&");
      const href = safeHref(unescapedUrl);
      if (!href) return label;
      return `<a href="${escapeHtml(href)}" rel="noopener">${label}</a>`;
    });
    withCode = withCode.replace(/\*\*([^*\n]+)\*\*/g, "<strong>$1</strong>");
    return withCode.replace(/\u0000CODE(\d+)\u0000/g, (_m, idxStr: string) => tokens[Number(idxStr)] ?? "");
  };

  const flushPara = () => {
    if (para.length === 0) return;
    out.push(`<p>${renderInline(para.join(" "))}</p>`);
    para = [];
  };
  const closeList = () => {
    if (!inList) return;
    out.push("</ul>");
    inList = false;
  };

  for (const rawLine of lines) {
    const line = rawLine.trim();
    if (!line) {
      flushPara();
      closeList();
      continue;
    }
    if (/^-{3,}$|^\*{3,}$/.test(line)) {
      flushPara();
      closeList();
      out.push("<hr>");
      continue;
    }
    const heading = /^(#{1,6})\s+(.+)$/.exec(line);
    if (heading) {
      flushPara();
      closeList();
      const level = Math.min(5, Math.max(3, heading[1]!.length + 1));
      out.push(`<h${level}>${renderInline(heading[2]!)}</h${level}>`);
      continue;
    }
    const bullet = /^[-*•]\s+(.+)$/.exec(line);
    if (bullet) {
      flushPara();
      if (!inList) {
        out.push("<ul>");
        inList = true;
      }
      out.push(`<li>${renderInline(bullet[1]!)}</li>`);
      continue;
    }
    closeList();
    para.push(line);
  }
  flushPara();
  closeList();
  return out.join("\n");
}

// ---------------------------------------------------------------------------
// Upstream data fetchers (all reuse edge-cached Hub handlers)
// ---------------------------------------------------------------------------

async function fetchDirectorySnapshot(
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  canonicalOrigin: string,
): Promise<DirectoryResponse> {
  const req = new Request(`${canonicalOrigin}/servers.json`, { method: "GET" });
  const resp = await handleListServers(req, env, ctx, true);
  if (!resp.ok) {
    return {
      schema_version: 1,
      generated_at: getNowMs(env),
      hub_name: env.HUB_NAME?.trim() || "DMRun Community Directory",
      servers: [],
      mirrors: [],
    };
  }
  return (await resp.json()) as DirectoryResponse;
}

async function fetchByondHubSnapshot(
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  canonicalOrigin: string,
  gamePath: string,
): Promise<ByondHubResponse> {
  const req = new Request(
    `${canonicalOrigin}/api/v1/byond-hub?game=${encodeURIComponent(gamePath)}`,
    { method: "GET" },
  );
  const resp = await handleByondHub(req, env, ctx);
  if (!resp.ok) {
    return {
      schema_version: 1,
      generated_at: getNowMs(env),
      hub_name: gamePath === DEFAULT_BYOND_GAME_PATH ? "Space Station 13" : gamePath,
      source: "byond_hub",
      hub_path: gamePath,
      stale: false,
      servers: [],
      mirrors: [],
    };
  }
  return (await resp.json()) as ByondHubResponse;
}

export interface ChangelogReleaseAsset {
  name: string;
  sizeBytes: number;
  url: string;
}

export interface ChangelogReleaseItem {
  tag: string;
  version: string;
  name: string;
  kind: "client" | "tooling";
  prerelease: boolean;
  publishedAt: string;
  notes: string;
  htmlUrl: string;
  assets: ChangelogReleaseAsset[];
}

interface RawGitHubRelease {
  tag_name?: string;
  name?: string;
  body?: string;
  draft?: boolean;
  prerelease?: boolean;
  published_at?: string;
  created_at?: string;
  html_url?: string;
  assets?: Array<{
    name?: string;
    size?: number;
    browser_download_url?: string;
  }>;
}

function classifyReleaseKind(tag: string): "client" | "tooling" {
  return tag.toLowerCase().startsWith("vscode-v") ? "tooling" : "client";
}

function normalizeReleaseVersion(tag: string): string {
  return tag.replace(/^(?:vscode-)?v/i, "");
}

function mapHistoryFallbackToCatalog(entries: ReleaseHistoryEntry[], repo: string): ChangelogReleaseItem[] {
  return entries.map((rel) => {
    const tag = rel.tag || `v${rel.version}`;
    return {
      tag,
      version: rel.version,
      name: `DMRun v${rel.version}`,
      kind: classifyReleaseKind(tag),
      prerelease: false,
      publishedAt: rel.published_at || "",
      notes: stripPgpSignature(rel.release_notes || ""),
      htmlUrl: `https://github.com/${repo}/releases/tag/${encodeURIComponent(tag)}`,
      assets: (rel.artifacts || []).map((art) => ({
        name: art.label || art.filename,
        sizeBytes: art.size_bytes,
        url: art.urls?.global || art.url,
      })),
    };
  });
}

async function fetchAllReleasesCatalog(
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  canonicalOrigin: string,
): Promise<ChangelogReleaseItem[]> {
  const repo = env.GITHUB_RELEASES_REPO?.trim() || "sernseek/dmrun";
  const edgeCache = getEdgeCache();
  const freshKey = new Request(`https://seo-cache.dmrun.internal/v1/all-releases/${encodeURIComponent(repo)}`, {
    method: "GET",
  });
  const staleKey = new Request(`https://seo-cache.dmrun.internal/v1/all-releases-stale/${encodeURIComponent(repo)}`, {
    method: "GET",
  });

  if (edgeCache) {
    const cached = await edgeCache.match(freshKey);
    if (cached) {
      try {
        return (await cached.json()) as ChangelogReleaseItem[];
      } catch {
        // Ignore corrupted cache entry.
      }
    }
  }

  // When running with an explicit local test manifest and no GitHub hook, avoid outbound GitHub calls.
  const hasExplicitStaticManifest = Boolean(env.RELEASES_MANIFEST_JSON?.trim()) && !env.fetchGithubReleases;
  if (!hasExplicitStaticManifest) {
    const fetchFn = env.fetchGithubReleases ?? env.fetchReleaseUpstream ?? fetch;
    const headers: Record<string, string> = {
      Accept: "application/vnd.github+json",
      "User-Agent": "dmrun-cf-hub/1.0",
    };
    if (env.GITHUB_TOKEN?.trim()) {
      headers.Authorization = `Bearer ${env.GITHUB_TOKEN.trim()}`;
    }

    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), GITHUB_RELEASES_TIMEOUT_MS);
    try {
      const resp = await fetchFn(`https://api.github.com/repos/${repo}/releases?per_page=100`, {
        method: "GET",
        headers,
        signal: controller.signal,
      });
      if (resp.ok) {
        const bytes = await readBoundedBytes(resp, MAX_GITHUB_RELEASES_BYTES);
        if (bytes) {
          const raw = JSON.parse(new TextDecoder("utf-8").decode(bytes)) as RawGitHubRelease[];
          if (Array.isArray(raw)) {
            const items: ChangelogReleaseItem[] = [];
            for (const rel of raw) {
              if (!rel || rel.draft) continue;
              const tag = typeof rel.tag_name === "string" ? rel.tag_name.trim() : "";
              if (!tag) continue;
              const kind = classifyReleaseKind(tag);
              // Keep versioned client/engine (`v*`) and IDE/MCP (`vscode-v*`) releases; skip rolling tags like `engine-stable`.
              if (!/^(?:vscode-)?v\d+/i.test(tag)) continue;
              const version = normalizeReleaseVersion(tag);
              const notes = stripPgpSignature(typeof rel.body === "string" ? rel.body : "");
              const assets: ChangelogReleaseAsset[] = [];
              for (const asset of Array.isArray(rel.assets) ? rel.assets : []) {
                const name = typeof asset?.name === "string" ? asset.name : "";
                const dlUrl = typeof asset?.browser_download_url === "string" ? asset.browser_download_url : "";
                if (!name || !dlUrl) continue;
                if (/\.(?:sig|asc|delta|patch|json)$/i.test(name) || name === "SHA256SUMS" || name === "SHA256SUMS.txt") {
                  continue;
                }
                assets.push({
                  name,
                  sizeBytes: typeof asset.size === "number" ? asset.size : 0,
                  url: dlUrl,
                });
              }
              items.push({
                tag,
                version,
                name: (typeof rel.name === "string" && rel.name.trim()) || `DMRun ${tag}`,
                kind,
                prerelease: Boolean(rel.prerelease),
                publishedAt: rel.published_at || rel.created_at || "",
                notes,
                htmlUrl: rel.html_url || `https://github.com/${repo}/releases/tag/${encodeURIComponent(tag)}`,
                assets,
              });
            }
            if (items.length > 0) {
              const serialized = JSON.stringify(items);
              if (edgeCache) {
                ctx.waitUntil(
                  Promise.all([
                    edgeCache.put(
                      freshKey,
                      new Response(serialized, {
                        status: 200,
                        headers: {
                          "Content-Type": "application/json",
                          "Cache-Control": `public, max-age=${CHANGELOG_CATALOG_FRESH_SECS}`,
                        },
                      }),
                    ),
                    edgeCache.put(
                      staleKey,
                      new Response(serialized, {
                        status: 200,
                        headers: {
                          "Content-Type": "application/json",
                          "Cache-Control": `public, max-age=${CHANGELOG_CATALOG_STALE_SECS}`,
                        },
                      }),
                    ),
                  ]).catch(() => {}),
                );
              }
              return items;
            }
          }
        }
      }
    } catch {
      // Fall through to stale cache or release history manifest fallback.
    } finally {
      clearTimeout(timer);
    }

    if (edgeCache) {
      const stale = await edgeCache.match(staleKey);
      if (stale) {
        try {
          return (await stale.json()) as ChangelogReleaseItem[];
        } catch {
          // Ignore corrupted stale cache.
        }
      }
    }
  }

  // Fallback to /api/v1/releases/history manifest
  try {
    const histResp = await handleListReleaseHistory(
      new Request(`${canonicalOrigin}/api/v1/releases/history`, { method: "GET" }),
      env,
      ctx,
    );
    if (histResp.ok) {
      const payload = (await histResp.json()) as { releases?: ReleaseHistoryEntry[] };
      if (Array.isArray(payload.releases) && payload.releases.length > 0) {
        return mapHistoryFallbackToCatalog(payload.releases, repo);
      }
    }
  } catch {
    // Return empty catalog.
  }
  return [];
}

// ---------------------------------------------------------------------------
// Unified DMRun Flat UI Layout (1:1 tokens with client/src/flat-theme.css)
// ---------------------------------------------------------------------------

const BRAND_ORBIT_SVG = `<svg viewBox="144 132 736 756" width="23" height="23" aria-hidden="true">
  <path fill="var(--brand-bot, #5c6068)" d="M192 588 512 768 832 588V684L512 864 192 684Z"/>
  <path fill="var(--brand-mid, #828791)" d="M192 428 512 608 832 428V524L512 704 192 524Z"/>
  <path fill="var(--brand-upper, #d4d9e1)" d="M192 364 320 292 512 400 704 292 832 364 512 544Z"/>
  <path fill="var(--brand-top, #6fa0ff)" d="M352 246 512 156 672 246 512 336Z"/>
</svg>`;

const TRANSLATE_SVG = `<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M5 8l6 6"/><path d="M4 14l6-6 2-3"/><path d="M2 5h12"/><path d="M7 2h1"/><path d="M22 22l-5-10-5 10"/><path d="M14 18h6"/></svg>`;
const THEME_SVG = `<svg viewBox="0 0 16 16" width="16" height="16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M13 9.7A5.3 5.3 0 0 1 6.3 3a5.5 5.5 0 1 0 6.7 6.7Z"/></svg>`;
const GITHUB_SVG = `<svg viewBox="0 0 16 16" width="16" height="16" fill="currentColor" aria-hidden="true"><path d="M8 1.2a6.8 6.8 0 0 0-2.15 13.25c.34.06.46-.15.46-.33v-1.15c-1.88.41-2.28-.9-2.28-.9-.31-.78-.75-.99-.75-.99-.62-.42.05-.41.05-.41.68.05 1.04.7 1.04.7.61 1.04 1.59.74 1.98.57.06-.44.24-.74.43-.91-1.5-.17-3.08-.75-3.08-3.34 0-.74.26-1.34.7-1.81-.07-.17-.3-.86.07-1.79 0 0 .57-.18 1.87.69a6.5 6.5 0 0 1 3.4 0c1.3-.87 1.87-.69 1.87-.69.37.93.14 1.62.07 1.79.44.47.7 1.07.7 1.81 0 2.6-1.58 3.17-3.09 3.34.25.21.46.63.46 1.27v1.88c0 .18.12.39.47.33A6.8 6.8 0 0 0 8 1.2Z"/></svg>`;

const FLAT_SEO_CSS = `
:root,:root[data-theme="dark"]{
  --bg:#2a2a2a;--bg-2:#181818;--panel:#343434;--panel-2:#3e3e3e;--hover:#434343;--sel:#4c4c4c;--sel-hover:#585858;
  --line:#3e3e3e;--line-2:#4c4c4c;--fg:#ffffff;--muted:#c2c2c2;--faint:#9e9e9e;
  --accent:#8fb4ff;--accent-2:#2b67d5;--accent-hover:#2459bd;--ok:#92c34a;--warn:#f0b24a;
  --brand-bot:#5c6068;--brand-mid:#828791;--brand-upper:#d4d9e1;--brand-top:#6fa0ff;
  --win-bar:#181818;--win-edge:#0c0c0c;
  --font:"Inter",system-ui,"Noto Sans SC","PingFang SC","Microsoft YaHei",sans-serif;
  --mono:"JetBrains Mono","Fira Code",ui-monospace,SFMono-Regular,Menlo,monospace;
  color-scheme:dark;
}
:root[data-theme="light"]{
  --bg:#dedede;--bg-2:#ffffff;--panel:#f1f1f1;--panel-2:#e2e2e2;--hover:#e2e2e2;--sel:#cdcdcd;--sel-hover:#bdbdbd;
  --line:#d2d2d2;--line-2:#b5b5b5;--fg:#141414;--muted:#3a3a3a;--faint:#565656;
  --accent:#2459bd;--accent-2:#2459bd;--accent-hover:#1d4ca5;--ok:#2f660d;--warn:#754b00;
  --brand-bot:#9aa0aa;--brand-mid:#6e747e;--brand-upper:#2d3138;--brand-top:#2459bd;
  --win-bar:#cbcbcb;--win-edge:#8a8a8a;
  color-scheme:light;
}
*{box-sizing:border-box}
html,body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.6 var(--font);-webkit-font-smoothing:antialiased}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}
.dm-lbar{position:sticky;top:0;z-index:20;background:var(--win-bar);min-height:48px;display:flex;align-items:center}
.dm-lbar-in{max-width:1120px;width:100%;margin:0 auto;padding:6px 20px;display:flex;align-items:center;justify-content:space-between;gap:12px;flex-wrap:wrap}
.dm-lbar-left{display:flex;align-items:center;gap:14px;flex-wrap:wrap;min-width:0}
.dm-lbar-brand{display:inline-flex;align-items:center;gap:8px;color:var(--fg);font-size:16px;font-weight:600;letter-spacing:0;flex:none}
.dm-lbar-brand:hover{text-decoration:none}
.dm-lbar-nav{display:flex;align-items:center;gap:3px;flex-wrap:wrap}
.dm-nav-tab{display:inline-flex;align-items:center;gap:6px;min-height:30px;padding:0 11px;border-radius:4px;color:var(--muted);font-size:13px;font-weight:500;white-space:nowrap;transition:background .1s ease,color .1s ease}
.dm-nav-tab:hover{background:var(--hover);color:var(--fg);text-decoration:none}
.dm-nav-tab[aria-current="page"]{background:var(--sel);color:var(--fg)}
.dm-lbar-right{display:flex;align-items:center;gap:4px;flex:none}
.dm-icon-btn{display:inline-flex;align-items:center;justify-content:center;gap:5px;min-width:34px;height:32px;padding:0 8px;border:0;border-radius:4px;background:transparent;color:var(--muted);font:500 12.5px/1 var(--font);cursor:pointer;list-style:none}
.dm-icon-btn:hover{background:var(--sel);color:var(--fg);text-decoration:none}
.dm-lang-details{position:relative}
.dm-lang-details summary::-webkit-details-marker{display:none}
.dm-lang-menu{position:absolute;right:0;top:calc(100% + 4px);min-width:144px;padding:4px;background:var(--bg-2);border:1px solid var(--win-edge);border-radius:4px;box-shadow:0 8px 24px rgb(0 0 0/.35);display:flex;flex-direction:column;gap:1px;z-index:40}
.dm-lang-item{display:flex;align-items:center;justify-content:space-between;padding:6px 10px;border-radius:3px;color:var(--fg);font-size:13px;font-weight:500}
.dm-lang-item:hover{background:var(--hover);text-decoration:none}
.dm-lang-item[aria-current="true"]{background:var(--accent-2);color:#fff}
.wrap{max-width:1120px;margin:0 auto;padding:24px 20px 56px}
.dm-panel{background:var(--panel);border:1px solid var(--line);border-radius:4px;padding:20px 22px;margin-bottom:20px}
.dm-panel h1{margin:0 0 8px;font-size:24px;line-height:1.3;font-weight:600;letter-spacing:-.01em}
.dm-panel p.lead{margin:0 0 14px;color:var(--muted);max-width:78ch}
.actions{display:flex;gap:8px;flex-wrap:wrap;align-items:center}
.dm-btn{display:inline-flex;align-items:center;gap:6px;min-height:32px;padding:6px 13px;border:0;border-radius:4px;background:var(--sel);color:var(--fg);font:500 13px/1.2 var(--font);cursor:pointer}
.dm-btn:hover{background:var(--sel-hover);color:var(--fg);text-decoration:none}
.dm-btn.primary{background:var(--accent-2);color:#fff}
.dm-btn.primary:hover{background:var(--accent-hover);color:#fff}
.dm-btn[aria-current="true"]{background:var(--accent-2);color:#fff}
.dm-btn.sm{min-height:26px;padding:4px 9px;font-size:12px}
.stats{display:flex;gap:16px;flex-wrap:wrap;margin-top:12px;color:var(--muted);font-size:12.5px}
.stats strong{color:var(--fg)}
section{margin-top:24px}
section h2{margin:0 0 12px;font-size:17px;font-weight:600;color:var(--fg)}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(310px,1fr));gap:12px}
.stack{display:flex;flex-direction:column;gap:12px}
.card{background:var(--panel);border:1px solid var(--line);border-radius:4px;padding:16px 18px;display:flex;flex-direction:column;gap:10px}
.card h2,.card h3{margin:0;font-size:16px;line-height:1.35;font-weight:600}
.card p{margin:0;color:var(--muted);font-size:13.5px;word-break:break-word}
.meta{display:flex;flex-wrap:wrap;gap:6px;align-items:center}
.tag{display:inline-flex;align-items:center;gap:4px;font-size:12px;padding:2px 7px;border-radius:3px;background:var(--bg);border:1px solid var(--line);color:var(--muted)}
.tag.ok{color:var(--ok);border-color:color-mix(in srgb,var(--ok) 40%,var(--line))}
.tag.accent{color:var(--accent);border-color:color-mix(in srgb,var(--accent) 40%,var(--line))}
a.tag:hover{background:var(--hover);color:var(--fg);text-decoration:none}
.banner{width:100%;aspect-ratio:16/6;object-fit:cover;border-radius:4px;border:1px solid var(--line);background:var(--bg-2)}
.table-wrap{overflow-x:auto;background:var(--panel);border:1px solid var(--line);border-radius:4px}
table{width:100%;border-collapse:collapse;font-size:13.5px}
th,td{padding:10px 14px;text-align:left;border-bottom:1px solid var(--line);vertical-align:top}
th{color:var(--faint);font-weight:600;font-size:12px;background:var(--bg-2)}
tr:last-child td{border-bottom:0}
code{font-family:var(--mono);font-size:12px;background:var(--bg-2);border:1px solid var(--line);padding:1px 5px;border-radius:3px;word-break:break-all}
form.lookup{display:flex;gap:8px;flex-wrap:wrap;margin-top:10px}
form.lookup input{flex:1 1 260px;height:34px;padding:0 10px;border-radius:4px;border:1px solid var(--line-2);background:var(--bg-2);color:var(--fg);font:inherit}
form.lookup input:focus{outline:none;border-color:var(--accent)}
.notes{color:var(--fg);font-size:14px;line-height:1.68}
.notes h3,.notes h4,.notes h5{margin:14px 0 6px;color:var(--fg);font-weight:600}
.notes h3{font-size:15.5px}
.notes h4{font-size:14.5px}
.notes p{margin:0 0 9px;color:var(--muted)}
.notes ul{margin:0 0 10px;padding-left:20px;color:var(--muted)}
.notes li{margin:4px 0}
.notes li strong,.notes p strong{color:var(--fg)}
.notes hr{border:0;border-top:1px solid var(--line);margin:12px 0}
.pager{display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;margin-top:18px;padding-top:14px;border-top:1px solid var(--line)}
.pager-pages{display:flex;gap:4px;flex-wrap:wrap;align-items:center}
footer{border-top:1px solid var(--line);background:var(--bg-2);padding:20px 0 28px;color:var(--faint);font-size:12.5px}
.foot{max-width:1120px;margin:0 auto;padding:0 20px;display:flex;justify-content:space-between;gap:14px;flex-wrap:wrap}
.foot a{color:var(--muted)}
.foot a:hover{color:var(--fg)}
.muted{color:var(--muted)}
`;

const THEME_INIT_SCRIPT = `<script>(function(){try{var raw=localStorage.getItem("dmrun-web-launcher:themeMode");var m=raw?JSON.parse(raw):"dark";if(m==="system"){m=window.matchMedia&&window.matchMedia("(prefers-color-scheme: light)").matches?"light":"dark";}document.documentElement.dataset.theme=m==="light"?"light":"dark";}catch(e){}})();</script>`;
const THEME_TOGGLE_SCRIPT = `<script>(function(){var b=document.getElementById("dm-theme-btn");if(b){b.addEventListener("click",function(){var next=document.documentElement.dataset.theme==="light"?"dark":"light";document.documentElement.dataset.theme=next;try{localStorage.setItem("dmrun-web-launcher:themeMode",JSON.stringify(next));}catch(e){}});}document.querySelectorAll("[data-set-locale]").forEach(function(a){a.addEventListener("click",function(){try{localStorage.setItem("dmrun-web-launcher:locale",JSON.stringify(a.getAttribute("data-set-locale")));}catch(e){}});});})();</script>`;

interface SeoPageOptions {
  canonicalOrigin: string;
  basePath: string;
  explicitLocale: SeoLocale | null;
  locale: SeoLocale;
  canonicalQuery?: string;
  title: string;
  description: string;
  activeNav: "home" | "servers" | "games" | "download" | "changelog" | "mirrors";
  robots: string;
  ogImage?: string;
  ogType?: string;
  prevUrl?: string;
  nextUrl?: string;
  jsonLd?: unknown;
  bodyHtml: string;
}

function buildHreflangLinks(canonicalOrigin: string, basePath: string, querySuffix = ""): string {
  const tags: string[] = [];
  for (const loc of SEO_LOCALES) {
    const locPath = localizedHref(basePath, loc.code);
    tags.push(`<link rel="alternate" hreflang="${loc.hreflang}" href="${escapeHtml(`${canonicalOrigin}${locPath}${querySuffix}`)}">`);
  }
  tags.push(`<link rel="alternate" hreflang="x-default" href="${escapeHtml(`${canonicalOrigin}${basePath}${querySuffix}`)}">`);
  return tags.join("\n");
}

function renderSeoLayout(opts: SeoPageOptions): string {
  const d = seoDict(opts.locale);
  const locMeta = seoLocaleMeta(opts.locale);
  const querySuffix = opts.canonicalQuery || "";
  const canonicalPath = localizedHref(opts.basePath, opts.explicitLocale);
  const canonicalUrl = `${opts.canonicalOrigin}${canonicalPath}${querySuffix}`;
  const ogImage = opts.ogImage || `${opts.canonicalOrigin}/brand/og-cover.png`;
  const launcherHref = `/?lang=${encodeURIComponent(opts.locale)}`;

  const navItems: Array<{ id: SeoPageOptions["activeNav"]; href: string; label: string }> = [
    { id: "home", href: launcherHref, label: d.navLauncher },
    { id: "servers", href: localizedHref("/servers", opts.explicitLocale), label: d.navServers },
    { id: "games", href: localizedHref("/games", opts.explicitLocale), label: d.navGames },
    { id: "download", href: localizedHref("/download", opts.explicitLocale), label: d.navDownload },
    { id: "changelog", href: localizedHref("/changelog", opts.explicitLocale), label: d.navChangelog },
    { id: "mirrors", href: localizedHref("/mirrors", opts.explicitLocale), label: d.navMirrors },
  ];

  const navHtml = navItems
    .map(
      (item) =>
        `<a class="dm-nav-tab" href="${escapeHtml(item.href)}"${item.id === opts.activeNav ? ' aria-current="page"' : ""}>${escapeHtml(item.label)}</a>`,
    )
    .join("");

  const langMenuHtml = SEO_LOCALES.map((item) => {
    const href = `${localizedHref(opts.basePath, item.code)}${querySuffix}`;
    return `<a class="dm-lang-item" href="${escapeHtml(href)}" data-set-locale="${item.code}"${item.code === opts.locale ? ' aria-current="true"' : ""}><span>${escapeHtml(item.nativeName)}</span><span style="opacity:.7;font-size:11.5px">${escapeHtml(item.shortCode)}</span></a>`;
  }).join("");

  const hreflangHtml = buildHreflangLinks(opts.canonicalOrigin, opts.basePath, querySuffix);
  const prevNextHtml = [
    opts.prevUrl ? `<link rel="prev" href="${escapeHtml(opts.prevUrl)}">` : "",
    opts.nextUrl ? `<link rel="next" href="${escapeHtml(opts.nextUrl)}">` : "",
  ]
    .filter(Boolean)
    .join("\n");

  const jsonLdScript = opts.jsonLd
    ? `<script type="application/ld+json">${safeJsonLd(opts.jsonLd)}</script>`
    : "";

  return `<!doctype html>
<html lang="${escapeHtml(locMeta.hreflang)}" data-style="flat" data-theme="dark">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark light">
<meta name="theme-color" content="#181818">
<title>${escapeHtml(opts.title)}</title>
<meta name="description" content="${escapeHtml(opts.description)}">
<meta name="robots" content="${escapeHtml(opts.robots)}">
<link rel="canonical" href="${escapeHtml(canonicalUrl)}">
${hreflangHtml}
${prevNextHtml}
<link rel="icon" href="/favicon.ico" sizes="48x48 32x32 16x16">
<link rel="icon" type="image/svg+xml" href="/brand/dmrun-icon.svg">
<link rel="icon" type="image/png" sizes="48x48" href="/brand/dmrun-icon-48.png">
<link rel="icon" type="image/png" sizes="192x192" href="/brand/dmrun-icon-192.png">
<link rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png">
<link rel="manifest" href="/site.webmanifest">
<meta property="og:type" content="${escapeHtml(opts.ogType || "website")}">
<meta property="og:site_name" content="DMRun">
<meta property="og:title" content="${escapeHtml(opts.title)}">
<meta property="og:description" content="${escapeHtml(opts.description)}">
<meta property="og:url" content="${escapeHtml(canonicalUrl)}">
<meta property="og:image" content="${escapeHtml(ogImage)}">
<meta name="twitter:card" content="summary_large_image">
<meta name="twitter:title" content="${escapeHtml(opts.title)}">
<meta name="twitter:description" content="${escapeHtml(opts.description)}">
<meta name="twitter:image" content="${escapeHtml(ogImage)}">
${jsonLdScript}
${THEME_INIT_SCRIPT}
<style>${FLAT_SEO_CSS}</style>
</head>
<body>
<header class="dm-lbar">
  <div class="dm-lbar-in">
    <div class="dm-lbar-left">
      <a class="dm-lbar-brand" href="${escapeHtml(launcherHref)}">
        ${BRAND_ORBIT_SVG}
        <span>DMRun</span>
      </a>
      <nav class="dm-lbar-nav" aria-label="Primary">
        ${navHtml}
      </nav>
    </div>
    <div class="dm-lbar-right">
      <details class="dm-lang-details">
        <summary class="dm-icon-btn" title="${escapeHtml(d.langLabel)}" aria-label="${escapeHtml(d.langLabel)}">${TRANSLATE_SVG}<span>${escapeHtml(locMeta.shortCode)}</span></summary>
        <div class="dm-lang-menu" role="menu">${langMenuHtml}</div>
      </details>
      <button type="button" id="dm-theme-btn" class="dm-icon-btn" title="${escapeHtml(d.themeToggle)}" aria-label="${escapeHtml(d.themeToggle)}">${THEME_SVG}</button>
      <a class="dm-icon-btn" href="https://github.com/sernseek/dmrun" rel="noopener" title="GitHub" aria-label="GitHub">${GITHUB_SVG}</a>
    </div>
  </div>
</header>
<main class="wrap">
${opts.bodyHtml}
</main>
<footer>
  <div class="foot">
    <span>${escapeHtml(d.footerNotice)}</span>
    <span><a href="${escapeHtml(launcherHref)}">${escapeHtml(d.navLauncher)}</a> · <a href="${escapeHtml(localizedHref("/servers", opts.explicitLocale))}">${escapeHtml(d.navServers)}</a> · <a href="${escapeHtml(localizedHref("/games", opts.explicitLocale))}">${escapeHtml(d.navGames)}</a> · <a href="${escapeHtml(localizedHref("/download", opts.explicitLocale))}">${escapeHtml(d.navDownload)}</a> · <a href="${escapeHtml(localizedHref("/changelog", opts.explicitLocale))}">${escapeHtml(d.navChangelog)}</a> · <a href="${escapeHtml(localizedHref("/mirrors", opts.explicitLocale))}">${escapeHtml(d.navMirrors)}</a> · <a href="/sitemap.xml">Sitemap</a></span>
  </div>
</footer>
${THEME_TOGGLE_SCRIPT}
</body>
</html>`;
}

function makeSeoHtmlResponse(
  html: string,
  status: number,
  cacheControl: string,
  canonicalUrl: string,
  noindex: boolean,
  varyAcceptLanguage: boolean,
): Response {
  const headers: Record<string, string> = {
    "Content-Type": "text/html; charset=utf-8",
    "Cache-Control": cacheControl,
    "Link": `<${canonicalUrl}>; rel="canonical"`,
    "X-Content-Type-Options": "nosniff",
  };
  if (varyAcceptLanguage) {
    headers["Vary"] = "Accept-Language";
  }
  if (noindex) {
    headers["X-Robots-Tag"] = "noindex, follow";
  }
  return new Response(html, { status, headers });
}

// ---------------------------------------------------------------------------
// robots.txt & multilingual sitemap.xml
// ---------------------------------------------------------------------------

export function handleRobotsTxt(
  request: Request,
  env: Pick<HubEnv, "HUB_ISSUER" | "GLOBAL_DL_ORIGIN">,
  options: { isMirror?: boolean } = {},
): Response {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const suppressSitemap = Boolean(options.isMirror) || isSecondaryDmrunHost(url.hostname);
  const lines = [
    "User-agent: *",
    "Allow: /",
    "Disallow: /api/",
    ...(options.isMirror ? ["Disallow: /hub/"] : []),
    "Disallow: /dl/",
    "Disallow: /releases/",
    "",
    ...(suppressSitemap ? [] : [`Sitemap: ${canonical}/sitemap.xml`, ""]),
  ];
  return new Response(lines.join("\n"), {
    status: 200,
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": SEO_ROBOTS_CACHE_CONTROL,
      "Access-Control-Allow-Origin": "*",
    },
  });
}

export async function handleSitemapXml(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const canonical = resolveCanonicalOrigin(env);
  const edgeCache = getEdgeCache();
  const cacheKey = new Request(`https://seo-cache.dmrun.internal/v2/sitemap?o=${encodeURIComponent(canonical)}`, {
    method: "GET",
  });
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const [dirRes, releasesRes] = await Promise.allSettled([
    fetchDirectorySnapshot(env, ctx, canonical),
    fetchAllReleasesCatalog(env, ctx, canonical),
  ]);
  const sfwServers = (dirRes.status === "fulfilled" ? dirRes.value.servers : []).filter(
    (s) => s.online && !isAdultDirectoryEntry(s),
  );
  const releases = releasesRes.status === "fulfilled" ? releasesRes.value : [];
  const today = formatIsoDate(getNowMs(env));

  interface SitemapUrl {
    loc: string;
    changefreq: string;
    priority: string;
    lastmod?: string;
    alternateBasePath?: string;
  }

  const corePages: Array<{ basePath: string; changefreq: string; priority: string }> = [
    { basePath: "/servers", changefreq: "hourly", priority: "0.9" },
    { basePath: "/games", changefreq: "daily", priority: "0.9" },
    { basePath: `/games/${DEFAULT_BYOND_GAME_PATH}`, changefreq: "hourly", priority: "0.9" },
    { basePath: "/download", changefreq: "weekly", priority: "0.9" },
    { basePath: "/changelog", changefreq: "daily", priority: "0.9" },
    { basePath: "/mirrors", changefreq: "daily", priority: "0.7" },
  ];

  const urls: SitemapUrl[] = [
    { loc: `${canonical}/`, changefreq: "hourly", priority: "1.0", lastmod: today },
  ];

  for (const page of corePages) {
    urls.push({
      loc: `${canonical}${page.basePath}`,
      changefreq: page.changefreq,
      priority: page.priority,
      lastmod: today,
      alternateBasePath: page.basePath,
    });
    for (const loc of SEO_LOCALES) {
      urls.push({
        loc: `${canonical}${localizedHref(page.basePath, loc.code)}`,
        changefreq: page.changefreq,
        priority: page.priority,
        lastmod: today,
        alternateBasePath: page.basePath,
      });
    }
  }

  for (const srv of sfwServers) {
    const srvBase = `/servers/${encodeURIComponent(srv.id)}`;
    urls.push({
      loc: `${canonical}${srvBase}`,
      changefreq: "hourly",
      priority: "0.8",
      lastmod: formatIsoDate(srv.last_seen_ms) || today,
      alternateBasePath: srvBase,
    });
  }

  for (const rel of releases.slice(0, SITEMAP_MAX_RELEASES)) {
    const relBase = `/changelog/${encodeURIComponent(rel.tag)}`;
    urls.push({
      loc: `${canonical}${relBase}`,
      changefreq: "monthly",
      priority: rel.kind === "client" ? "0.7" : "0.6",
      lastmod: formatIsoDate(rel.publishedAt) || today,
      alternateBasePath: relBase,
    });
  }

  const renderAlternates = (basePath: string | undefined): string => {
    if (!basePath) return "";
    const links = SEO_LOCALES.map(
      (loc) =>
        `    <xhtml:link rel="alternate" hreflang="${loc.hreflang}" href="${escapeXml(`${canonical}${localizedHref(basePath, loc.code)}`)}"/>`,
    );
    links.push(`    <xhtml:link rel="alternate" hreflang="x-default" href="${escapeXml(`${canonical}${basePath}`)}"/>`);
    return `${links.join("\n")}\n`;
  };

  const body =
    `<?xml version="1.0" encoding="UTF-8"?>\n` +
    `<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:xhtml="http://www.w3.org/1999/xhtml">\n` +
    urls
      .map(
        (u) =>
          `  <url>\n` +
          `    <loc>${escapeXml(u.loc)}</loc>\n` +
          (u.lastmod ? `    <lastmod>${escapeXml(u.lastmod)}</lastmod>\n` : "") +
          `    <changefreq>${u.changefreq}</changefreq>\n` +
          `    <priority>${u.priority}</priority>\n` +
          renderAlternates(u.alternateBasePath) +
          `  </url>`,
      )
      .join("\n") +
    `\n</urlset>\n`;

  const makeResp = () =>
    new Response(body, {
      status: 200,
      headers: {
        "Content-Type": "application/xml; charset=utf-8",
        "Cache-Control": SEO_SITEMAP_CACHE_CONTROL,
        "Access-Control-Allow-Origin": "*",
      },
    });

  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

// ---------------------------------------------------------------------------
// Servers Directory & Detail Pages
// ---------------------------------------------------------------------------

function renderByondServerTable(servers: ByondHubServer[], locale: SeoLocale): string {
  const d = seoDict(locale);
  if (servers.length === 0) {
    return `<p class="muted">${escapeHtml(d.serversEmptyHub)}</p>`;
  }
  const rows = servers
    .slice(0, MAX_SEO_LIVE_SERVERS)
    .map((srv) => {
      const desc = truncateText(srv.description || srv.tagline || "", 180);
      const connect = safeHref(srv.connect_url || srv.address);
      const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players}` : `${srv.players}`;
      return `<tr>
  <td><strong>${escapeHtml(srv.name)}</strong>${desc ? `<div style="color:var(--muted);font-size:12.5px;margin-top:3px">${escapeHtml(desc)}</div>` : ""}</td>
  <td style="white-space:nowrap"><strong>${escapeHtml(playersLabel)}</strong></td>
  <td style="white-space:nowrap">${escapeHtml(srv.codebase || "DM")}</td>
  <td style="white-space:nowrap">${connect ? `<a class="dm-btn sm" href="${escapeHtml(connect)}">${escapeHtml(d.connect)}</a>` : "—"}</td>
</tr>`;
    })
    .join("\n");

  return `<div class="table-wrap">
<table>
  <thead><tr><th>${escapeHtml(d.colServer)}</th><th>${escapeHtml(d.colPlayers)}</th><th>${escapeHtml(d.colCodebase)}</th><th>${escapeHtml(d.colJoin)}</th></tr></thead>
  <tbody>${rows}</tbody>
</table>
</div>`;
}

export async function handleSeoServersPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/servers?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const [dirRes, byondRes] = await Promise.allSettled([
    fetchDirectorySnapshot(env, ctx, canonical),
    fetchByondHubSnapshot(env, ctx, canonical, DEFAULT_BYOND_GAME_PATH),
  ]);

  const dmrunServers = (dirRes.status === "fulfilled" ? dirRes.value.servers : [])
    .filter((s) => s.online && !isAdultDirectoryEntry(s))
    .sort((a, b) => b.players - a.players);

  const byondServers = (byondRes.status === "fulfilled" ? byondRes.value.servers : [])
    .filter((s) => !isAdultDirectoryEntry(s))
    .sort((a, b) => b.players - a.players);

  const totalPlayers =
    dmrunServers.reduce((acc, s) => acc + (s.players || 0), 0) +
    byondServers.reduce((acc, s) => acc + (s.players || 0), 0);
  const totalServers = dmrunServers.length + byondServers.length;

  const dmrunCards =
    dmrunServers.length > 0
      ? `<div class="grid">${dmrunServers
          .map((srv) => {
            const detailHref = localizedHref(`/servers/${encodeURIComponent(srv.id)}`, explicitLocale);
            const webHref = safeHref(srv.web_url);
            const banner = safeHref(srv.banner_url);
            const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players}` : `${srv.players}`;
            return `<article class="card">
  ${banner ? `<img class="banner" src="${escapeHtml(banner)}" alt="${escapeHtml(srv.name)}" loading="lazy">` : ""}
  <h3><a href="${escapeHtml(detailHref)}">${escapeHtml(srv.name)}</a></h3>
  ${srv.tagline ? `<p>${escapeHtml(truncateText(srv.tagline, 180))}</p>` : ""}
  <div class="meta">
    <span class="tag ok">${escapeHtml(playersLabel)} ${escapeHtml(d.playersWord)}</span>
    ${srv.codebase ? `<span class="tag">${escapeHtml(srv.codebase)}</span>` : ""}
    ${srv.language ? `<span class="tag">${escapeHtml(srv.language)}</span>` : ""}
  </div>
  <div class="actions">
    ${webHref ? `<a class="dm-btn primary" href="${escapeHtml(webHref)}" rel="noopener">${escapeHtml(d.playInBrowser)}</a>` : ""}
    <a class="dm-btn" href="${escapeHtml(detailHref)}">${escapeHtml(d.serverDetails)}</a>
  </div>
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">${escapeHtml(d.serversEmptyNative)}</p>`;

  const launcherHref = `/?lang=${encodeURIComponent(locale)}`;
  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(d.serversH1)}</h1>
  <p class="lead">${escapeHtml(d.serversLead)}</p>
  <div class="actions">
    <a class="dm-btn primary" href="${escapeHtml(launcherHref)}">${escapeHtml(d.openWebLauncher)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/games", explicitLocale))}">${escapeHtml(d.browseGames)}</a>
  </div>
  <div class="stats">
    <span><strong>${totalServers}</strong> ${escapeHtml(d.statLiveSfw)}</span>
    <span><strong>${totalPlayers}</strong> ${escapeHtml(d.statPlayersOnline)}</span>
    <span><strong>${dmrunServers.length}</strong> ${escapeHtml(d.statNativeWorlds)}</span>
    <span><strong>${byondServers.length}</strong> ${escapeHtml(d.statHubWorlds)}</span>
  </div>
</section>

<section>
  <h2>${escapeHtml(d.serversNativeHeading)}</h2>
  ${dmrunCards}
</section>

<section>
  <h2>${escapeHtml(d.serversHubHeading)}</h2>
  <p class="muted" style="margin:-4px 0 12px">${escapeHtml(d.serversHubLead)}</p>
  ${renderByondServerTable(byondServers, locale)}
</section>`;

  const canonicalPath = localizedHref("/servers", explicitLocale);
  const itemListElements = [
    ...dmrunServers.slice(0, 10).map((s, i) => ({
      "@type": "ListItem",
      position: i + 1,
      name: s.name,
      url: `${canonical}${localizedHref(`/servers/${encodeURIComponent(s.id)}`, explicitLocale)}`,
    })),
    ...byondServers.slice(0, 20).map((s, i) => ({
      "@type": "ListItem",
      position: Math.min(dmrunServers.length, 10) + i + 1,
      name: s.name,
      url: `${canonical}${localizedHref(`/games/${DEFAULT_BYOND_GAME_PATH}`, explicitLocale)}`,
    })),
  ];

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath: "/servers",
    explicitLocale,
    locale,
    title: d.serversTitle,
    description: truncateText(`${d.serversLead} (${totalServers} ${d.serversWord}, ${totalPlayers} ${d.playersWord})`, 160),
    activeNav: "servers",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: d.navServers, item: `${canonical}${canonicalPath}` },
          ],
        },
        {
          "@type": "ItemList",
          name: d.serversH1,
          numberOfItems: itemListElements.length,
          itemListElement: itemListElements,
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary, explicitLocale === null);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoServerDetailPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  rawServerId: string,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  let serverId: string;
  try {
    serverId = decodeURIComponent(rawServerId);
  } catch {
    serverId = rawServerId;
  }

  const dir = await fetchDirectorySnapshot(env, ctx, canonical);
  const srv = dir.servers.find((s) => s.id === serverId);
  if (!srv) {
    const html = renderSeoLayout({
      canonicalOrigin: canonical,
      basePath: "/servers",
      explicitLocale,
      locale,
      title: d.serverNotFoundTitle,
      description: d.serverNotFoundLead,
      activeNav: "servers",
      robots: "noindex, follow",
      bodyHtml: `<section class="dm-panel">
  <h1>${escapeHtml(d.serverNotFoundH1)}</h1>
  <p class="lead">${escapeHtml(d.serverNotFoundLead)} (<code>${escapeHtml(serverId)}</code>)</p>
  <div class="actions">
    <a class="dm-btn primary" href="${escapeHtml(localizedHref("/servers", explicitLocale))}">${escapeHtml(d.allServers)}</a>
    <a class="dm-btn" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
  </div>
</section>`,
    });
    return makeSeoHtmlResponse(html, 404, "no-store", `${canonical}${localizedHref("/servers", explicitLocale)}`, true, explicitLocale === null);
  }

  const adult = isAdultDirectoryEntry(srv);
  const basePath = `/servers/${encodeURIComponent(srv.id)}`;
  const canonicalPath = localizedHref(basePath, explicitLocale);
  const webHref = safeHref(srv.web_url);
  const addrHref = safeHref(srv.address);
  const banner = safeHref(srv.banner_url);
  const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players}` : `${srv.players}`;
  const lastSeen = formatIsoDate(srv.last_seen_ms);

  const bodyHtml = `<section class="dm-panel">
  ${banner ? `<img class="banner" style="margin-bottom:14px" src="${escapeHtml(banner)}" alt="${escapeHtml(srv.name)}">` : ""}
  <h1>${escapeHtml(srv.name)}</h1>
  ${srv.tagline ? `<p class="lead">${escapeHtml(srv.tagline)}</p>` : ""}
  <div class="meta" style="margin-bottom:14px">
    <span class="tag${srv.online ? " ok" : ""}">${escapeHtml(srv.online ? d.onlineBadge : d.offlineBadge)} · ${escapeHtml(playersLabel)} ${escapeHtml(d.playersWord)}</span>
    ${srv.codebase ? `<span class="tag">${escapeHtml(srv.codebase)}</span>` : ""}
    ${srv.language ? `<span class="tag">${escapeHtml(srv.language)}</span>` : ""}
    ${srv.tags.map((t) => `<span class="tag">${escapeHtml(t)}</span>`).join("")}
  </div>
  <div class="actions">
    ${webHref ? `<a class="dm-btn primary" href="${escapeHtml(webHref)}" rel="noopener">${escapeHtml(d.playInBrowser)}</a>` : ""}
    <a class="dm-btn" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/servers", explicitLocale))}">${escapeHtml(d.allServers)}</a>
  </div>
  <div class="stats">
    ${addrHref ? `<span>${escapeHtml(d.serverAddressLabel)}: <code>${escapeHtml(srv.address)}</code></span>` : ""}
    ${lastSeen ? `<span>${escapeHtml(d.serverLastSeenLabel)}: <strong>${escapeHtml(lastSeen)}</strong></span>` : ""}
  </div>
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath,
    explicitLocale,
    locale,
    title: `${srv.name} — DMRun`,
    description: truncateText(
      `${srv.name}${srv.tagline ? ` — ${srv.tagline}` : ""} (${srv.codebase || "DMRun"}, ${playersLabel} ${d.playersWord}).`,
      160,
    ),
    activeNav: "servers",
    robots: secondary || adult ? "noindex, follow" : "index, follow",
    ogImage: banner || `${canonical}/brand/og-cover.png`,
    jsonLd: {
      "@context": "https://schema.org",
      "@type": "BreadcrumbList",
      itemListElement: [
        { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
        { "@type": "ListItem", position: 2, name: d.navServers, item: `${canonical}${localizedHref("/servers", explicitLocale)}` },
        { "@type": "ListItem", position: 3, name: srv.name, item: `${canonical}${canonicalPath}` },
      ],
    },
    bodyHtml,
  });

  return makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary || adult, explicitLocale === null);
}

// ---------------------------------------------------------------------------
// Games Hub & Per-Game Pages
// ---------------------------------------------------------------------------

export async function handleSeoGamesIndexPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const queryGame = url.searchParams.get("game");
  if (queryGame && queryGame.trim()) {
    const validated = validateByondGamePath(queryGame.trim());
    if (validated) {
      return Response.redirect(`${url.origin}${localizedHref(`/games/${validated}`, explicitLocale)}`, 302);
    }
  }

  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/games?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const [dirRes, ss13Res] = await Promise.allSettled([
    fetchDirectorySnapshot(env, ctx, canonical),
    fetchByondHubSnapshot(env, ctx, canonical, DEFAULT_BYOND_GAME_PATH),
  ]);

  const dmrunServers = (dirRes.status === "fulfilled" ? dirRes.value.servers : []).filter(
    (s) => s.online && !isAdultDirectoryEntry(s),
  );
  const ss13Servers = (ss13Res.status === "fulfilled" ? ss13Res.value.servers : []).filter(
    (s) => !isAdultDirectoryEntry(s),
  );
  const ss13Players = ss13Servers.reduce((acc, s) => acc + (s.players || 0), 0);

  const ss13Href = localizedHref(`/games/${DEFAULT_BYOND_GAME_PATH}`, explicitLocale);
  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(d.gamesH1)}</h1>
  <p class="lead">${escapeHtml(d.gamesLead)}</p>
  <form class="lookup" method="get" action="${escapeHtml(localizedHref("/games", explicitLocale))}">
    <input type="text" name="game" placeholder="${escapeHtml(d.gamesSearchPlaceholder)}" aria-label="${escapeHtml(d.gamesSearchPlaceholder)}">
    <button class="dm-btn primary" type="submit">${escapeHtml(d.gamesSearchBtn)}</button>
  </form>
</section>

<section>
  <h2>${escapeHtml(d.gamesFeaturedHeading)}</h2>
  <div class="grid">
    <article class="card">
      <h3><a href="${escapeHtml(ss13Href)}">Space Station 13 (SS13)</a></h3>
      <p>${escapeHtml(d.gamesSs13Desc)}</p>
      <div class="meta">
        <span class="tag ok">${ss13Servers.length} ${escapeHtml(d.serversWord)} · ${ss13Players} ${escapeHtml(d.playersWord)}</span>
        <span class="tag">${DEFAULT_BYOND_GAME_PATH}</span>
      </div>
      <div class="actions">
        <a class="dm-btn primary" href="${escapeHtml(ss13Href)}">${escapeHtml(d.gamesSs13Btn)}</a>
        <a class="dm-btn" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
      </div>
    </article>
    <article class="card">
      <h3><a href="${escapeHtml(localizedHref("/servers", explicitLocale))}">${escapeHtml(d.gamesNativeTitle)}</a></h3>
      <p>${escapeHtml(d.gamesNativeDesc)}</p>
      <div class="meta">
        <span class="tag ok">${dmrunServers.length} ${escapeHtml(d.serversWord)}</span>
        <span class="tag">WebGPU · Vulkan · DX12</span>
      </div>
      <div class="actions">
        <a class="dm-btn primary" href="${escapeHtml(localizedHref("/servers", explicitLocale))}">${escapeHtml(d.gamesNativeBtn)}</a>
        <a class="dm-btn" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
      </div>
    </article>
  </div>
</section>`;

  const canonicalPath = localizedHref("/games", explicitLocale);
  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath: "/games",
    explicitLocale,
    locale,
    title: d.gamesTitle,
    description: truncateText(`${d.gamesLead} Space Station 13: ${ss13Servers.length} ${d.serversWord}, ${ss13Players} ${d.playersWord}.`, 160),
    activeNav: "games",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@type": "CollectionPage",
      name: d.gamesH1,
      url: `${canonical}${canonicalPath}`,
      description: d.gamesLead,
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary, explicitLocale === null);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoGameDetailPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  rawAuthor: string,
  rawGame: string,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const validated = validateByondGamePath(`${rawAuthor}/${rawGame}`);
  if (!validated) {
    const html = renderSeoLayout({
      canonicalOrigin: canonical,
      basePath: "/games",
      explicitLocale,
      locale,
      title: d.gameInvalidTitle,
      description: d.gameInvalidLead,
      activeNav: "games",
      robots: "noindex, follow",
      bodyHtml: `<section class="dm-panel">
  <h1>${escapeHtml(d.gameInvalidH1)}</h1>
  <p class="lead">${escapeHtml(d.gameInvalidLead)}</p>
  <div class="actions"><a class="dm-btn primary" href="${escapeHtml(localizedHref("/games", explicitLocale))}">${escapeHtml(d.gameBackBtn)}</a></div>
</section>`,
    });
    return makeSeoHtmlResponse(html, 404, "no-store", `${canonical}${localizedHref("/games", explicitLocale)}`, true, explicitLocale === null);
  }

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/game/${encodeURIComponent(validated)}?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const feed = await fetchByondHubSnapshot(env, ctx, canonical, validated);
  const sfwServers = feed.servers.filter((s) => !isAdultDirectoryEntry(s)).sort((a, b) => b.players - a.players);
  const totalPlayers = sfwServers.reduce((acc, s) => acc + (s.players || 0), 0);
  const isDefaultSs13 = validated.toLowerCase() === DEFAULT_BYOND_GAME_PATH.toLowerCase();
  const displayName =
    feed.hub_name && feed.hub_name !== "BYOND Hub"
      ? feed.hub_name
      : isDefaultSs13
        ? "Space Station 13"
        : validated.split("/")[1] || validated;
  const basePath = `/games/${validated}`;
  const canonicalPath = localizedHref(basePath, explicitLocale);
  const shouldNoindex = secondary || (!isDefaultSs13 && sfwServers.length === 0);

  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(displayName)} — ${escapeHtml(d.navServers)}</h1>
  <p class="lead">${escapeHtml(d.serversHubLead)} (<code>${escapeHtml(validated)}</code>)</p>
  <div class="actions">
    <a class="dm-btn primary" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/servers", explicitLocale))}">${escapeHtml(d.allServers)}</a>
  </div>
  <div class="stats">
    <span><strong>${sfwServers.length}</strong> ${escapeHtml(d.statLiveSfw)}</span>
    <span><strong>${totalPlayers}</strong> ${escapeHtml(d.statPlayersOnline)}</span>
    <span><code>${escapeHtml(validated)}</code></span>
  </div>
</section>

<section>
  <h2>${escapeHtml(d.gameOnlineHeading)}</h2>
  ${renderByondServerTable(sfwServers, locale)}
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath,
    explicitLocale,
    locale,
    title: `${displayName} (${sfwServers.length}) — ${d.navServers} · DMRun`,
    description: truncateText(
      `${displayName} (${validated}): ${sfwServers.length} ${d.serversWord}, ${totalPlayers} ${d.playersWord}. ${d.serversHubLead}`,
      160,
    ),
    activeNav: "games",
    robots: shouldNoindex ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: d.navGames, item: `${canonical}${localizedHref("/games", explicitLocale)}` },
            { "@type": "ListItem", position: 3, name: displayName, item: `${canonical}${canonicalPath}` },
          ],
        },
        {
          "@type": "VideoGame",
          name: displayName,
          url: `${canonical}${canonicalPath}`,
          gamePlatform: ["Windows", "Linux", "Web Browser"],
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, shouldNoindex, explicitLocale === null);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

// ---------------------------------------------------------------------------
// Download Page
// ---------------------------------------------------------------------------

export async function handleSeoDownloadPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/download?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  let manifest: ReleaseManifest | null = null;
  try {
    const relResp = await handleListReleases(new Request(`${canonical}/api/v1/releases`, { method: "GET" }), env, ctx);
    if (relResp.ok) {
      manifest = (await relResp.json()) as ReleaseManifest;
    }
  } catch {
    manifest = null;
  }

  const version = manifest?.version || env.RELEASE_VERSION || "latest";
  const published = formatIsoDate(manifest?.published_at);
  const artifacts: ReleaseArtifact[] = Array.isArray(manifest?.artifacts) ? manifest.artifacts : [];
  const isZh = locale === "zh-Hans" || locale === "zh-Hant";
  const changelogHref = localizedHref("/changelog", explicitLocale);

  const artifactCards =
    artifacts.length > 0
      ? `<div class="grid">${artifacts
          .map((art) => {
            const globalHref = safeHref(art.urls?.global || art.url);
            const cnHref = safeHref(art.urls?.cn);
            const title = (isZh && art.label_zh) ? art.label_zh : (art.label || art.filename);
            return `<article class="card">
  <h3>${escapeHtml(title)}</h3>
  <p>${escapeHtml(art.filename)} · ${escapeHtml(art.arch.toUpperCase())} · ${escapeHtml(formatBytes(art.size_bytes))}</p>
  <div class="meta">
    <span class="tag">${escapeHtml(art.platform)}</span>
    <span class="tag">${escapeHtml(art.format)}</span>
    ${art.sha256 ? `<span class="tag">SHA-256: ${escapeHtml(art.sha256.slice(0, 12))}…</span>` : ""}
  </div>
  <div class="actions">
    ${globalHref ? `<a class="dm-btn primary" href="${escapeHtml(globalHref)}">${escapeHtml(d.downloadGlobalBtn)}</a>` : ""}
    ${cnHref && cnHref !== globalHref ? `<a class="dm-btn" href="${escapeHtml(cnHref)}">${escapeHtml(d.downloadChinaBtn)}</a>` : ""}
  </div>
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">${escapeHtml(d.downloadEmpty)}</p>`;

  const latestNotesHtml = manifest?.release_notes?.trim()
    ? `<section>
  <h2>${escapeHtml(d.downloadWhatsNewHeading)} (v${escapeHtml(version)})</h2>
  <article class="card">
    <div class="notes">${renderSafeMarkdown(stripPgpSignature(manifest.release_notes))}</div>
    <div class="actions"><a class="dm-btn" href="${escapeHtml(changelogHref)}">${escapeHtml(d.downloadViewAllChangelog)}</a></div>
  </article>
</section>`
    : "";

  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(d.downloadH1)}</h1>
  <p class="lead">${escapeHtml(d.downloadLead)}</p>
  <div class="actions">
    <a class="dm-btn primary" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.downloadBrowserBtn)}</a>
    <a class="dm-btn" href="${escapeHtml(changelogHref)}">${escapeHtml(d.navChangelog)} (v${escapeHtml(version)})</a>
    <a class="dm-btn" href="https://github.com/sernseek/dmrun/releases" rel="noopener">${escapeHtml(d.changelogAllReleasesBtn)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/mirrors", explicitLocale))}">${escapeHtml(d.navMirrors)}</a>
  </div>
  <div class="stats">
    <span>${escapeHtml(d.downloadLatestLabel)}: <strong>v${escapeHtml(version)}</strong></span>
    ${published ? `<span>${escapeHtml(d.downloadReleasedLabel)}: <strong>${escapeHtml(published)}</strong></span>` : ""}
    <span>${escapeHtml(d.downloadLicenseLabel)}: <strong>MIT</strong></span>
  </div>
</section>

<section>
  <h2>${escapeHtml(d.downloadInstallersHeading)} (v${escapeHtml(version)})</h2>
  ${artifactCards}
</section>

${latestNotesHtml}

<section>
  <h2>${escapeHtml(d.downloadToolingHeading)}</h2>
  <div class="grid">
    <article class="card">
      <h3>VS Code / Cursor / Windsurf / VSCodium</h3>
      <p>${escapeHtml(d.downloadVscodeDesc)}</p>
      <div class="actions">
        <a class="dm-btn" href="https://marketplace.visualstudio.com/items?itemName=DMRun.vscode-dmrun" rel="noopener">VS Code Marketplace</a>
        <a class="dm-btn" href="https://open-vsx.org/extension/dmrun/vscode-dmrun" rel="noopener">Open VSX</a>
      </div>
    </article>
    <article class="card">
      <h3>AI Coding Assistants (MCP)</h3>
      <p>${escapeHtml(d.downloadMcpDesc)}</p>
      <code>npx -y @dmrun/mcp@latest install-plugin</code>
    </article>
  </div>
</section>`;

  const canonicalPath = localizedHref("/download", explicitLocale);
  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath: "/download",
    explicitLocale,
    locale,
    title: `${d.downloadTitle} (v${version})`,
    description: truncateText(`v${version} — ${d.downloadLead}`, 160),
    activeNav: "download",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: d.navDownload, item: `${canonical}${canonicalPath}` },
          ],
        },
        {
          "@type": "SoftwareApplication",
          name: "DMRun",
          softwareVersion: version,
          applicationCategory: "GameApplication",
          operatingSystem: "Windows 10/11 (x64), Linux (x64)",
          url: `${canonical}${canonicalPath}`,
          downloadUrl: `${canonical}${canonicalPath}`,
          releaseNotes: `${canonical}${changelogHref}`,
          image: `${canonical}/brand/og-cover.png`,
          license: "https://github.com/sernseek/dmrun/blob/main/LICENSE",
          offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(html, 200, SEO_DOWNLOAD_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary, explicitLocale === null);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

// ---------------------------------------------------------------------------
// Full Paginated Changelog (/changelog, /changelog?page=N) & Single Release (/changelog/:tag)
// ---------------------------------------------------------------------------

export async function handleSeoChangelogPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const rawKind = (url.searchParams.get("kind") || "all").toLowerCase();
  const kind: "all" | "client" | "tooling" =
    rawKind === "client" || rawKind === "tooling" ? rawKind : "all";
  const rawPage = Number.parseInt(url.searchParams.get("page") || "1", 10);
  const reqPage = Number.isFinite(rawPage) && rawPage >= 1 ? rawPage : 1;

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/changelog?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&k=${kind}&p=${reqPage}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const allReleases = await fetchAllReleasesCatalog(env, ctx, canonical);
  const filtered = kind === "all" ? allReleases : allReleases.filter((r) => r.kind === kind);
  const totalCount = filtered.length;
  const totalPages = Math.max(1, Math.ceil(totalCount / CHANGELOG_PAGE_SIZE));
  const page = Math.min(reqPage, totalPages);
  const startIdx = (page - 1) * CHANGELOG_PAGE_SIZE;
  const slice = filtered.slice(startIdx, startIdx + CHANGELOG_PAGE_SIZE);
  const latestClient = allReleases.find((r) => r.kind === "client") ?? allReleases[0];
  const latestVersion = latestClient?.version || env.RELEASE_VERSION || "latest";

  const basePath = "/changelog";
  const pageHref = (p: number, k: "all" | "client" | "tooling" = kind): string => {
    const params = new URLSearchParams();
    if (k !== "all") params.set("kind", k);
    if (p > 1) params.set("page", String(p));
    const qs = params.toString();
    return `${localizedHref(basePath, explicitLocale)}${qs ? `?${qs}` : ""}`;
  };

  const clientCount = allReleases.filter((r) => r.kind === "client").length;
  const toolingCount = allReleases.filter((r) => r.kind === "tooling").length;

  const filterHtml = `<div class="actions" style="margin-top:14px">
    <a class="dm-btn sm" href="${escapeHtml(pageHref(1, "all"))}"${kind === "all" ? ' aria-current="true"' : ""}>${escapeHtml(d.changelogFilterAll)} (${allReleases.length})</a>
    <a class="dm-btn sm" href="${escapeHtml(pageHref(1, "client"))}"${kind === "client" ? ' aria-current="true"' : ""}>${escapeHtml(d.changelogFilterClient)} (${clientCount})</a>
    <a class="dm-btn sm" href="${escapeHtml(pageHref(1, "tooling"))}"${kind === "tooling" ? ' aria-current="true"' : ""}>${escapeHtml(d.changelogFilterTooling)} (${toolingCount})</a>
  </div>`;

  const tocHtml =
    slice.length > 0
      ? `<div class="meta" style="margin-top:12px">${slice
          .map((rel, idx) => {
            const isLatest = page === 1 && idx === 0 && kind !== "tooling" && rel.kind === "client";
            return `<a class="tag${isLatest ? " ok" : ""}" href="${escapeHtml(localizedHref(`/changelog/${encodeURIComponent(rel.tag)}`, explicitLocale))}">${escapeHtml(rel.tag)}</a>`;
          })
          .join("")}</div>`
      : "";

  const entriesHtml =
    slice.length > 0
      ? `<div class="stack">${slice
          .map((rel, idx) => {
            const detailHref = localizedHref(`/changelog/${encodeURIComponent(rel.tag)}`, explicitLocale);
            const date = formatIsoDate(rel.publishedAt);
            const isLatest = page === 1 && idx === 0 && kind !== "tooling" && rel.kind === "client";
            const notesHtml = rel.notes.trim()
              ? `<div class="notes">${renderSafeMarkdown(rel.notes)}</div>`
              : `<p class="muted">${escapeHtml(rel.name)}${date ? ` (${escapeHtml(date)})` : ""}</p>`;
            const dlButtons = rel.assets
              .slice(0, 3)
              .map((art) => {
                const href = safeHref(art.url);
                if (!href) return "";
                return `<a class="dm-btn sm" href="${escapeHtml(href)}">${escapeHtml(art.name)}</a>`;
              })
              .filter(Boolean)
              .join("");

            return `<article class="card" id="${escapeHtml(rel.tag)}">
  <div style="display:flex;justify-content:space-between;align-items:center;gap:10px;flex-wrap:wrap">
    <h2><a href="${escapeHtml(detailHref)}" style="color:var(--fg)">${escapeHtml(rel.name)}</a></h2>
    <div class="meta">
      ${isLatest ? `<span class="tag ok">${escapeHtml(d.latestBadge)}</span>` : ""}
      <span class="tag accent">${escapeHtml(rel.kind === "tooling" ? d.changelogKindTooling : d.changelogKindClient)}</span>
      ${date ? `<span class="tag">${escapeHtml(date)}</span>` : ""}
      <a class="tag" href="${escapeHtml(rel.htmlUrl)}" rel="noopener">${escapeHtml(rel.tag)}</a>
    </div>
  </div>
  ${notesHtml}
  <div class="actions">
    <a class="dm-btn sm primary" href="${escapeHtml(detailHref)}">${escapeHtml(d.changelogReadDetails)}</a>
    ${dlButtons}
  </div>
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">${escapeHtml(d.downloadEmpty)}</p>`;

  const pageNumbers: string[] = [];
  for (let p = 1; p <= totalPages; p++) {
    pageNumbers.push(
      `<a class="dm-btn sm" href="${escapeHtml(pageHref(p))}"${p === page ? ' aria-current="true"' : ""}>${p}</a>`,
    );
  }
  const pagerHtml =
    totalPages > 1
      ? `<nav class="pager" aria-label="Pagination">
  <div>${page > 1 ? `<a class="dm-btn sm" href="${escapeHtml(pageHref(page - 1))}">← ${escapeHtml(d.changelogPrevPage)}</a>` : ""}</div>
  <div class="pager-pages"><span class="muted" style="font-size:12.5px;margin-right:4px">${escapeHtml(d.changelogPageInfo)} ${page}/${totalPages}</span>${pageNumbers.join("")}</div>
  <div>${page < totalPages ? `<a class="dm-btn sm" href="${escapeHtml(pageHref(page + 1))}">${escapeHtml(d.changelogNextPage)} →</a>` : ""}</div>
</nav>`
      : "";

  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(d.changelogH1)}</h1>
  <p class="lead">${escapeHtml(d.changelogLead)}</p>
  <div class="actions">
    <a class="dm-btn primary" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)} (v${escapeHtml(latestVersion)})</a>
    <a class="dm-btn" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
    <a class="dm-btn" href="https://github.com/sernseek/dmrun/releases" rel="noopener">${escapeHtml(d.changelogAllReleasesBtn)}</a>
  </div>
  ${filterHtml}
  ${tocHtml}
</section>

<section>
  <h2>${escapeHtml(d.changelogRecentHeading)} (${totalCount})</h2>
  ${entriesHtml}
  ${pagerHtml}
</section>`;

  const canonicalQuery = kind === "all" && page > 1 ? `?page=${page}` : "";
  const canonicalPath = localizedHref(basePath, explicitLocale);
  const prevUrl = page > 1 ? `${canonical}${pageHref(page - 1)}` : undefined;
  const nextUrl = page < totalPages ? `${canonical}${pageHref(page + 1)}` : undefined;
  const shouldNoindex = secondary || kind !== "all";

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath,
    explicitLocale,
    locale,
    canonicalQuery,
    title: page > 1 ? `${d.changelogTitle} (${d.changelogPageInfo} ${page})` : `${d.changelogTitle} (v${latestVersion})`,
    description: truncateText(`v${latestVersion} — ${d.changelogLead}`, 160),
    activeNav: "changelog",
    robots: shouldNoindex ? "noindex, follow" : "index, follow",
    prevUrl,
    nextUrl,
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: d.navChangelog, item: `${canonical}${canonicalPath}` },
          ],
        },
        {
          "@type": "CollectionPage",
          name: d.changelogH1,
          url: `${canonical}${canonicalPath}${canonicalQuery}`,
          description: d.changelogLead,
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(
      html,
      200,
      SEO_DOWNLOAD_CACHE_CONTROL,
      `${canonical}${canonicalPath}${canonicalQuery}`,
      shouldNoindex,
      explicitLocale === null,
    );
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoChangelogDetailPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  rawTag: string,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  let tag: string;
  try {
    tag = decodeURIComponent(rawTag).trim();
  } catch {
    tag = rawTag.trim();
  }

  const allReleases = await fetchAllReleasesCatalog(env, ctx, canonical);
  const idx = allReleases.findIndex((r) => r.tag === tag || r.tag.toLowerCase() === tag.toLowerCase());
  const rel = idx >= 0 ? allReleases[idx] : undefined;

  if (!rel) {
    const html = renderSeoLayout({
      canonicalOrigin: canonical,
      basePath: "/changelog",
      explicitLocale,
      locale,
      title: d.changelogNotFoundTitle,
      description: d.changelogNotFoundLead,
      activeNav: "changelog",
      robots: "noindex, follow",
      bodyHtml: `<section class="dm-panel">
  <h1>${escapeHtml(d.changelogNotFoundH1)}</h1>
  <p class="lead">${escapeHtml(d.changelogNotFoundLead)} (<code>${escapeHtml(tag)}</code>)</p>
  <div class="actions"><a class="dm-btn primary" href="${escapeHtml(localizedHref("/changelog", explicitLocale))}">${escapeHtml(d.changelogBackToList)}</a></div>
</section>`,
    });
    return makeSeoHtmlResponse(html, 404, "no-store", `${canonical}${localizedHref("/changelog", explicitLocale)}`, true, explicitLocale === null);
  }

  const newer = idx > 0 ? allReleases[idx - 1] : undefined;
  const older = idx < allReleases.length - 1 ? allReleases[idx + 1] : undefined;
  const date = formatIsoDate(rel.publishedAt);
  const basePath = `/changelog/${encodeURIComponent(rel.tag)}`;
  const canonicalPath = localizedHref(basePath, explicitLocale);
  const notesHtml = rel.notes.trim()
    ? `<div class="notes">${renderSafeMarkdown(rel.notes)}</div>`
    : `<p class="muted">${escapeHtml(rel.name)}${date ? ` (${escapeHtml(date)})` : ""}</p>`;

  const assetsHtml =
    rel.assets.length > 0
      ? `<section>
  <h2>${escapeHtml(d.changelogAssetsHeading)}</h2>
  <div class="table-wrap">
    <table>
      <thead><tr><th>File</th><th>Size</th><th>${escapeHtml(d.navDownload)}</th></tr></thead>
      <tbody>${rel.assets
        .map((a) => {
          const href = safeHref(a.url);
          return `<tr><td><code>${escapeHtml(a.name)}</code></td><td style="white-space:nowrap">${escapeHtml(formatBytes(a.sizeBytes))}</td><td style="white-space:nowrap">${href ? `<a class="dm-btn sm" href="${escapeHtml(href)}">${escapeHtml(d.navDownload)}</a>` : "—"}</td></tr>`;
        })
        .join("\n")}</tbody>
    </table>
  </div>
</section>`
      : "";

  const bodyHtml = `<section class="dm-panel">
  <div class="meta" style="margin-bottom:10px">
    <a class="tag" href="${escapeHtml(localizedHref("/changelog", explicitLocale))}">← ${escapeHtml(d.changelogBackToList)}</a>
    <span class="tag accent">${escapeHtml(rel.kind === "tooling" ? d.changelogKindTooling : d.changelogKindClient)}</span>
    ${idx === 0 ? `<span class="tag ok">${escapeHtml(d.latestBadge)}</span>` : ""}
    ${date ? `<span class="tag">${escapeHtml(date)}</span>` : ""}
    <a class="tag" href="${escapeHtml(rel.htmlUrl)}" rel="noopener">${escapeHtml(rel.tag)}</a>
  </div>
  <h1>${escapeHtml(rel.name)}</h1>
  <div class="actions" style="margin-top:12px">
    <a class="dm-btn primary" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
    <a class="dm-btn" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a>
    <a class="dm-btn" href="${escapeHtml(rel.htmlUrl)}" rel="noopener">GitHub</a>
  </div>
</section>

<article class="card">
  ${notesHtml}
</article>

${assetsHtml}

<nav class="pager" aria-label="Release Navigation">
  <div>${newer ? `<a class="dm-btn sm" href="${escapeHtml(localizedHref(`/changelog/${encodeURIComponent(newer.tag)}`, explicitLocale))}">← ${escapeHtml(d.changelogPrevRelease)}: ${escapeHtml(newer.tag)}</a>` : ""}</div>
  <div><a class="dm-btn sm" href="${escapeHtml(localizedHref("/changelog", explicitLocale))}">${escapeHtml(d.changelogBackToList)}</a></div>
  <div>${older ? `<a class="dm-btn sm" href="${escapeHtml(localizedHref(`/changelog/${encodeURIComponent(older.tag)}`, explicitLocale))}">${escapeHtml(d.changelogNextRelease)}: ${escapeHtml(older.tag)} →</a>` : ""}</div>
</nav>`;

  const plainSummary = rel.notes.replace(/[#*`>\[\]()_-]+/g, " ").replace(/\s+/g, " ").trim();
  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath,
    explicitLocale,
    locale,
    title: `${rel.name} (${rel.tag}) — ${d.navChangelog} · DMRun`,
    description: truncateText(plainSummary || `${rel.name} release notes and downloads on DMRun.`, 160),
    activeNav: "changelog",
    robots: secondary ? "noindex, follow" : "index, follow",
    ogType: "article",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: d.navChangelog, item: `${canonical}${localizedHref("/changelog", explicitLocale)}` },
            { "@type": "ListItem", position: 3, name: rel.tag, item: `${canonical}${canonicalPath}` },
          ],
        },
        {
          "@type": "TechArticle",
          headline: `${rel.name} (${rel.tag})`,
          datePublished: rel.publishedAt || undefined,
          url: `${canonical}${canonicalPath}`,
          description: truncateText(plainSummary || rel.name, 200),
          author: { "@type": "Organization", name: "DMRun", url: canonical },
        },
      ],
    },
    bodyHtml,
  });

  return makeSeoHtmlResponse(html, 200, SEO_DOWNLOAD_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary, explicitLocale === null);
}

// ---------------------------------------------------------------------------
// Mirrors Page
// ---------------------------------------------------------------------------

export async function handleSeoMirrorsPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  explicitLocale: SeoLocale | null = null,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const locale = detectSeoLocale(request, explicitLocale);
  const d = seoDict(locale);

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/mirrors?o=${encodeURIComponent(canonical)}&l=${locale}&e=${explicitLocale || ""}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  let mirrors: PublicMirrorEntry[] = [];
  try {
    mirrors = await listHealthyMirrors(env);
  } catch {
    mirrors = [];
  }

  const mirrorCards = mirrors
    .map((m) => {
      const mHref = safeHref(m.url);
      const verified = formatIsoDate(m.last_verified_ms);
      return `<article class="card">
  <h3>${mHref ? `<a href="${escapeHtml(mHref)}" rel="noopener">${escapeHtml(m.operator || m.url)}</a>` : escapeHtml(m.operator || m.url)}</h3>
  ${m.note ? `<p>${escapeHtml(m.note)}</p>` : ""}
  <div class="meta">
    <span class="tag ok">${escapeHtml(d.mirrorsVerifiedBadge)}${verified ? ` · ${escapeHtml(verified)}` : ""}</span>
    <span class="tag">${escapeHtml(d.mirrorsRegionLabel)}: ${escapeHtml(m.region)}</span>
  </div>
  ${mHref ? `<div class="actions"><a class="dm-btn" href="${escapeHtml(mHref)}" rel="noopener">${escapeHtml(d.mirrorsOpenMirrorBtn)}</a></div>` : ""}
</article>`;
    })
    .join("\n");

  const bodyHtml = `<section class="dm-panel">
  <h1>${escapeHtml(d.mirrorsH1)}</h1>
  <p class="lead">${escapeHtml(d.mirrorsLead)}</p>
  <div class="actions">
    <a class="dm-btn primary" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.mirrorsOpenPrimaryBtn)}</a>
    <a class="dm-btn" href="${escapeHtml(localizedHref("/download", explicitLocale))}">${escapeHtml(d.downloadClient)}</a>
    <a class="dm-btn" href="https://github.com/sernseek/dmrun/blob/main/hub/README.md" rel="noopener">${escapeHtml(d.mirrorsHostBtn)}</a>
  </div>
</section>

<section>
  <h2>${escapeHtml(d.mirrorsNodesHeading)} (${mirrors.length + 1})</h2>
  <div class="grid">
    <article class="card">
      <h3><a href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.mirrorsPrimaryTitle)}</a></h3>
      <p>${escapeHtml(d.mirrorsPrimaryDesc)}</p>
      <div class="meta">
        <span class="tag ok">${escapeHtml(d.mirrorsPrimaryBadge)}</span>
        <span class="tag">${escapeHtml(d.mirrorsRegionLabel)}: GLOBAL</span>
      </div>
      <div class="actions"><a class="dm-btn primary" href="/?lang=${encodeURIComponent(locale)}">${escapeHtml(d.openWebLauncher)}</a></div>
    </article>
    ${mirrorCards}
  </div>
</section>`;

  const canonicalPath = localizedHref("/mirrors", explicitLocale);
  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    basePath: "/mirrors",
    explicitLocale,
    locale,
    title: d.mirrorsTitle,
    description: truncateText(d.mirrorsLead, 160),
    activeNav: "mirrors",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@type": "BreadcrumbList",
      itemListElement: [
        { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
        { "@type": "ListItem", position: 2, name: d.navMirrors, item: `${canonical}${canonicalPath}` },
      ],
    },
    bodyHtml,
  });

  const makeResp = () =>
    makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary, explicitLocale === null);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

// ---------------------------------------------------------------------------
// Homepage SPA Shell Live SSR Enhancement
// ---------------------------------------------------------------------------

export async function enhanceHomeHtmlResponse(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
  assetResp: Response,
): Promise<Response> {
  const ct = assetResp.headers.get("Content-Type") || "";
  if (!ct.toLowerCase().includes("text/html")) {
    return assetResp;
  }
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);

  const edgeCache = getEdgeCache();
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v2/home?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) {
      await assetResp.body?.cancel().catch(() => {});
      return cached;
    }
  }

  let html = await assetResp.text();
  if (secondary) {
    html = html.replace(
      /<meta\s+name="robots"\s+content="[^"]*">/i,
      '<meta name="robots" content="noindex, follow">',
    );
  }

  if (html.includes("<!--DMRUN_SEO_LIVE_SERVERS-->")) {
    const [dirRes, ss13Res] = await Promise.allSettled([
      fetchDirectorySnapshot(env, ctx, canonical),
      fetchByondHubSnapshot(env, ctx, canonical, DEFAULT_BYOND_GAME_PATH),
    ]);
    const dmrunServers = (dirRes.status === "fulfilled" ? dirRes.value.servers : [])
      .filter((s) => s.online && !isAdultDirectoryEntry(s))
      .sort((a, b) => b.players - a.players);
    const ss13Servers = (ss13Res.status === "fulfilled" ? ss13Res.value.servers : [])
      .filter((s) => !isAdultDirectoryEntry(s))
      .sort((a, b) => b.players - a.players);

    const items: string[] = [];
    for (const s of dmrunServers.slice(0, 5)) {
      items.push(
        `<li><a href="/servers/${encodeURIComponent(s.id)}" style="color:#ffffff">${escapeHtml(s.name)}</a> — ${s.players} online (${escapeHtml(s.codebase || "DMRun")})</li>`,
      );
    }
    for (const s of ss13Servers.slice(0, Math.max(0, MAX_HOME_LIVE_SERVERS - items.length))) {
      items.push(
        `<li><a href="/games/${DEFAULT_BYOND_GAME_PATH}" style="color:#ffffff">${escapeHtml(s.name)}</a> — ${s.players} online (Space Station 13)</li>`,
      );
    }
    const snippet =
      items.length > 0
        ? `<section aria-label="Live Servers"><h2 style="font-size:16px;margin:16px 0 8px">Live Public Servers (${dmrunServers.length + ss13Servers.length} SFW online)</h2><ul style="margin:0;padding-left:18px;color:#c2c2c2;line-height:1.7">${items.join("")}</ul></section>`
        : "";
    html = html.replace("<!--DMRUN_SEO_LIVE_SERVERS-->", snippet);
  }

  const makeResp = () => {
    const headers = new Headers(assetResp.headers);
    headers.set("Content-Type", "text/html; charset=utf-8");
    headers.set("Cache-Control", SEO_PAGE_CACHE_CONTROL);
    headers.set("Link", `<${canonical}/>; rel="canonical"`);
    headers.delete("Content-Length");
    headers.delete("ETag");
    if (secondary) {
      headers.set("X-Robots-Tag", "noindex, follow");
    }
    return new Response(html, { status: assetResp.status, headers });
  };

  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}
