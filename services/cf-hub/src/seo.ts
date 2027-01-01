// Edge-Rendered SEO Pages, Dynamic Sitemap, Robots & Canonical Routing for DMRun Hub.
// Zero module-level mutable request state; edge-cached via caches.default; strictly SFW-filtered.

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
import { handleListReleaseHistory, handleListReleases } from "./releases.ts";
import type { ReleaseArtifact, ReleaseHistoryEntry, ReleaseManifest } from "./releases.ts";

const DEFAULT_CANONICAL_ORIGIN = "https://dmrun.org";
const SEO_PAGE_CACHE_CONTROL = "public, max-age=120, stale-while-revalidate=300";
const SEO_DOWNLOAD_CACHE_CONTROL = "public, max-age=300, stale-while-revalidate=600";
const SEO_SITEMAP_CACHE_CONTROL = "public, max-age=300, stale-while-revalidate=600";
const SEO_ROBOTS_CACHE_CONTROL = "public, max-age=3600, stale-while-revalidate=86400";
const MAX_SEO_LIVE_SERVERS = 60;
const MAX_HOME_LIVE_SERVERS = 10;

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

export function maybeRedirectWwwToCanonical(request: Request, env: Pick<HubEnv, "HUB_ISSUER" | "GLOBAL_DL_ORIGIN">): Response | null {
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

export function renderSafeMarkdown(raw: string): string {
  const lines = raw.replace(/\r\n?/g, "\n").split("\n");
  const out: string[] = [];
  let inList = false;
  let para: string[] = [];

  const renderInline = (text: string): string => {
    const escaped = escapeHtml(text);
    // Replace inline code spans first so bold/link patterns don't touch code contents.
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

interface SeoPageOptions {
  canonicalOrigin: string;
  canonicalPath: string;
  title: string;
  description: string;
  activeNav: "home" | "servers" | "games" | "download" | "changelog" | "mirrors";
  robots: string;
  ogImage?: string;
  ogType?: string;
  jsonLd?: unknown;
  bodyHtml: string;
}

const SEO_STYLESHEET = `
:root{color-scheme:dark;--bg:#121316;--surface:#181a1f;--surface-2:#1f2229;--line:#2d313b;--fg:#e8ebf2;--muted:#9aa2b2;--accent:#5c94ff;--accent-bg:rgba(92,148,255,.14);--ok:#3dd68c;--ok-bg:rgba(61,214,140,.14)}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.6 system-ui,-apple-system,Segoe UI,Roboto,sans-serif;-webkit-font-smoothing:antialiased}
a{color:var(--accent);text-decoration:none}
a:hover{text-decoration:underline}
.wrap{max-width:1040px;margin:0 auto;padding:0 20px}
header{position:sticky;top:0;z-index:10;background:rgba(18,19,22,.92);backdrop-filter:blur(10px);border-bottom:1px solid var(--line)}
.nav{display:flex;align-items:center;justify-content:space-between;gap:16px;min-height:58px;flex-wrap:wrap;padding:8px 0}
.brand{display:inline-flex;align-items:center;gap:10px;color:var(--fg);font-weight:700;font-size:17px;letter-spacing:-.01em}
.brand:hover{text-decoration:none}
.brand img{width:28px;height:28px;border-radius:6px}
.links{display:flex;align-items:center;gap:6px;flex-wrap:wrap}
.links a{color:var(--muted);padding:6px 11px;border-radius:8px;font-size:14px;font-weight:500}
.links a:hover{color:var(--fg);background:var(--surface-2);text-decoration:none}
.links a.active{color:var(--fg);background:var(--accent-bg)}
main{padding:32px 0 56px}
.hero{background:var(--surface);border:1px solid var(--line);border-radius:14px;padding:24px 26px;margin-bottom:24px}
.hero h1{margin:0 0 8px;font-size:28px;line-height:1.25;letter-spacing:-.02em}
.hero p{margin:0 0 16px;color:var(--muted);max-width:74ch}
.actions{display:flex;gap:10px;flex-wrap:wrap;align-items:center}
.btn{display:inline-flex;align-items:center;gap:8px;padding:9px 16px;border-radius:9px;font-weight:600;font-size:14px;border:1px solid var(--line);background:var(--surface-2);color:var(--fg)}
.btn:hover{text-decoration:none;border-color:#454c5c}
.btn.primary{background:var(--accent);border-color:var(--accent);color:#0b1220}
.btn.primary:hover{filter:brightness(1.06)}
.stats{display:flex;gap:16px;flex-wrap:wrap;margin-top:14px;color:var(--muted);font-size:13px}
.stats strong{color:var(--fg)}
section{margin-top:28px}
section h2{margin:0 0 12px;font-size:20px;letter-spacing:-.01em}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(300px,1fr));gap:14px}
.card{background:var(--surface);border:1px solid var(--line);border-radius:12px;padding:18px;display:flex;flex-direction:column;gap:10px}
.card h3{margin:0;font-size:16px;line-height:1.35}
.card p{margin:0;color:var(--muted);font-size:14px;word-break:break-word}
.meta{display:flex;flex-wrap:wrap;gap:6px;align-items:center}
.pill{display:inline-flex;align-items:center;gap:4px;font-size:12px;padding:2px 8px;border-radius:999px;background:var(--surface-2);border:1px solid var(--line);color:var(--muted)}
.pill.ok{color:var(--ok);background:var(--ok-bg);border-color:rgba(61,214,140,.28)}
.banner{width:100%;aspect-ratio:16/6;object-fit:cover;border-radius:8px;border:1px solid var(--line);background:#0f1014}
.table-wrap{overflow-x:auto;background:var(--surface);border:1px solid var(--line);border-radius:12px}
table{width:100%;border-collapse:collapse;font-size:14px}
th,td{padding:11px 14px;text-align:left;border-bottom:1px solid var(--line);vertical-align:top}
th{color:var(--muted);font-weight:600;font-size:12px;text-transform:uppercase;letter-spacing:.04em;background:var(--surface-2)}
tr:last-child td{border-bottom:0}
code{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12.5px;background:var(--surface-2);padding:2px 6px;border-radius:6px;word-break:break-all}
form.lookup{display:flex;gap:10px;flex-wrap:wrap;margin-top:12px}
form.lookup input{flex:1 1 260px;padding:9px 12px;border-radius:9px;border:1px solid var(--line);background:var(--bg);color:var(--fg);font:inherit}
.notes{color:var(--fg);font-size:14.5px;line-height:1.65}
.notes h3,.notes h4,.notes h5{margin:16px 0 6px;color:var(--fg)}
.notes h3{font-size:16.5px}
.notes h4{font-size:15px}
.notes p{margin:0 0 10px;color:var(--muted)}
.notes ul{margin:0 0 12px;padding-left:20px;color:var(--muted)}
.notes li{margin:4px 0}
.notes li strong,.notes p strong{color:var(--fg)}
.notes hr{border:0;border-top:1px solid var(--line);margin:14px 0}
.stack{display:flex;flex-direction:column;gap:18px}
footer{border-top:1px solid var(--line);padding:24px 0 36px;color:var(--muted);font-size:13px}
.foot{display:flex;justify-content:space-between;gap:16px;flex-wrap:wrap}
.foot a{color:var(--muted)}
.foot a:hover{color:var(--fg)}
`;

function renderSeoLayout(opts: SeoPageOptions): string {
  const canonicalUrl = `${opts.canonicalOrigin}${opts.canonicalPath}`;
  const ogImage = opts.ogImage || `${opts.canonicalOrigin}/brand/og-cover.png`;
  const navItems: Array<{ id: SeoPageOptions["activeNav"]; href: string; label: string }> = [
    { id: "home", href: "/", label: "Web Launcher" },
    { id: "servers", href: "/servers", label: "Servers" },
    { id: "games", href: "/games", label: "Games" },
    { id: "download", href: "/download", label: "Download" },
    { id: "changelog", href: "/changelog", label: "Changelog" },
    { id: "mirrors", href: "/mirrors", label: "Mirrors" },
  ];
  const navHtml = navItems
    .map(
      (item) =>
        `<a href="${item.href}"${item.id === opts.activeNav ? ' class="active" aria-current="page"' : ""}>${item.label}</a>`,
    )
    .join("");
  const jsonLdScript = opts.jsonLd
    ? `<script type="application/ld+json">${safeJsonLd(opts.jsonLd)}</script>`
    : "";

  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark">
<meta name="theme-color" content="#181818">
<title>${escapeHtml(opts.title)}</title>
<meta name="description" content="${escapeHtml(opts.description)}">
<meta name="robots" content="${escapeHtml(opts.robots)}">
<link rel="canonical" href="${escapeHtml(canonicalUrl)}">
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
<style>${SEO_STYLESHEET}</style>
</head>
<body>
<header>
  <div class="wrap nav">
    <a class="brand" href="/">
      <img src="/brand/dmrun-icon-48.png" alt="DMRun" width="28" height="28">
      <span>DMRun</span>
    </a>
    <nav class="links" aria-label="Primary">
      ${navHtml}
      <a href="https://github.com/sernseek/dmrun" rel="noopener">GitHub</a>
    </nav>
  </div>
</header>
<main class="wrap">
${opts.bodyHtml}
</main>
<footer>
  <div class="wrap foot">
    <span>DMRun — Open-source Space Station 13 &amp; DreamMaker engine, web client, and live server directory. Independent project, not affiliated with BYOND.</span>
    <span><a href="/">Launcher</a> · <a href="/servers">Servers</a> · <a href="/games">Games</a> · <a href="/download">Download</a> · <a href="/changelog">Changelog</a> · <a href="/mirrors">Mirrors</a> · <a href="/sitemap.xml">Sitemap</a></span>
  </div>
</footer>
</body>
</html>`;
}

function makeSeoHtmlResponse(
  html: string,
  status: number,
  cacheControl: string,
  canonicalUrl: string,
  noindex: boolean,
): Response {
  const headers: Record<string, string> = {
    "Content-Type": "text/html; charset=utf-8",
    "Cache-Control": cacheControl,
    "Link": `<${canonicalUrl}>; rel="canonical"`,
    "X-Content-Type-Options": "nosniff",
  };
  if (noindex) {
    headers["X-Robots-Tag"] = "noindex, follow";
  }
  return new Response(html, { status, headers });
}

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
  const cacheKey = new Request(`https://seo-cache.dmrun.internal/v1/sitemap?o=${encodeURIComponent(canonical)}`, {
    method: "GET",
  });
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  const dir = await fetchDirectorySnapshot(env, ctx, canonical);
  const sfwServers = dir.servers.filter((s) => s.online && !isAdultDirectoryEntry(s));
  const today = formatIsoDate(getNowMs(env));

  interface SitemapUrl {
    loc: string;
    changefreq: string;
    priority: string;
    lastmod?: string;
  }

  const urls: SitemapUrl[] = [
    { loc: `${canonical}/`, changefreq: "hourly", priority: "1.0", lastmod: today },
    { loc: `${canonical}/servers`, changefreq: "hourly", priority: "0.9", lastmod: today },
    { loc: `${canonical}/games`, changefreq: "daily", priority: "0.9", lastmod: today },
    { loc: `${canonical}/games/${DEFAULT_BYOND_GAME_PATH}`, changefreq: "hourly", priority: "0.9", lastmod: today },
    { loc: `${canonical}/download`, changefreq: "weekly", priority: "0.9", lastmod: today },
    { loc: `${canonical}/changelog`, changefreq: "daily", priority: "0.8", lastmod: today },
    { loc: `${canonical}/mirrors`, changefreq: "daily", priority: "0.7", lastmod: today },
  ];

  for (const srv of sfwServers) {
    urls.push({
      loc: `${canonical}/servers/${encodeURIComponent(srv.id)}`,
      changefreq: "hourly",
      priority: "0.8",
      lastmod: formatIsoDate(srv.last_seen_ms) || today,
    });
  }

  const body =
    `<?xml version="1.0" encoding="UTF-8"?>\n` +
    `<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">\n` +
    urls
      .map(
        (u) =>
          `  <url>\n` +
          `    <loc>${escapeXml(u.loc)}</loc>\n` +
          (u.lastmod ? `    <lastmod>${escapeXml(u.lastmod)}</lastmod>\n` : "") +
          `    <changefreq>${u.changefreq}</changefreq>\n` +
          `    <priority>${u.priority}</priority>\n` +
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

function renderByondServerTable(servers: ByondHubServer[]): string {
  if (servers.length === 0) {
    return `<p class="muted">No live public servers returned right now. Open the <a href="/">DMRun Web Launcher</a> to refresh live hub status.</p>`;
  }
  const rows = servers
    .slice(0, MAX_SEO_LIVE_SERVERS)
    .map((srv) => {
      const desc = truncateText(srv.description || srv.tagline || "", 180);
      const connect = safeHref(srv.connect_url || srv.address);
      const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players}` : `${srv.players}`;
      return `<tr>
  <td><strong>${escapeHtml(srv.name)}</strong>${desc ? `<div style="color:var(--muted);font-size:13px;margin-top:3px">${escapeHtml(desc)}</div>` : ""}</td>
  <td style="white-space:nowrap"><strong>${escapeHtml(playersLabel)}</strong></td>
  <td style="white-space:nowrap">${escapeHtml(srv.codebase || "DM")}</td>
  <td style="white-space:nowrap">${connect ? `<a class="btn" style="padding:5px 10px;font-size:12.5px" href="${escapeHtml(connect)}">Connect</a>` : "—"}</td>
</tr>`;
    })
    .join("\n");

  return `<div class="table-wrap">
<table>
  <thead><tr><th>Server</th><th>Players</th><th>Codebase</th><th>Join</th></tr></thead>
  <tbody>${rows}</tbody>
</table>
</div>`;
}

export async function handleSeoServersPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/servers?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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
            const detailHref = `/servers/${encodeURIComponent(srv.id)}`;
            const webHref = safeHref(srv.web_url);
            const banner = safeHref(srv.banner_url);
            const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players} online` : `${srv.players} online`;
            return `<article class="card">
  ${banner ? `<img class="banner" src="${escapeHtml(banner)}" alt="${escapeHtml(srv.name)}" loading="lazy">` : ""}
  <h3><a href="${detailHref}">${escapeHtml(srv.name)}</a></h3>
  ${srv.tagline ? `<p>${escapeHtml(truncateText(srv.tagline, 180))}</p>` : ""}
  <div class="meta">
    <span class="pill ok">${escapeHtml(playersLabel)}</span>
    ${srv.codebase ? `<span class="pill">${escapeHtml(srv.codebase)}</span>` : ""}
    ${srv.language ? `<span class="pill">${escapeHtml(srv.language)}</span>` : ""}
  </div>
  <div class="actions">
    ${webHref ? `<a class="btn primary" href="${escapeHtml(webHref)}" rel="noopener">Play in Browser</a>` : ""}
    <a class="btn" href="${detailHref}">Server Details</a>
  </div>
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">No DMRun native servers currently broadcasting. Host your own via <a href="/download">DMRun</a>.</p>`;

  const bodyHtml = `<section class="hero">
  <h1>Live Space Station 13 &amp; DreamMaker Server List</h1>
  <p>Real-time directory of DMRun native community worlds (browser &amp; desktop play) and public SFW Space Station 13 servers from the BYOND Hub. 实时查看 SS13 / DreamMaker 在线社区服务器，支持网页免安装畅玩或原生客户端直连。</p>
  <div class="actions">
    <a class="btn primary" href="/">Open Interactive Web Launcher</a>
    <a class="btn" href="/download">Download Desktop Client</a>
    <a class="btn" href="/games">Browse Games Hub</a>
  </div>
  <div class="stats">
    <span><strong>${totalServers}</strong> live SFW servers</span>
    <span><strong>${totalPlayers}</strong> players online</span>
    <span><strong>${dmrunServers.length}</strong> DMRun native servers</span>
    <span><strong>${byondServers.length}</strong> Space Station 13 Hub servers</span>
  </div>
</section>

<section>
  <h2>DMRun Native Community Servers</h2>
  ${dmrunCards}
</section>

<section>
  <h2>Space Station 13 Live Hub Directory (SFW)</h2>
  <p style="color:var(--muted);margin:-4px 0 14px">Public non-adult servers synced from <a href="/games/${DEFAULT_BYOND_GAME_PATH}">Space Station 13</a>. Use the <a href="/download">DMRun Desktop Client</a> or <a href="/">Web Launcher</a> to connect.</p>
  ${renderByondServerTable(byondServers)}
</section>`;

  const itemListElements = [
    ...dmrunServers.slice(0, 10).map((s, i) => ({
      "@type": "ListItem",
      position: i + 1,
      name: s.name,
      url: `${canonical}/servers/${encodeURIComponent(s.id)}`,
    })),
    ...byondServers.slice(0, 20).map((s, i) => ({
      "@type": "ListItem",
      position: Math.min(dmrunServers.length, 10) + i + 1,
      name: s.name,
      url: `${canonical}/games/${DEFAULT_BYOND_GAME_PATH}`,
    })),
  ];

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath: "/servers",
    title: "Live Space Station 13 (SS13) & DreamMaker Server List — DMRun",
    description: `Browse ${totalServers} live Space Station 13 and DreamMaker servers with ${totalPlayers} players online. Play in browser or connect via DMRun native client. 实时 SS13 / DMRun 在线服务器列表。`,
    activeNav: "servers",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: "Servers", item: `${canonical}/servers` },
          ],
        },
        {
          "@type": "ItemList",
          name: "Live Space Station 13 & DMRun Servers",
          numberOfItems: itemListElements.length,
          itemListElement: itemListElements,
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}/servers`, secondary);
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
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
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
      canonicalPath: "/servers",
      title: "Server Not Found — DMRun Directory",
      description: "The requested DMRun server was not found in the live community directory.",
      activeNav: "servers",
      robots: "noindex, follow",
      bodyHtml: `<section class="hero">
  <h1>Server Not Found</h1>
  <p>No community server with ID <code>${escapeHtml(serverId)}</code> is currently registered in the DMRun directory.</p>
  <div class="actions">
    <a class="btn primary" href="/servers">Browse All Live Servers</a>
    <a class="btn" href="/">Open Web Launcher</a>
  </div>
</section>`,
    });
    return makeSeoHtmlResponse(html, 404, "no-store", `${canonical}/servers`, true);
  }

  const adult = isAdultDirectoryEntry(srv);
  const canonicalPath = `/servers/${encodeURIComponent(srv.id)}`;
  const webHref = safeHref(srv.web_url);
  const addrHref = safeHref(srv.address);
  const banner = safeHref(srv.banner_url);
  const playersLabel = srv.max_players > 0 ? `${srv.players} / ${srv.max_players}` : `${srv.players}`;
  const lastSeen = formatIsoDate(srv.last_seen_ms);

  const bodyHtml = `<section class="hero">
  ${banner ? `<img class="banner" style="margin-bottom:16px" src="${escapeHtml(banner)}" alt="${escapeHtml(srv.name)}">` : ""}
  <h1>${escapeHtml(srv.name)}</h1>
  ${srv.tagline ? `<p>${escapeHtml(srv.tagline)}</p>` : ""}
  <div class="meta" style="margin-bottom:16px">
    <span class="pill${srv.online ? " ok" : ""}">${srv.online ? "Online" : "Offline"} · ${escapeHtml(playersLabel)} players</span>
    ${srv.codebase ? `<span class="pill">Codebase: ${escapeHtml(srv.codebase)}</span>` : ""}
    ${srv.language ? `<span class="pill">Language: ${escapeHtml(srv.language)}</span>` : ""}
    ${srv.tags.map((t) => `<span class="pill">${escapeHtml(t)}</span>`).join("")}
  </div>
  <div class="actions">
    ${webHref ? `<a class="btn primary" href="${escapeHtml(webHref)}" rel="noopener">Play in Browser</a>` : ""}
    <a class="btn" href="/">Open in DMRun Launcher</a>
    <a class="btn" href="/download">Download Desktop Client</a>
    <a class="btn" href="/servers">All Servers</a>
  </div>
  <div class="stats">
    ${addrHref ? `<span>Address: <code>${escapeHtml(srv.address)}</code></span>` : ""}
    ${lastSeen ? `<span>Last seen: <strong>${escapeHtml(lastSeen)}</strong></span>` : ""}
  </div>
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath,
    title: `${srv.name} — DMRun Community Server`,
    description: truncateText(
      `${srv.name}${srv.tagline ? ` — ${srv.tagline}` : ""}. ${srv.codebase || "DreamMaker"} multiplayer server on DMRun (${playersLabel} players). Play in browser or desktop client.`,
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
        { "@type": "ListItem", position: 2, name: "Servers", item: `${canonical}/servers` },
        { "@type": "ListItem", position: 3, name: srv.name, item: `${canonical}${canonicalPath}` },
      ],
    },
    bodyHtml,
  });

  return makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, secondary || adult);
}

