// BYOND Hub Per-Game Live Directory Endpoint:
//   GET /api/v1/byond-hub[?game=Exadv1/SpaceStation13]
//
// Fetches BYOND's per-game live_info JS payload (primary) with fallback to
// per-game ?format=text, decoding strictly as ISO-8859-1 / Latin-1 and mapping
// live worlds into v1 directory server entries compatible with /api/v1/servers.
// Zero module-level mutable request state; edge-cached via caches.default.

import { readBoundedBytes } from "./bounded.ts";
import { getNowMs } from "./crypto.ts";
import type { HubEnv, WorkerExecutionContextLike } from "./crypto.ts";
import type { DirectoryServer } from "./directory.ts";

declare module "./crypto.ts" {
  interface HubEnv {
    // Optional test-only hook overriding outbound BYOND Hub fetch (never set in production).
    fetchByondHub?: typeof fetch;
  }
}

export const DEFAULT_BYOND_GAME_PATH = "Exadv1/SpaceStation13";
export const BYOND_HUB_CACHE_CONTROL = "public, max-age=60, stale-while-revalidate=300";
const BYOND_HUB_STALE_CACHE_CONTROL = "public, max-age=15, stale-while-revalidate=60";
const BYOND_HUB_BACKUP_TTL_SECS = 3600;
const BYOND_UPSTREAM_TIMEOUT_MS = 8_000;
const MAX_BYOND_UPSTREAM_BYTES = 2 * 1024 * 1024;
const MAX_GAME_PATH_LEN = 128;
const MAX_GAME_SEGMENT_LEN = 64;
const MAX_JS_PARSE_DEPTH = 32;
const BYOND_USER_AGENT = "DMRun-Hub/1.0";

const GAME_PATH_RE = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/;
const BYOND_WORLD_HOST_RE = /^byond\.world\.(\d+)$/i;
const LEADING_BOLD_RE =
  /^(?:\s*<(?:a|span|font|div|p)\b[^>]*>)*\s*<(?:b|strong)\b[^>]*>([\s\S]*?)<\/(?:b|strong)>/i;

// Strictly ISO-8859-1 / Latin-1 decoder (never strict UTF-8, as BYOND serves ISO-8859-1 bytes).
const LATIN1_DECODER = new TextDecoder("iso-8859-1");

const NAMED_HTML_ENTITIES: Readonly<Record<string, string>> = {
  amp: "&",
  lt: "<",
  gt: ">",
  quot: "\"",
  apos: "'",
  nbsp: " ",
  mdash: "\u2014",
  ndash: "\u2013",
  hellip: "\u2026",
  bull: "\u2022",
  middot: "\u00b7",
  copy: "\u00a9",
  reg: "\u00ae",
  trade: "\u2122",
  lsquo: "\u2018",
  rsquo: "\u2019",
  ldquo: "\u201c",
  rdquo: "\u201d",
  laquo: "\u00ab",
  raquo: "\u00bb",
};

const WIN1252_C1_MAP: Readonly<Record<number, string>> = {
  0x80: "\u20ac",
  0x82: "\u201a",
  0x83: "\u0192",
  0x84: "\u201e",
  0x85: "\u2026",
  0x86: "\u2020",
  0x87: "\u2021",
  0x88: "\u02c6",
  0x89: "\u2030",
  0x8a: "\u0160",
  0x8b: "\u2039",
  0x8c: "\u0152",
  0x8e: "\u017d",
  0x91: "\u2018",
  0x92: "\u2019",
  0x93: "\u201c",
  0x94: "\u201d",
  0x95: "\u2022",
  0x96: "\u2013",
  0x97: "\u2014",
  0x98: "\u02dc",
  0x99: "\u2122",
  0x9a: "\u0161",
  0x9b: "\u203a",
  0x9c: "\u0153",
  0x9e: "\u017e",
  0x9f: "\u0178",
};

export interface ByondHubServer extends DirectoryServer {
  connect_url: string;
  web_url: null;
  description: string;
  status_text: string;
  guests?: number;
  auth_mode: "byond";
  pubkey_auth: false;
  sso_label: null;
  online: true;
  adult: boolean;
  source: "byond_hub";
  hub_path: string;
  world_id: string;
  host?: string;
  server_version?: number;
}

export interface ByondHubResponse {
  schema_version: 1;
  generated_at: number;
  hub_name: string;
  source: "byond_hub";
  hub_path: string | null;
  upstream_format?: "live_info" | "text";
  stale: boolean;
  adult_filtered?: boolean;
  error?: string;
  servers: ByondHubServer[];
  mirrors: [];
}

interface ParsedByondWorld {
  rawId?: string;
  url: string;
  status: string;
  title?: string;
  players: number;
  guests?: number;
  host?: string;
  serverVersion?: number;
}

export interface ParsedByondFeed {
  hubName?: string;
  worlds: ParsedByondWorld[];
}

interface CloudflareCacheStorage {
  default?: Cache;
}

function getEdgeCache(): Cache | null {
  const g = globalThis as unknown as { caches?: CloudflareCacheStorage };
  return g.caches?.default ?? null;
}

function jsonResponse(
  body: ByondHubResponse,
  status: number,
  cacheControl: string,
  extraHeaders?: Record<string, string>,
): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": cacheControl,
      "Access-Control-Allow-Origin": "*",
      ...extraHeaders,
    },
  });
}

/**
 * Decode raw bytes strictly using ISO-8859-1 / Latin-1 (never strict UTF-8).
 */
export function decodeLatin1(bytes: Uint8Array): string {
  return LATIN1_DECODER.decode(bytes);
}

/**
 * Validate a BYOND per-game hub path (`Author/GameTitle`).
 * Strictly rejects traversal (`..`), extra slashes, schemes, query/hash, or unsafe chars.
 */