export async function handleSeoGamesIndexPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const queryGame = url.searchParams.get("game");
  if (queryGame && queryGame.trim()) {
    const validated = validateByondGamePath(queryGame.trim());
    if (validated) {
      return Response.redirect(`${url.origin}/games/${validated}`, 302);
    }
  }

  const secondary = isSecondaryDmrunHost(url.hostname);
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/games?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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

  const bodyHtml = `<section class="hero">
  <h1>DreamMaker &amp; Space Station 13 Games Hub</h1>
  <p>Explore Space Station 13 (SS13) worlds, DMRun native community realms, and live BYOND Hub games — playable on modern 64-bit Windows, Linux, and WebGPU/WebGL2 browsers. 浏览 SS13、DreamMaker 与 BYOND Hub 热门游戏大厅。</p>
  <form class="lookup" method="get" action="/games">
    <input type="text" name="game" placeholder="Enter BYOND game path, e.g. Exadv1/SpaceStation13" aria-label="BYOND Hub game path">
    <button class="btn primary" type="submit">Browse Game Servers</button>
  </form>
</section>

<section>
  <h2>Featured Games</h2>
  <div class="grid">
    <article class="card">
      <h3><a href="/games/${DEFAULT_BYOND_GAME_PATH}">Space Station 13 (SS13)</a></h3>
      <p>The iconic multiplayer sci-fi station simulation and roleplay sandbox with dozens of active codebases (/tg/station, Goonstation, Monkestation, CM-SS13, NovaSector, and more).</p>
      <div class="meta">
        <span class="pill ok">${ss13Servers.length} SFW servers · ${ss13Players} players</span>
        <span class="pill">${DEFAULT_BYOND_GAME_PATH}</span>
      </div>
      <div class="actions">
        <a class="btn primary" href="/games/${DEFAULT_BYOND_GAME_PATH}">View Live SS13 Servers</a>
        <a class="btn" href="/">Open Launcher</a>
      </div>
    </article>
    <article class="card">
      <h3><a href="/servers">DMRun Native Community Worlds</a></h3>
      <p>High-FPS 64-bit DreamMaker worlds hosted directly on DMRun with zero-install WebGPU/WebGL2 browser play, soft lighting, and full TGUI windows.</p>
      <div class="meta">
        <span class="pill ok">${dmrunServers.length} online worlds</span>
        <span class="pill">Browser + Desktop</span>
      </div>
      <div class="actions">
        <a class="btn primary" href="/servers">Browse Native Directory</a>
        <a class="btn" href="/download">Download Client</a>
      </div>
    </article>
  </div>
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath: "/games",
    title: "DreamMaker & Space Station 13 Games Directory — DMRun",
    description: `Browse Space Station 13 (${ss13Servers.length} live SFW servers, ${ss13Players} players) and DMRun native multiplayer worlds. Play in browser or download the 64-bit DMRun client.`,
    activeNav: "games",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@type": "CollectionPage",
      name: "DreamMaker & Space Station 13 Games Directory",
      url: `${canonical}/games`,
      description: "Live directory of Space Station 13 and DreamMaker multiplayer games supported by DMRun.",
    },
    bodyHtml,
  });

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}/games`, secondary);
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
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);

  const validated = validateByondGamePath(`${rawAuthor}/${rawGame}`);
  if (!validated) {
    const html = renderSeoLayout({
      canonicalOrigin: canonical,
      canonicalPath: "/games",
      title: "Invalid Game Path — DMRun",
      description: "The requested BYOND Hub game path is invalid.",
      activeNav: "games",
      robots: "noindex, follow",
      bodyHtml: `<section class="hero">
  <h1>Invalid Game Path</h1>
  <p>Expected a valid BYOND Hub path such as <code>Exadv1/SpaceStation13</code>.</p>
  <div class="actions"><a class="btn primary" href="/games">Back to Games Hub</a></div>
</section>`,
    });
    return makeSeoHtmlResponse(html, 404, "no-store", `${canonical}/games`, true);
  }

  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/game/${encodeURIComponent(validated)}?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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
  const canonicalPath = `/games/${validated}`;
  // Prevent soft-404 / thin-content indexing of arbitrary empty game paths.
  const shouldNoindex = secondary || (!isDefaultSs13 && sfwServers.length === 0);

  const bodyHtml = `<section class="hero">
  <h1>${escapeHtml(displayName)} — Live Servers</h1>
  <p>Live public SFW server directory for <strong>${escapeHtml(displayName)}</strong> (<code>${escapeHtml(validated)}</code>). Browse active worlds, player counts, and join using the DMRun Desktop Client or Web Launcher.</p>
  <div class="actions">
    <a class="btn primary" href="/">Open in Web Launcher</a>
    <a class="btn" href="/download">Download DMRun Client</a>
    <a class="btn" href="/servers">All Servers</a>
  </div>
  <div class="stats">
    <span><strong>${sfwServers.length}</strong> live SFW servers</span>
    <span><strong>${totalPlayers}</strong> players online</span>
    <span>Hub path: <code>${escapeHtml(validated)}</code></span>
  </div>
</section>

<section>
  <h2>Online Servers</h2>
  ${renderByondServerTable(sfwServers)}
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath,
    title: `${displayName} Live Server List (${sfwServers.length} Online) — DMRun`,
    description: truncateText(
      `Live ${displayName} (${validated}) server list: ${sfwServers.length} active SFW servers and ${totalPlayers} players online. Connect and play with DMRun.`,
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
            { "@type": "ListItem", position: 2, name: "Games", item: `${canonical}/games` },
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

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}${canonicalPath}`, shouldNoindex);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoDownloadPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/download?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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

  const artifactCards =
    artifacts.length > 0
      ? `<div class="grid">${artifacts
          .map((art) => {
            const globalHref = safeHref(art.urls?.global || art.url);
            const cnHref = safeHref(art.urls?.cn);
            return `<article class="card">
  <h3>${escapeHtml(art.label || art.filename)}</h3>
  <p>${escapeHtml(art.label_zh || art.platform)} · ${escapeHtml(art.arch.toUpperCase())} · ${escapeHtml(formatBytes(art.size_bytes))}</p>
  <div class="meta">
    <span class="pill">${escapeHtml(art.platform)}</span>
    <span class="pill">${escapeHtml(art.format)}</span>
  </div>
  ${art.sha256 ? `<p style="font-size:12px">SHA-256: <code>${escapeHtml(art.sha256.slice(0, 24))}…</code></p>` : ""}
  <div class="actions">
    ${globalHref ? `<a class="btn primary" href="${escapeHtml(globalHref)}">Download (Global)</a>` : ""}
    ${cnHref && cnHref !== globalHref ? `<a class="btn" href="${escapeHtml(cnHref)}">China Mirror</a>` : ""}
  </div>
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">Direct installers are available on <a href="https://github.com/sernseek/dmrun/releases">GitHub Releases</a> or inside the <a href="/">DMRun Web Launcher</a>.</p>`;

  const latestNotesHtml = manifest?.release_notes?.trim()
    ? `<section>
  <h2>What&apos;s New in v${escapeHtml(version)}</h2>
  <article class="card">
    <div class="notes">${renderSafeMarkdown(manifest.release_notes)}</div>
    <div class="actions"><a class="btn" href="/changelog">View Full Release History &amp; Changelog</a></div>
  </article>
</section>`
    : "";

  const bodyHtml = `<section class="hero">
  <h1>Download DMRun Desktop Client &amp; Engine</h1>
  <p>Free, open-source (MIT) 64-bit Space Station 13 &amp; DreamMaker client for Windows and Linux — featuring native Vulkan/DX12/OpenGL GPU rendering, soft shadows, built-in replays, multi-language UI, and zero-install WebGPU browser play. 免费开源的 SS13 / DreamMaker 现代客户端下载。</p>
  <div class="actions">
    <a class="btn primary" href="/">Launch in Browser (Zero Install)</a>
    <a class="btn" href="/changelog">Release Notes (v${escapeHtml(version)})</a>
    <a class="btn" href="https://github.com/sernseek/dmrun/releases" rel="noopener">GitHub Releases</a>
    <a class="btn" href="/mirrors">Regional Download Mirrors</a>
  </div>
  <div class="stats">
    <span>Latest version: <strong>v${escapeHtml(version)}</strong></span>
    ${published ? `<span>Released: <strong>${escapeHtml(published)}</strong></span>` : ""}
    <span>License: <strong>MIT Open Source</strong></span>
  </div>
</section>

<section>
  <h2>Desktop Client Installers (v${escapeHtml(version)})</h2>
  ${artifactCards}
</section>

${latestNotesHtml}

<section>
  <h2>Developer &amp; Creator Tooling</h2>
  <div class="grid">
    <article class="card">
      <h3>VS Code / Cursor / Windsurf / VSCodium</h3>
      <p>DreamMaker language support, live debugger, built-in DMM map viewer, and DMI pixel editor.</p>
      <div class="actions">
        <a class="btn" href="https://marketplace.visualstudio.com/items?itemName=DMRun.vscode-dmrun" rel="noopener">VS Code Marketplace</a>
        <a class="btn" href="https://open-vsx.org/extension/dmrun/vscode-dmrun" rel="noopener">Open VSX</a>
      </div>
    </article>
    <article class="card">
      <h3>AI Coding Assistants (MCP)</h3>
      <p>Install DMRun's Antigravity plugin with automatic updates or connect any MCP client via npm.</p>
      <code>npx -y @dmrun/mcp@latest install-plugin</code>
    </article>
  </div>
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath: "/download",
    title: `Download DMRun v${version} — Space Station 13 & DreamMaker Client (Windows & Linux)`,
    description: `Download DMRun v${version} for Windows and Linux or play in your browser. Modern 64-bit GPU-accelerated Space Station 13 & DreamMaker engine with global and China mirrors. 下载 DMRun 桌面客户端。`,
    activeNav: "download",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: "Download", item: `${canonical}/download` },
          ],
        },
        {
          "@type": "SoftwareApplication",
          name: "DMRun",
          softwareVersion: version,
          applicationCategory: "GameApplication",
          operatingSystem: "Windows 10/11 (x64), Linux (x64)",
          url: `${canonical}/download`,
          downloadUrl: `${canonical}/download`,
          releaseNotes: `${canonical}/changelog`,
          image: `${canonical}/brand/og-cover.png`,
          license: "https://github.com/sernseek/dmrun/blob/main/LICENSE",
          offers: { "@type": "Offer", price: "0", priceCurrency: "USD" },
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_DOWNLOAD_CACHE_CONTROL, `${canonical}/download`, secondary);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoChangelogPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/changelog?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
    { method: "GET" },
  );
  const edgeCache = getEdgeCache();
  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(cacheKey);
    if (cached) return cached;
  }

  let latestVersion = env.RELEASE_VERSION || "latest";
  let releases: ReleaseHistoryEntry[] = [];
  try {
    const histResp = await handleListReleaseHistory(
      new Request(`${canonical}/api/v1/releases/history`, { method: "GET" }),
      env,
      ctx,
    );
    if (histResp.ok) {
      const payload = (await histResp.json()) as {
        latest_version?: string;
        releases?: ReleaseHistoryEntry[];
      };
      if (payload.latest_version) latestVersion = payload.latest_version;
      if (Array.isArray(payload.releases)) releases = payload.releases;
    }
  } catch {
    releases = [];
  }

  const tocHtml =
    releases.length > 0
      ? `<div class="meta" style="margin-top:14px">${releases
          .map((rel) => {
            const anchor = `v${rel.version.replace(/[^A-Za-z0-9._-]/g, "")}`;
            return `<a class="pill${rel.is_latest ? " ok" : ""}" href="#${escapeHtml(anchor)}">v${escapeHtml(rel.version)}</a>`;
          })
          .join("")}</div>`
      : "";

  const entriesHtml =
    releases.length > 0
      ? `<div class="stack">${releases
          .map((rel) => {
            const anchor = `v${rel.version.replace(/[^A-Za-z0-9._-]/g, "")}`;
            const date = formatIsoDate(rel.published_at);
            const tag = rel.tag || `v${rel.version}`;
            const notesHtml = rel.release_notes?.trim()
              ? `<div class="notes">${renderSafeMarkdown(rel.release_notes)}</div>`
              : `<p class="muted">Release v${escapeHtml(rel.version)} published${date ? ` on ${escapeHtml(date)}` : ""}.</p>`;
            const ghTagUrl = `https://github.com/sernseek/dmrun/releases/tag/${encodeURIComponent(tag)}`;
            const dlButtons = (rel.artifacts || [])
              .slice(0, 4)
              .map((art) => {
                const href = safeHref(art.urls?.global || art.url);
                if (!href) return "";
                return `<a class="btn" style="padding:6px 11px;font-size:12.5px" href="${escapeHtml(href)}">${escapeHtml(art.label || art.filename)}</a>`;
              })
              .filter(Boolean)
              .join("");

            return `<article class="card" id="${escapeHtml(anchor)}">
  <div style="display:flex;justify-content:space-between;align-items:center;gap:12px;flex-wrap:wrap">
    <h2 style="margin:0;font-size:21px">DMRun v${escapeHtml(rel.version)}</h2>
    <div class="meta">
      ${rel.is_latest ? '<span class="pill ok">Latest</span>' : ""}
      ${date ? `<span class="pill">${escapeHtml(date)}</span>` : ""}
      <a class="pill" href="${escapeHtml(ghTagUrl)}" rel="noopener">${escapeHtml(tag)}</a>
    </div>
  </div>
  ${notesHtml}
  ${dlButtons ? `<div class="actions">${dlButtons}</div>` : ""}
</article>`;
          })
          .join("\n")}</div>`
      : `<p class="muted">See full release history on <a href="https://github.com/sernseek/dmrun/releases" rel="noopener">GitHub Releases</a>.</p>`;

  const bodyHtml = `<section class="hero">
  <h1>DMRun Changelog &amp; Release Notes</h1>
  <p>Latest engine performance improvements, GPU rendering updates, Space Station 13 &amp; BYOND 516 compatibility fixes, and desktop/web client releases. DMRun 引擎、桌面客户端与网页客户端最新更新日志。</p>
  <div class="actions">
    <a class="btn primary" href="/download">Download v${escapeHtml(latestVersion)}</a>
    <a class="btn" href="/">Open Web Launcher</a>
    <a class="btn" href="https://github.com/sernseek/dmrun/releases" rel="noopener">All GitHub Releases</a>
  </div>
  ${tocHtml}
</section>

<section>
  <h2>Recent Releases (${releases.length})</h2>
  ${entriesHtml}
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath: "/changelog",
    title: `DMRun Changelog & Release Notes (Latest v${latestVersion}) — Space Station 13 Engine`,
    description: truncateText(
      `DMRun release notes and changelog (latest v${latestVersion}): 64-bit Space Station 13 engine optimizations, BYOND 516 compatibility, WebGPU & Vulkan client updates. DMRun 最新版本更新日志。`,
      160,
    ),
    activeNav: "changelog",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@graph": [
        {
          "@type": "BreadcrumbList",
          itemListElement: [
            { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
            { "@type": "ListItem", position: 2, name: "Changelog", item: `${canonical}/changelog` },
          ],
        },
        {
          "@type": "CollectionPage",
          name: "DMRun Changelog & Release Notes",
          url: `${canonical}/changelog`,
          description: `Release notes and update history for DMRun (latest v${latestVersion}).`,
        },
      ],
    },
    bodyHtml,
  });

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_DOWNLOAD_CACHE_CONTROL, `${canonical}/changelog`, secondary);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

export async function handleSeoMirrorsPage(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const url = new URL(request.url);
  const canonical = resolveCanonicalOrigin(env);
  const secondary = isSecondaryDmrunHost(url.hostname);
  const cacheKey = new Request(
    `https://seo-cache.dmrun.internal/v1/mirrors?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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
    <span class="pill ok">Verified${verified ? ` · ${escapeHtml(verified)}` : ""}</span>
    <span class="pill">Region: ${escapeHtml(m.region)}</span>
  </div>
  ${mHref ? `<div class="actions"><a class="btn" href="${escapeHtml(mHref)}" rel="noopener">Open Mirror Web Launcher</a></div>` : ""}
</article>`;
    })
    .join("\n");

  const bodyHtml = `<section class="hero">
  <h1>DMRun Global &amp; Regional Web Mirrors</h1>
  <p>Cryptographically verified community edge mirrors accelerate Web Launcher access, live server discovery, and desktop client downloads across regions. 经过 Ed25519 公钥校验的全球与区域加速镜像站，方便国内与海外玩家快速访问和下载客户端。</p>
  <div class="actions">
    <a class="btn primary" href="/">Primary Hub (dmrun.org)</a>
    <a class="btn" href="/download">Download Client</a>
    <a class="btn" href="https://github.com/sernseek/dmrun/blob/main/hub/README.md" rel="noopener">Host a Mirror</a>
  </div>
</section>

<section>
  <h2>Active Verified Nodes (${mirrors.length + 1})</h2>
  <div class="grid">
    <article class="card">
      <h3><a href="${escapeHtml(canonical)}/">DMRun Primary Hub (Global)</a></h3>
      <p>Official Cloudflare edge hub, Web Launcher, server directory, and release distribution.</p>
      <div class="meta">
        <span class="pill ok">Primary</span>
        <span class="pill">Region: GLOBAL</span>
      </div>
      <div class="actions"><a class="btn primary" href="/">Open Primary Launcher</a></div>
    </article>
    ${mirrorCards}
  </div>
</section>`;

  const html = renderSeoLayout({
    canonicalOrigin: canonical,
    canonicalPath: "/mirrors",
    title: "DMRun Web Mirrors & Regional Download Accelerators — DMRun",
    description: `Verified DMRun global and China edge mirrors for faster Web Launcher access, SS13 server directory queries, and desktop client downloads. DMRun 全球与国内加速镜像站列表。`,
    activeNav: "mirrors",
    robots: secondary ? "noindex, follow" : "index, follow",
    jsonLd: {
      "@context": "https://schema.org",
      "@type": "BreadcrumbList",
      itemListElement: [
        { "@type": "ListItem", position: 1, name: "DMRun", item: `${canonical}/` },
        { "@type": "ListItem", position: 2, name: "Mirrors", item: `${canonical}/mirrors` },
      ],
    },
    bodyHtml,
  });

  const makeResp = () => makeSeoHtmlResponse(html, 200, SEO_PAGE_CACHE_CONTROL, `${canonical}/mirrors`, secondary);
  const resp = makeResp();
  if (edgeCache) {
    ctx.waitUntil(edgeCache.put(cacheKey, makeResp()).catch(() => {}));
  }
  return resp;
}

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
    `https://seo-cache.dmrun.internal/v1/home?o=${encodeURIComponent(canonical)}&s=${secondary ? "1" : "0"}`,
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
        `<li><a href="/servers/${encodeURIComponent(s.id)}" style="color:#e6e8ee">${escapeHtml(s.name)}</a> — ${s.players} online (${escapeHtml(s.codebase || "DMRun")})</li>`,
      );
    }
    for (const s of ss13Servers.slice(0, Math.max(0, MAX_HOME_LIVE_SERVERS - items.length))) {
      items.push(
        `<li><a href="/games/${DEFAULT_BYOND_GAME_PATH}" style="color:#e6e8ee">${escapeHtml(s.name)}</a> — ${s.players} online (Space Station 13)</li>`,
      );
    }
    const snippet =
      items.length > 0
        ? `<section aria-label="Live Servers"><h2 style="font-size:16px;margin:16px 0 8px">Live Public Servers (${dmrunServers.length + ss13Servers.length} SFW online)</h2><ul style="margin:0;padding-left:18px;color:#a5abb8;line-height:1.7">${items.join("")}</ul></section>`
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