export function validateByondGamePath(raw: string): string | null {
  const trimmed = raw.trim();
  if (trimmed.length === 0 || trimmed.length > MAX_GAME_PATH_LEN) {
    return null;
  }
  if (!GAME_PATH_RE.test(trimmed)) {
    return null;
  }
  const slashIdx = trimmed.indexOf("/");
  if (slashIdx <= 0 || slashIdx !== trimmed.lastIndexOf("/")) {
    return null;
  }
  const author = trimmed.slice(0, slashIdx);
  const game = trimmed.slice(slashIdx + 1);
  if (
    author.length === 0 ||
    author.length > MAX_GAME_SEGMENT_LEN ||
    game.length === 0 ||
    game.length > MAX_GAME_SEGMENT_LEN
  ) {
    return null;
  }
  if (
    author === "." ||
    author === ".." ||
    author.includes("..") ||
    game === "." ||
    game === ".." ||
    game.includes("..")
  ) {
    return null;
  }
  return `${author}/${game}`;
}

/**
 * Unwrap `pager://autologin?url=byond%3A%2F%2F...` and normalize to `byond://...`.
 */
export function unwrapByondAddress(raw: string): string | null {
  let candidate = raw.trim();
  if (!candidate || candidate.length > 1024) {
    return null;
  }

  if (/^pager:\/\//i.test(candidate)) {
    const qIdx = candidate.indexOf("?");
    if (qIdx === -1) return null;
    const params = new URLSearchParams(candidate.slice(qIdx + 1));
    const inner = params.get("url")?.trim();
    if (!inner) return null;
    candidate = inner;
    if (/^byond%3a/i.test(candidate)) {
      try {
        candidate = decodeURIComponent(candidate).trim();
      } catch {
        return null;
      }
    }
  }

  if (!/^byond:\/\//i.test(candidate) || candidate.length > 512) {
    return null;
  }
  if (/[\s\u0000-\u001f\u007f\\]/.test(candidate)) {
    return null;
  }

  const rest = candidate.slice("byond://".length).replace(/\/+$/, "");
  if (
    !rest ||
    rest.includes("@") ||
    rest.includes("/") ||
    rest.includes("?") ||
    rest.includes("#")
  ) {
    return null;
  }

  let host = rest;
  let portPart: string | null = null;
  if (rest.startsWith("[")) {
    const closeIdx = rest.indexOf("]");
    if (closeIdx <= 1) return null;
    host = rest.slice(0, closeIdx + 1);
    const tail = rest.slice(closeIdx + 1);
    if (tail.startsWith(":")) {
      portPart = tail.slice(1);
    } else if (tail.length > 0) {
      return null;
    }
  } else {
    const colonIdx = rest.lastIndexOf(":");
    if (colonIdx !== -1) {
      host = rest.slice(0, colonIdx);
      portPart = rest.slice(colonIdx + 1);
    }
  }

  if (!host || (host.includes(":") && !(host.startsWith("[") && host.endsWith("]")))) {
    return null;
  }

  if (portPart !== null) {
    if (!/^\d{1,5}$/.test(portPart)) return null;
    const port = Number.parseInt(portPart, 10);
    if (!Number.isInteger(port) || port < 1 || port > 65535) return null;
  }

  const worldMatch = BYOND_WORLD_HOST_RE.exec(host);
  const normalizedHost = worldMatch ? `BYOND.world.${worldMatch[1]!}` : host.toLowerCase();
  return `byond://${normalizedHost}${portPart !== null ? `:${portPart}` : ""}`;
}

/**
 * Decode common HTML named & numeric entities.
 */
export function decodeHtmlEntities(input: string): string {
  return input.replace(/&(?:#x([0-9a-fA-F]{1,6})|#(\d{1,7})|([A-Za-z][A-Za-z0-9]{1,15}));/g, (
    match,
    hex: string | undefined,
    dec: string | undefined,
    named: string | undefined,
  ) => {
    if (hex !== undefined || dec !== undefined) {
      const cp =
        hex !== undefined ? Number.parseInt(hex, 16) : Number.parseInt(dec!, 10);
      if (!Number.isFinite(cp) || cp <= 0 || cp > 0x10ffff) return match;
      if (cp >= 0xd800 && cp <= 0xdfff) return match;
      if (cp === 0xa0) return " ";
      const win1252 = WIN1252_C1_MAP[cp];
      if (win1252 !== undefined) return win1252;
      try {
        return String.fromCodePoint(cp);
      } catch {
        return match;
      }
    }
    if (named !== undefined) {
      return NAMED_HTML_ENTITIES[named] ?? NAMED_HTML_ENTITIES[named.toLowerCase()] ?? match;
    }
    return match;
  });
}

function normalizeInlineText(input: string): string {
  return input.replace(/\u00a0/g, " ").replace(/[ \t\r\n]+/g, " ").trim();
}

/**
 * Strip HTML tags & decode entities into clean multi-line plain text.
 */
export function stripHtmlToText(rawHtml: string): string {
  if (!rawHtml) return "";
  const withoutBlocks = rawHtml
    .replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, "")
    .replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, "");
  const withBreaks = withoutBlocks
    .replace(/<br\s*\/?>/gi, "\n")
    .replace(/<\/(?:p|div|li|tr|h[1-6])>/gi, "\n");
  const stripped = withBreaks.replace(/<[^>]*>/g, "");
  const decoded = decodeHtmlEntities(stripped);
  const lines = decoded
    .replace(/\r\n?/g, "\n")
    .replace(/\u00a0/g, " ")
    .split("\n")
    .map((line) => line.replace(/[ \t]+/g, " ").trim())
    .filter((line) => line.length > 0);
  return lines.join("\n");
}

/**
 * Extract clean `name`, single-line `description`, and multi-line `statusText` from BYOND status HTML.
 */
export function extractStatusFields(
  rawStatus: string,
  fallbackTitle: string | undefined,
  worldId: string,
): { name: string; description: string; statusText: string } {
  const statusText = stripHtmlToText(rawStatus);
  const lines = statusText ? statusText.split("\n") : [];

  let name = "";
  const boldMatch = LEADING_BOLD_RE.exec(rawStatus);
  if (boldMatch?.[1]) {
    const boldText = normalizeInlineText(
      decodeHtmlEntities(
        boldMatch[1]
          .replace(/<script\b[^>]*>[\s\S]*?<\/script>/gi, "")
          .replace(/<style\b[^>]*>[\s\S]*?<\/style>/gi, "")
          .replace(/<br\s*\/?>/gi, " ")
          .replace(/<[^>]*>/g, ""),
      ),
    );
    if (boldText) {
      name = boldText.slice(0, 160);
    }
  }

  if (!name && fallbackTitle) {
    const cleanTitle = normalizeInlineText(stripHtmlToText(fallbackTitle));
    if (cleanTitle) {
      name = cleanTitle.slice(0, 160);
    }
  }

  if (!name && lines[0]) {
    name = lines[0].slice(0, 120);
  }

  if (!name) {
    name = `BYOND World ${worldId}`;
  }

  const descLines: string[] = [];
  for (let i = 0; i < lines.length; i++) {
    let line = lines[i]!;
    if (i === 0 && line.startsWith(name)) {
      const after = line.slice(name.length);
      if (after.length === 0 || /^[\s—–\-:|·•(\[]/.test(after)) {
        line = after.replace(/^[\s—–\-:|·•]+/, "").trim();
      }
    }
    if (line.length > 0) {
      descLines.push(line);
    }
  }

  const description = descLines.join(" · ").slice(0, 240);
  return { name, description, statusText };
}

// Minimal, safe recursive-descent parser for BYOND's `live_games = { ... };` JS object literal
// (supports unquoted keys, single/double-quoted strings, trailing commas, and strict JSON; zero eval).
class JsLiteralParser {
  readonly src: string;
  pos: number;

  constructor(src: string, startPos: number) {
    this.src = src;
    this.pos = startPos;
  }

  skipWs(): void {
    const s = this.src;
    const len = s.length;
    while (this.pos < len) {
      const ch = s.charCodeAt(this.pos);
      if (
        ch === 0x20 ||
        ch === 0x09 ||
        ch === 0x0a ||
        ch === 0x0d ||
        ch === 0x0c ||
        ch === 0x0b ||
        ch === 0xa0
      ) {
        this.pos++;
        continue;
      }
      if (ch === 0x2f && this.pos + 1 < len) {
        const next = s.charCodeAt(this.pos + 1);
        if (next === 0x2f) {
          this.pos += 2;
          while (this.pos < len && s.charCodeAt(this.pos) !== 0x0a) {
            this.pos++;
          }
          continue;
        }
        if (next === 0x2a) {
          const end = s.indexOf("*/", this.pos + 2);
          if (end === -1) throw new Error("unterminated_comment");
          this.pos = end + 2;
          continue;
        }
      }
      break;
    }
  }

  parseValue(depth: number): unknown {
    if (depth > MAX_JS_PARSE_DEPTH) {
      throw new Error("max_depth_exceeded");
    }
    this.skipWs();
    if (this.pos >= this.src.length) {
      throw new Error("unexpected_eof");
    }
    const ch = this.src[this.pos]!;
    if (ch === "{") return this.parseObject(depth + 1);
    if (ch === "[") return this.parseArray(depth + 1);
    if (ch === "'" || ch === "\"") return this.parseString();
    if (ch === "-" || (ch >= "0" && ch <= "9")) return this.parseNumber();
    return this.parseKeyword();
  }

  parseObject(depth: number): Record<string, unknown> {
    this.pos++; // consume '{'
    const obj: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
    this.skipWs();
    if (this.src[this.pos] === "}") {
      this.pos++;
      return obj;
    }
    while (this.pos < this.src.length) {
      this.skipWs();
      if (this.src[this.pos] === "}") {
        this.pos++;
        return obj;
      }
      const key = this.parseKey();
      this.skipWs();
      if (this.src[this.pos] !== ":") {
        throw new Error("expected_colon");
      }
      this.pos++;
      const value = this.parseValue(depth);
      if (key !== "__proto__" && key !== "constructor" && key !== "prototype") {
        obj[key] = value;
      }
      this.skipWs();
      const sep = this.src[this.pos];
      if (sep === ",") {
        this.pos++;
        continue;
      }
      if (sep === "}") {
        this.pos++;
        return obj;
      }
      throw new Error("expected_comma_or_brace");
    }
    throw new Error("unterminated_object");
  }

  parseArray(depth: number): unknown[] {
    this.pos++; // consume '['
    const arr: unknown[] = [];
    this.skipWs();
    if (this.src[this.pos] === "]") {
      this.pos++;
      return arr;
    }
    while (this.pos < this.src.length) {
      this.skipWs();
      if (this.src[this.pos] === "]") {
        this.pos++;
        return arr;
      }
      arr.push(this.parseValue(depth));
      this.skipWs();
      const sep = this.src[this.pos];
      if (sep === ",") {
        this.pos++;
        continue;
      }
      if (sep === "]") {
        this.pos++;
        return arr;
      }
      throw new Error("expected_comma_or_bracket");
    }
    throw new Error("unterminated_array");
  }

  parseKey(): string {
    const ch = this.src[this.pos];
    if (ch === "'" || ch === "\"") {
      return this.parseString();
    }
    const rest = this.src.slice(this.pos);
    const idMatch = /^[A-Za-z_$][A-Za-z0-9_$]*/.exec(rest);
    if (idMatch) {
      this.pos += idMatch[0].length;
      return idMatch[0];
    }
    const numMatch = /^\d+/.exec(rest);
    if (numMatch) {
      this.pos += numMatch[0].length;
      return numMatch[0];
    }
    throw new Error("invalid_object_key");
  }

  parseString(): string {
    const quote = this.src[this.pos]!;
    this.pos++;
    let out = "";
    const s = this.src;
    const len = s.length;
    while (this.pos < len) {
      const ch = s[this.pos]!;
      if (ch === quote) {
        this.pos++;
        return out;
      }
      if (ch === "\\") {
        this.pos++;
        if (this.pos >= len) throw new Error("unterminated_escape");
        const esc = s[this.pos]!;
        this.pos++;
        switch (esc) {
          case "n":
            out += "\n";
            break;
          case "r":
            out += "\r";
            break;
          case "\r":
            if (s[this.pos] === "\n") this.pos++;
            break;
          case "\n":
            break;
          case "t":
            out += "\t";
            break;
          case "b":
            out += "\b";
            break;
          case "f":
            out += "\f";
            break;
          case "v":
            out += "\v";
            break;
          case "0":
            out += "\0";
            break;
          case "'":
          case "\"":
          case "\\":
          case "/":
            out += esc;
            break;
          case "x": {
            const hex = s.slice(this.pos, this.pos + 2);
            if (/^[0-9a-fA-F]{2}$/.test(hex)) {
              out += String.fromCharCode(Number.parseInt(hex, 16));
              this.pos += 2;
            } else {
              out += "x";
            }
            break;
          }
          case "u": {
            const hex = s.slice(this.pos, this.pos + 4);
            if (/^[0-9a-fA-F]{4}$/.test(hex)) {
              out += String.fromCharCode(Number.parseInt(hex, 16));
              this.pos += 4;
            } else {
              out += "u";
            }
            break;
          }
          default:
            out += esc;
            break;
        }
        continue;
      }
      out += ch;
      this.pos++;
    }
    throw new Error("unterminated_string");
  }

  parseNumber(): number {
    const match = /^-?(?:0|[1-9]\d*)(?:\.\d+)?(?:[eE][+-]?\d+)?/.exec(this.src.slice(this.pos));
    if (!match) throw new Error("invalid_number");
    this.pos += match[0].length;
    const val = Number(match[0]);
    if (!Number.isFinite(val)) throw new Error("non_finite_number");
    return val;
  }

  parseKeyword(): boolean | null {
    const rest = this.src.slice(this.pos);
    const match = /^(true|false|null|undefined)\b/.exec(rest);
    if (!match) throw new Error("unexpected_token");
    this.pos += match[0].length;
    if (match[0] === "true") return true;
    if (match[0] === "false") return false;
    return null;
  }
}

function asRecord(val: unknown): Record<string, unknown> | null {
  return typeof val === "object" && val !== null && !Array.isArray(val)
    ? (val as Record<string, unknown>)
    : null;
}

function toNonNegInt(val: unknown): number | undefined {
  if (typeof val === "number" && Number.isFinite(val) && val >= 0) {
    return Math.trunc(val);
  }
  if (typeof val === "string" && /^\d+$/.test(val.trim())) {
    const parsed = Number.parseInt(val.trim(), 10);
    if (Number.isFinite(parsed) && parsed >= 0) return parsed;
  }
  return undefined;
}

function rawObjectToParsedWorld(
  obj: Record<string, unknown>,
  fallbackId?: string,
): ParsedByondWorld | null {
  const rawUrl =
    typeof obj["url"] === "string"
      ? obj["url"]
      : typeof obj["address"] === "string"
        ? obj["address"]
        : "";
  const address = unwrapByondAddress(rawUrl);
  if (!address) return null;

  const rawIdVal = obj["id"] ?? obj["world_id"] ?? fallbackId;
  const rawId =
    typeof rawIdVal === "number" && Number.isFinite(rawIdVal)
      ? String(Math.trunc(rawIdVal))
      : typeof rawIdVal === "string" && rawIdVal.trim().length > 0
        ? rawIdVal.trim()
        : undefined;

  const status = typeof obj["status"] === "string" ? obj["status"] : "";
  const title = typeof obj["title"] === "string" ? obj["title"] : undefined;
  const host =
    typeof obj["host"] === "string" && obj["host"].trim().length > 0
      ? obj["host"].trim()
      : undefined;
  const serverVersion = toNonNegInt(obj["server_version"]);
  const guests = toNonNegInt(obj["guests"]);

  const totalPlayers = toNonNegInt(obj["total_players"]);
  let players: number;
  if (totalPlayers !== undefined) {
    players = totalPlayers;
  } else {
    const directPlayers = toNonNegInt(obj["players"]);
    if (directPlayers !== undefined) {
      players = directPlayers;
    } else if (Array.isArray(obj["players"])) {
      players = obj["players"].length + (guests ?? 0);
    } else {
      players = guests ?? 0;
    }
  }

  return {
    rawId,
    url: address,
    status,
    title,
    players,
    ...(guests !== undefined ? { guests } : {}),
    ...(host !== undefined ? { host } : {}),
    ...(serverVersion !== undefined ? { serverVersion } : {}),
  };
}

/**
 * Parse BYOND's `live_info` response (`live_games = { ... };` + optional trailing JS, or raw JSON).
 */
export function parseByondLiveInfo(decodedText: string): ParsedByondFeed | null {
  const assignMatch = /(?:^|[\s;])(?:(?:var|let|const)\s+)?live_games\s*=\s*/.exec(decodedText);
  let startPos = -1;
  if (assignMatch) {
    startPos = assignMatch.index + assignMatch[0].length;
  } else {
    const trimmedStart = decodedText.search(/\S/);
    if (trimmedStart !== -1 && decodedText[trimmedStart] === "{") {
      startPos = trimmedStart;
    }
  }
  if (startPos === -1) return null;

  let rootRaw: unknown;
  try {
    const parser = new JsLiteralParser(decodedText, startPos);
    parser.skipWs();
    if (decodedText[parser.pos] !== "{") return null;
    rootRaw = parser.parseValue(0);
  } catch {
    return null;
  }

  const root = asRecord(rootRaw);
  if (!root) return null;

  const hubObj = asRecord(root["hub"]);
  const hubName =
    typeof hubObj?.["name"] === "string" && hubObj["name"].trim().length > 0
      ? normalizeInlineText(decodeHtmlEntities(hubObj["name"]))
      : undefined;

  const worlds: ParsedByondWorld[] = [];
  const rawWorlds = root["worlds"];
  if (Array.isArray(rawWorlds)) {
    for (const item of rawWorlds) {
      const rec = asRecord(item);
      if (!rec) continue;
      const parsed = rawObjectToParsedWorld(rec);
      if (parsed) worlds.push(parsed);
    }
    return { hubName, worlds };
  }

  const worldsMap = asRecord(rawWorlds);
  if (worldsMap) {
    for (const [key, item] of Object.entries(worldsMap)) {
      const rec = asRecord(item);
      if (!rec) continue;
      const parsed = rawObjectToParsedWorld(rec, key);
      if (parsed) worlds.push(parsed);
    }
    return { hubName, worlds };
  }

  // Fallback: top-level map of world entries `{ "2028636207": { url: ..., status: ... } }`.
  let matchedWorldLikeEntry = false;
  for (const [key, item] of Object.entries(root)) {
    const rec = asRecord(item);
    if (!rec) continue;
    if (typeof rec["url"] === "string" || typeof rec["address"] === "string") {
      matchedWorldLikeEntry = true;
      const parsed = rawObjectToParsedWorld(rec, key);
      if (parsed) worlds.push(parsed);
    }
  }
  if (matchedWorldLikeEntry) {
    return { hubName, worlds };
  }

  return null;
}

function parseDmString(raw: string): string {
  const trimmed = raw.trim();
  if (trimmed.length >= 2 && trimmed.startsWith("\"") && trimmed.endsWith("\"")) {
    const inner = trimmed.slice(1, -1);
    let out = "";
    for (let i = 0; i < inner.length; i++) {
      const ch = inner[i]!;
      if (ch === "\\" && i + 1 < inner.length) {
        const next = inner[++i]!;
        switch (next) {
          case "n":
            out += "\n";
            break;
          case "r":
            out += "\r";
            break;
          case "t":
            out += "\t";
            break;
          default:
            out += next;
            break;
        }
      } else {
        out += ch;
      }
    }
    return out;
  }
  return trimmed;
}

function parseDmListCount(raw: string): number {
  const match = /^list\s*\(([\s\S]*)\)$/i.exec(raw.trim());
  if (!match) return 0;
  const inner = match[1]!.trim();
  if (!inner) return 0;

  let count = 0;
  let inQuote = false;
  let hasToken = false;
  for (let i = 0; i < inner.length; i++) {
    const ch = inner[i]!;
    if (inQuote) {
      if (ch === "\\" && i + 1 < inner.length) {
        i++;
      } else if (ch === "\"") {
        inQuote = false;
      }
      continue;
    }
    if (ch === "\"") {
      inQuote = true;
      hasToken = true;
      continue;
    }
    if (ch === ",") {
      if (hasToken) count++;
      hasToken = false;
      continue;
    }
    if (!/\s/.test(ch)) {
      hasToken = true;
    }
  }
  if (hasToken) count++;
  return count;
}

/**
 * Parse BYOND's `?format=text` per-game response (`general` + `world/<id>` sections).
 */
export function parseByondFormatText(decodedText: string): ParsedByondFeed | null {
  const lines = decodedText.split(/\r?\n/);
  let hasGeneral = false;
  const general: Record<string, string> = Object.create(null) as Record<string, string>;
  const worldSections: Array<{ sectionId: string; fields: Record<string, string> }> = [];
  let activeFields: Record<string, string> | null = null;

  for (const line of lines) {
    if (line.trim().length === 0) continue;
    if (!/^\s/.test(line)) {
      const header = line.trim();
      if (header === "general") {
        hasGeneral = true;
        activeFields = general;
      } else {
        const worldMatch = /^world\/([A-Za-z0-9._-]+)$/.exec(header);
        if (worldMatch?.[1]) {
          const fields: Record<string, string> = Object.create(null) as Record<string, string>;
          worldSections.push({ sectionId: worldMatch[1], fields });
          activeFields = fields;
        } else {
          activeFields = null;
        }
      }
      continue;
    }

    if (!activeFields) continue;
    const kvMatch = /^\s+([A-Za-z0-9_]+)\s*=\s*(.*)$/.exec(line);
    if (!kvMatch) continue;
    const key = kvMatch[1]!;
    if (key !== "__proto__" && key !== "constructor" && key !== "prototype") {
      activeFields[key] = kvMatch[2]!.trim();
    }
  }

  if (!hasGeneral && worldSections.length === 0) {
    return null;
  }

  const hubNameRaw = general["title"] ? parseDmString(general["title"]) : "";
  const hubName = hubNameRaw ? normalizeInlineText(decodeHtmlEntities(hubNameRaw)) : undefined;

  const worlds: ParsedByondWorld[] = [];
  for (const sec of worldSections) {
    const rawUrl = sec.fields["url"] ? parseDmString(sec.fields["url"]) : "";
    const address = unwrapByondAddress(rawUrl);
    if (!address) continue;

    const status = sec.fields["status"] ? parseDmString(sec.fields["status"]) : "";
    const title = sec.fields["title"] ? parseDmString(sec.fields["title"]) : undefined;
    const host = sec.fields["host"] ? parseDmString(sec.fields["host"]).trim() || undefined : undefined;
    const serverVersion = toNonNegInt(sec.fields["server_version"]);
    const guests = toNonNegInt(sec.fields["guests"]);

    let players = 0;
    const totalPlayers = toNonNegInt(sec.fields["total_players"]);
    if (totalPlayers !== undefined) {
      players = totalPlayers;
    } else if (sec.fields["players"]) {
      const rawPlayers = sec.fields["players"];
      if (/^list\s*\(/i.test(rawPlayers)) {
        players = parseDmListCount(rawPlayers) + (guests ?? 0);
      } else {
        players = toNonNegInt(rawPlayers) ?? 0;
      }
    } else if (guests !== undefined) {
      players = guests;
    }

    worlds.push({
      rawId: sec.sectionId,
      url: address,
      status,
      title,
      players,
      ...(guests !== undefined ? { guests } : {}),
      ...(host !== undefined ? { host } : {}),
      ...(serverVersion !== undefined ? { serverVersion } : {}),
    });
  }

  return { hubName, worlds };
}

function deriveWorldId(address: string, rawId?: string): string {
  const withoutScheme = address.slice("byond://".length);
  const worldMatch = /^BYOND\.world\.(\d+)/i.exec(withoutScheme);
  if (worldMatch?.[1]) {
    return worldMatch[1];
  }
  if (rawId) {
    const cleaned = rawId.trim().replace(/[^A-Za-z0-9._-]+/g, "-").replace(/^-+|-+$/g, "");
    if (cleaned.length > 0) return cleaned;
  }
  const slug = withoutScheme
    .toLowerCase()
    .replace(/[^a-z0-9._-]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return slug || "unknown";
}

function inferLanguageFromName(name: string): string {
  const prefix = name.slice(0, 24).toUpperCase();
  if (/\[(?:CN|ZH|CHS|CHT)\]/.test(prefix)) return "zh-Hans";
  if (/\[RU\]/.test(prefix)) return "ru";
  if (/\[ES\]/.test(prefix)) return "es";
  if (/\[FR\]/.test(prefix)) return "fr";
  if (/\[DE\]/.test(prefix)) return "de";
  if (/\[(?:JP|JA)\]/.test(prefix)) return "ja";
  if (/\[(?:KR|KO)\]/.test(prefix)) return "ko";
  if (/\[(?:PT|BR)\]/.test(prefix)) return "pt";
  return "en";
}

const ADULT_BYOND_RE =
  /(?:^|[\s\[\(\)\{\/|,;:\-·•—–_"'`])(?:18\s*\+|\+\s*18|r-?18|nsfw|(?:m\/)?erp|merp|smut|lewd|yiff|vore|fetish|kink|bdsm|gooning|porn|rape|adults?\s*only|18\s*only|18\s*and\s*over|18\s*plus)(?:$|[\s\[\]\(\)\{\/|,;:\-·•—–!?.~"'`])|(?:18\s*禁|成人向|成年人专属|仅限成年人|限制级)/i;

export function isAdultByondServer(
  name: string,
  description: string,
  statusText: string,
  tags: readonly string[] = [],
): boolean {
  const combined = [name, description, statusText, ...tags].filter(Boolean).join(" ");
  return ADULT_BYOND_RE.test(combined);
}

function mapWorldsToDirectoryServers(
  worlds: readonly ParsedByondWorld[],
  gamePath: string,
  nowMs: number,
): ByondHubServer[] {
  const isSs13 = gamePath.toLowerCase() === DEFAULT_BYOND_GAME_PATH.toLowerCase();
  const codebase = isSs13 ? "ss13" : "byond";
  const baseTags = isSs13 ? ["BYOND", "SS13"] : ["BYOND"];

  const seenIds = new Set<string>();
  const servers: ByondHubServer[] = [];

  for (const world of worlds) {
    const worldId = deriveWorldId(world.url, world.rawId);
    const id = `byond-${worldId}`;
    if (seenIds.has(id)) continue;
    seenIds.add(id);

    const { name, description, statusText } = extractStatusFields(
      world.status,
      world.title,
      worldId,
    );
    const tags = [...baseTags];
    const adult = isAdultByondServer(name, description, statusText, tags);

    servers.push({
      id,
      name,
      address: world.url,
      connect_url: world.url,
      web_url: null,
      tagline: description,
      description,
      status_text: statusText,
      banner_url: null,
      codebase,
      language: inferLanguageFromName(name),
      tags,
      players: world.players,
      ...(world.guests !== undefined ? { guests: world.guests } : {}),
      max_players: 0,
      auth_mode: "byond",
      pubkey_auth: false,
      sso_label: null,
      online: true,
      adult,
      last_seen_ms: nowMs,
      source: "byond_hub",
      hub_path: gamePath,
      world_id: worldId,
      ...(world.host !== undefined ? { host: world.host } : {}),
      ...(world.serverVersion !== undefined ? { server_version: world.serverVersion } : {}),
    });
  }

  servers.sort((a, b) => {
    if (b.players !== a.players) return b.players - a.players;
    const nameDiff = a.name.localeCompare(b.name);
    if (nameDiff !== 0) return nameDiff;
    return a.id.localeCompare(b.id);
  });

  return servers;
}

async function fetchUpstreamLatin1(
  url: string,
  fetchFn: typeof fetch,
): Promise<{ ok: true; text: string } | { ok: false; reason: string }> {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), BYOND_UPSTREAM_TIMEOUT_MS);
  try {
    const resp = await fetchFn(url, {
      method: "GET",
      redirect: "error",
      signal: controller.signal,
      headers: {
        Accept: "text/javascript, text/plain, application/json;q=0.9, */*;q=0.1",
        "User-Agent": BYOND_USER_AGENT,
      },
    });
    if (resp.status !== 200) {
      await resp.body?.cancel().catch(() => {});
      return { ok: false, reason: `upstream_http_${resp.status}` };
    }
    const bytes = await readBoundedBytes(resp, MAX_BYOND_UPSTREAM_BYTES);
    if (!bytes) {
      return { ok: false, reason: "upstream_too_large" };
    }
    return { ok: true, text: decodeLatin1(bytes) };
  } catch (error) {
    const isAbort = error instanceof Error && error.name === "AbortError";
    return { ok: false, reason: isAbort ? "upstream_timeout" : "upstream_network_error" };
  } finally {
    clearTimeout(timer);
  }
}

export function requestWantsAdultFilter(request: Request): boolean {
  const hdr = request.headers.get("X-DMRun-Hide-Adult")?.trim().toLowerCase();
  if (hdr === "1" || hdr === "true" || hdr === "yes") return true;
  try {
    const q = new URL(request.url).searchParams.get("hide_adult")?.trim().toLowerCase();
    return q === "1" || q === "true" || q === "yes";
  } catch {
    return false;
  }
}

const BYOND_HUB_D1_FRESH_MS = 180_000;
const BYOND_HUB_D1_MAX_STALE_MS = 6 * 60 * 60 * 1000;

const byondHubCacheSchemaReady = new WeakSet<object>();

async function ensureByondHubCacheTable(env: HubEnv): Promise<boolean> {
  if (!env.DB) return false;
  if (byondHubCacheSchemaReady.has(env.DB as object)) return true;
  try {
    await env.DB.prepare(
      "CREATE TABLE IF NOT EXISTS byond_hub_cache (hub_path TEXT PRIMARY KEY, payload_json TEXT NOT NULL, updated_at_ms INTEGER NOT NULL)",
    ).run();
    byondHubCacheSchemaReady.add(env.DB as object);
    return true;
  } catch {
    return false;
  }
}

async function writeD1ByondHubCache(
  env: HubEnv,
  gamePath: string,
  payloadJson: string,
  nowMs: number,
): Promise<void> {
  if (!(await ensureByondHubCacheTable(env))) return;
  try {
    await env.DB.prepare(
      "INSERT INTO byond_hub_cache (hub_path, payload_json, updated_at_ms) VALUES (?, ?, ?) ON CONFLICT(hub_path) DO UPDATE SET payload_json = excluded.payload_json, updated_at_ms = excluded.updated_at_ms",
    )
      .bind(gamePath, payloadJson, nowMs)
      .run();
  } catch {
    // Best-effort cross-PoP cache write.
  }
}

async function readD1ByondHubCache(
  env: HubEnv,
  gamePath: string,
  nowMs: number,
): Promise<{ body: ByondHubResponse; updatedAtMs: number } | null> {
  if (!(await ensureByondHubCacheTable(env))) return null;
  try {
    const row = await env.DB.prepare(
      "SELECT payload_json, updated_at_ms FROM byond_hub_cache WHERE hub_path = ?",
    )
      .bind(gamePath)
      .first<{ payload_json?: string; updated_at_ms?: number }>();
    if (!row || typeof row.payload_json !== "string") return null;
    const updatedAtMs = Number(row.updated_at_ms ?? 0);
    if (!Number.isFinite(updatedAtMs) || nowMs - updatedAtMs > BYOND_HUB_D1_MAX_STALE_MS) {
      return null;
    }
    const parsed = JSON.parse(row.payload_json) as ByondHubResponse;
    if (!parsed || !Array.isArray(parsed.servers)) return null;
    return { body: parsed, updatedAtMs };
  } catch {
    return null;
  }
}

export async function handleByondHub(
  request: Request,
  env: HubEnv,
  ctx: WorkerExecutionContextLike,
): Promise<Response> {
  const nowMs = getNowMs(env);
  const url = new URL(request.url);

  let gamePath = DEFAULT_BYOND_GAME_PATH;
  if (url.searchParams.has("game")) {
    const validated = validateByondGamePath(url.searchParams.get("game") ?? "");
    if (!validated) {
      return jsonResponse(
        {
          schema_version: 1,
          generated_at: nowMs,
          hub_name: "BYOND Hub",
          source: "byond_hub",
          hub_path: null,
          stale: false,
          error: "invalid_game_path",
          servers: [],
          mirrors: [],
        },
        400,
        "no-store",
      );
    }
    gamePath = validated;
  }

  const hideAdult = requestWantsAdultFilter(request);
  const edgeCache = getEdgeCache();
  const encodedGamePath = encodeURIComponent(gamePath);
  const filterSuffix = hideAdult ? "?hide_adult=1" : "";
  const freshCacheKey = new Request(
    `https://byond-hub-cache.dmrun.internal/v1/${encodedGamePath}${filterSuffix}`,
    { method: "GET" },
  );
  const staleCacheKey = new Request(
    `https://byond-hub-cache.dmrun.internal/v1/stale/${encodedGamePath}${filterSuffix}`,
    { method: "GET" },
  );

  if (edgeCache && (request.method === "GET" || request.method === "HEAD")) {
    const cached = await edgeCache.match(freshCacheKey);
    if (cached) {
      return cached;
    }
  }

  const fetchFn = env.fetchByondHub ?? fetch;
  const liveInfoUrl = `https://www.byond.com/games/${gamePath}/?command=live_info&format=json&pager=1`;
  const formatTextUrl = `https://www.byond.com/games/${gamePath}?format=text`;

  let feed: ParsedByondFeed | null = null;
  let upstreamFormat: "live_info" | "text" = "live_info";
  let lastError = "upstream_unavailable";

  // 1. Primary upstream: per-game live_info JS payload
  const primary = await fetchUpstreamLatin1(liveInfoUrl, fetchFn);
  if (primary.ok) {
    const parsed = parseByondLiveInfo(primary.text);
    if (parsed) {
      feed = parsed;
      upstreamFormat = "live_info";
    } else {
      lastError = "live_info_parse_failed";
    }
  } else {
    lastError = primary.reason;
  }

  // 2. Fallback upstream: per-game ?format=text
  if (!feed) {
    const fallback = await fetchUpstreamLatin1(formatTextUrl, fetchFn);
    if (fallback.ok) {
      const parsed = parseByondFormatText(fallback.text);
      if (parsed) {
        feed = parsed;
        upstreamFormat = "text";
      } else {
        lastError = "format_text_parse_failed";
      }
    } else {
      lastError = fallback.reason;
    }
  }

  if (!feed) {
    console.error(
      JSON.stringify({
        message: "byond_hub_upstream_failed",
        hub_path: gamePath,
        reason: lastError,
      }),
    );

    if (edgeCache) {
      const staleResp = await edgeCache.match(staleCacheKey);
      if (staleResp) {
        try {
          const cachedBody = (await staleResp.json()) as ByondHubResponse;
          if (cachedBody && Array.isArray(cachedBody.servers)) {
            const staleServers = hideAdult
              ? cachedBody.servers.filter((s) => !s.adult)
              : cachedBody.servers;
            return jsonResponse(
              {
                ...cachedBody,
                ...(hideAdult ? { adult_filtered: true } : {}),
                servers: staleServers,
                stale: true,
                error: lastError,
              },
              200,
              BYOND_HUB_STALE_CACHE_CONTROL,
              {
                "X-DMRun-Cache": "stale",
                ...(hideAdult ? { "X-DMRun-Adult-Filtered": "1" } : {}),
              },
            );
          }
        } catch {
          // Ignore corrupted stale cache entry and fall through.
        }
      }
    }

    // Cross-PoP D1 fallback: if this edge PoP was blocked by upstream WAF (e.g. HTTP 403),
    // serve the latest snapshot written by a healthy PoP and warm this PoP's edge cache.
    const d1Cached = await readD1ByondHubCache(env, gamePath, nowMs);
    if (d1Cached) {
      const d1Servers = hideAdult
        ? d1Cached.body.servers.filter((s) => !s.adult)
        : d1Cached.body.servers;
      const isFresh = nowMs - d1Cached.updatedAtMs <= BYOND_HUB_D1_FRESH_MS;
      const d1Payload: ByondHubResponse = {
        ...d1Cached.body,
        ...(hideAdult ? { adult_filtered: true } : {}),
        servers: d1Servers,
        stale: !isFresh,
        ...(isFresh ? {} : { error: lastError }),
      };
      const d1Json = JSON.stringify(d1Payload);
      const d1Headers = {
        "Content-Type": "application/json; charset=utf-8",
        "Cache-Control": isFresh ? BYOND_HUB_CACHE_CONTROL : BYOND_HUB_STALE_CACHE_CONTROL,
        "Access-Control-Allow-Origin": "*",
        "X-DMRun-Cache": isFresh ? "d1-shared" : "d1-stale",
        ...(hideAdult ? { "X-DMRun-Adult-Filtered": "1" } : {}),
      };
      if (edgeCache) {
        ctx.waitUntil(
          edgeCache
            .put(freshCacheKey, new Response(d1Json, { status: 200, headers: d1Headers }))
            .catch(() => {}),
        );
      }
      return new Response(d1Json, { status: 200, headers: d1Headers });
    }

    return jsonResponse(
      {
        schema_version: 1,
        generated_at: nowMs,
        hub_name: "BYOND Hub",
        source: "byond_hub",
        hub_path: gamePath,
        stale: false,
        error: lastError,
        servers: [],
        mirrors: [],
      },
      502,
      "no-store",
    );
  }

  const allServers = mapWorldsToDirectoryServers(feed.worlds, gamePath, nowMs);
  const unfilteredBody: ByondHubResponse = {
    schema_version: 1,
    generated_at: nowMs,
    hub_name: feed.hubName || "BYOND Hub",
    source: "byond_hub",
    hub_path: gamePath,
    upstream_format: upstreamFormat,
    stale: false,
    servers: allServers,
    mirrors: [],
  };
  const servers = hideAdult ? allServers.filter((s) => !s.adult) : allServers;
  const body: ByondHubResponse = hideAdult
    ? { ...unfilteredBody, adult_filtered: true, servers }
    : unfilteredBody;

  const serialized = JSON.stringify(body);
  const makeResponse = (cacheControl: string): Response =>
    new Response(serialized, {
      status: 200,
      headers: {
        "Content-Type": "application/json; charset=utf-8",
        "Cache-Control": cacheControl,
        "Access-Control-Allow-Origin": "*",
        ...(hideAdult ? { "X-DMRun-Adult-Filtered": "1" } : {}),
      },
    });
  const response = makeResponse(BYOND_HUB_CACHE_CONTROL);

  const bgWrites: Array<Promise<unknown>> = [
    writeD1ByondHubCache(env, gamePath, JSON.stringify(unfilteredBody), nowMs),
  ];
  if (edgeCache) {
    const freshCopy = makeResponse(BYOND_HUB_CACHE_CONTROL);
    const staleBackup = makeResponse(`public, max-age=${BYOND_HUB_BACKUP_TTL_SECS}`);
    bgWrites.push(edgeCache.put(freshCacheKey, freshCopy));
    bgWrites.push(edgeCache.put(staleCacheKey, staleBackup));
  }
  ctx.waitUntil(Promise.all(bgWrites).catch(() => {}));

  return response;
}
