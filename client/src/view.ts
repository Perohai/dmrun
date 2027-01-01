import { compareLayers } from './layer.js';
import { flatten, FLOAT_PLANE, TILE, type DrawOp } from './sprites.js';
import { atomRowMap } from './view-delta.js';
import type { App, Atom, ScreenObj, ViewMsg } from './protocol.js';

/** A slide toward an atom's tile: drawn at `o` pixels (x, y) from it at t0, reaching it after ms.
 * When `curved` is true, evaluates a C1-continuous Cubic Hermite trajectory using `(mx, my)` tangent. */
export interface Glide {
  ox: number;
  oy: number;
  t0: number;
  ms: number;
  mx?: number;
  my?: number;
  curved?: boolean;
  /** One previous linear segment, expressed relative to this target. No linked history. */
  before?: { t0: number; ms: number; ox: number; oy: number; dx: number; dy: number };
}

export function glideAt(g: Glide | undefined, now: number): [number, number] {
  if (!g || g.ms <= 0) return [0, 0];
  // A WS callback may precede the rAF callback but follow its timestamp.
  // Sample the old leg at that timestamp instead of showing the retarget early.
  if (now < g.t0 && g.before) {
    const b = g.before;
    const remaining = Math.max(0, Math.min(1, 1 - (now - b.t0) / b.ms));
    return [b.dx + b.ox * remaining, b.dy + b.oy * remaining];
  }
  const f = (now - g.t0) / g.ms;
  if (f <= 0) return [g.ox, g.oy];
  if (f >= 1) return [0, 0];
  if (g.curved) {
    const inv = 1 - f;
    const inv2 = inv * inv;
    const h00 = inv2 * (1 + 2 * f);
    const h10 = f * inv2;
    return [g.ox * h00 + (g.mx ?? 0) * h10, g.oy * h00 + (g.my ?? 0) * h10];
  }
  return [g.ox * (1 - f), g.oy * (1 - f)];
}

/** Only the strip still inside the moving camera can use the previous view.
 * Rows dropped inside the new rectangle (occluded, deleted, etc.) do not linger. */
export function departingViewEdge(previous: ViewMsg, next: ViewMsg, ox: number, oy: number): Atom[] | null;
export function departingViewEdge(
  previous: ViewMsg,
  next: ViewMsg,
  leftPx: number,
  rightPx: number,
  bottomPx: number,
  topPx: number,
): Atom[] | null;
export function departingViewEdge(
  previous: ViewMsg,
  next: ViewMsg,
  a: number,
  b: number,
  c?: number,
  d?: number,
): Atom[] | null {
  const current = atomRowMap(next.atoms);
  // A z change can look like a short step in x/y. Require a shared turf.
  if (!previous.atoms.some(row => row[3] === 0 && row[7] === undefined && current.has(row[0]))) return null;
  const left = next.cx - next.rx, right = next.cx + next.rx;
  const bottom = next.cy - next.ry, top = next.cy + next.ry;
  const asymmetric = c !== undefined || d !== undefined;
  const leftPx = Math.max(0, a);
  const rightPx = Math.max(0, asymmetric ? b : -a);
  const bottomPx = Math.max(0, asymmetric ? (c ?? 0) : b);
  const topPx = Math.max(0, asymmetric ? (d ?? 0) : -b);
  const oldLeft = left - Math.ceil(leftPx / TILE), oldRight = right + Math.ceil(rightPx / TILE);
  const oldBottom = bottom - Math.ceil(bottomPx / TILE), oldTop = top + Math.ceil(topPx / TILE);
  const revoked = next.edgeForget && new Set(next.edgeForget.map(([x, y]) => `${x},${y}`));
  return previous.atoms.filter(([id, x, y]) =>
    !current.has(id) && !revoked?.has(`${x},${y}`) && (x < left || x > right || y < bottom || y > top)
    && x >= oldLeft && x <= oldRight && y >= oldBottom && y <= oldTop);
}

/** Parse one or more chained signed numeric terms ("+-1", "--1", "-2-1", "-2+0.5", "3").
 * Mirrors `crates/dmrun-client-core/src/screen_loc.rs::parse_signed_axis_terms`. */
function parseSignedAxisTerms(
  input: string,
  requireLeadingSign: boolean,
  allowPct: boolean,
): { tile: number; pct: number; firstIsPct: boolean } | null {
  const len = input.length;
  let i = 0;
  while (i < len && input.charCodeAt(i) <= 32) i++;
  if (i === len) return null;

  let tileTotal = 0;
  let pctTotal = 0;
  let firstIsPct = false;
  let termIdx = 0;
  while (i < len) {
    let sign = 1;
    let signCount = 0;
    while (i < len && (input[i] === '+' || input[i] === '-')) {
      if (input[i] === '-') sign = -sign;
      signCount++;
      if (signCount > 2) return null;
      i++;
      while (i < len && input.charCodeAt(i) <= 32) i++;
    }
    if ((termIdx === 0 && requireLeadingSign && signCount === 0) || (termIdx > 0 && signCount === 0)) {
      return null;
    }

    const numStart = i;
    let digits = 0;
    let sawDot = false;
    while (i < len) {
      const ch = input.charCodeAt(i);
      if (ch >= 48 && ch <= 57) {
        digits++;
        i++;
      } else if (ch === 46 && !sawDot) {
        sawDot = true;
        i++;
      } else {
        break;
      }
    }
    if (digits === 0) return null;
    const num = Number(input.slice(numStart, i));
    if (!Number.isFinite(num)) return null;
    if (allowPct && i < len && input[i] === '%') {
      i++;
      if (termIdx === 0) firstIsPct = true;
      pctTotal += sign * (num * 0.01);
    } else {
      tileTotal += sign * num;
    }
    termIdx++;

    while (i < len && input.charCodeAt(i) <= 32) i++;
  }
  return termIdx > 0 ? { tile: tileTotal, pct: pctTotal, firstIsPct } : null;
}

function parseSignedSum(input: string, requireLeadingSign: boolean): number | null {
  const parsed = parseSignedAxisTerms(input, requireLeadingSign, false);
  return parsed ? parsed.tile : null;
}

const SCREEN_KEYWORDS = [
  'TOPLEFT', 'TOPRIGHT', 'BOTTOMLEFT', 'BOTTOMRIGHT',
  'NORTHWEST', 'NORTHEAST', 'SOUTHWEST', 'SOUTHEAST',
  'CENTER', 'MIDDLE', 'BOTTOM', 'NORTH', 'SOUTH', 'RIGHT',
  'WEST', 'EAST', 'LEFT', 'TOP',
] as const;

const EDGE_ALIGNMENT_KEYWORDS = [
  'TOPLEFT', 'TOPRIGHT', 'BOTTOMLEFT', 'BOTTOMRIGHT',
  'BOTTOM', 'MIDDLE', 'RIGHT', 'LEFT', 'TOP',
] as const;

const CORNER_EXPANSIONS: readonly [string, string, string][] = [
  ['TOPLEFT', 'LEFT', 'TOP'],
  ['TOPRIGHT', 'RIGHT', 'TOP'],
  ['BOTTOMLEFT', 'LEFT', 'BOTTOM'],
  ['BOTTOMRIGHT', 'RIGHT', 'BOTTOM'],
  ['NORTHWEST', 'WEST', 'NORTH'],
  ['NORTHEAST', 'EAST', 'NORTH'],
  ['SOUTHWEST', 'WEST', 'SOUTH'],
  ['SOUTHEAST', 'EAST', 'SOUTH'],
];

function startsWithWord(upper: string, words: readonly string[]): boolean {
  return words.some((w) => {
    if (!upper.startsWith(w)) return false;
    const next = upper.charCodeAt(w.length);
    return Number.isNaN(next) || next < 65 || next > 90;
  });
}

function classifyMapPrefix(piece: string): { kind: 'none' } | { kind: 'primary'; rest: string } | { kind: 'secondary' } {
  const colon = piece.indexOf(':');
  if (colon < 0) return { kind: 'none' };
  const p = piece.slice(0, colon).trim();
  const rest = piece.slice(colon + 1).trim();
  if (!p || !rest) return { kind: 'none' };
  if (!/^[a-z_][a-z0-9_.\[\]]*$/i.test(p)) return { kind: 'none' };
  const up = p.toUpperCase();
  if (SCREEN_KEYWORDS.some((kw) => up === kw || (up.startsWith(kw) && /^[+\- ]/.test(up.slice(kw.length))))) {
    return { kind: 'none' };
  }
  if (up === 'MAP' || up.endsWith('.MAP')) return { kind: 'primary', rest };
  return { kind: 'secondary' };
}

/** True when `loc` uses any BYOND edge-alignment keyword (`LEFT`, `RIGHT`, `TOP`, `BOTTOM`,
 * `MIDDLE`, `TOPLEFT`, `TOPRIGHT`, `BOTTOMLEFT`, `BOTTOMRIGHT`) whose placement depends on
 * the object's rendered icon dimensions. */
export function screenLocUsesEdgeAlignment(loc: string): boolean {
  const trimmed = loc.trim();
  if (!trimmed) return false;
  for (const rawPiece of trimmed.split(/\s*(?:;|\s{2,})\s*/)) {
    const piece = rawPiece.trim();
    if (!piece) continue;
    const pref = classifyMapPrefix(piece);
    if (pref.kind === 'secondary') continue;
    const effective = pref.kind === 'primary' ? pref.rest : piece;
    for (const part of effective.split(/\s+to\s+/i)) {
      for (const axis of part.split(',')) {
        if (startsWithWord(axis.trim().toUpperCase(), EDGE_ALIGNMENT_KEYWORDS)) return true;
      }
    }
  }
  return false;
}

/** One coordinate of a screen_loc ("CENTER+-1:16", "LEFT+50%", "NORTH-2-1:20", "WEST", "3:-4")
 * as pixels from the left/bottom edge of a view `tiles` wide. */
export function screenCoord(part: string, tiles: number, horizontal: boolean, iconDim = TILE): number | null {
  const colon = part.indexOf(':');
  let tileExpr: string;
  let px = 0;
  if (colon >= 0) {
    const pxExpr = part.slice(colon + 1);
    if (pxExpr.includes(':')) return null;
    const parsedPx = parseSignedSum(pxExpr, false);
    if (parsedPx === null) return null;
    px = parsedPx;
    tileExpr = part.slice(0, colon).trim();
  } else {
    tileExpr = part.trim();
  }
  if (!tileExpr) return null;

  const effIcon = Number.isFinite(iconDim) && iconDim > 0 ? iconDim : TILE;
  const gridSpan = (tiles - 1) * TILE;
  const edgeSpan = tiles * TILE - effIcon;

  const upper = tileExpr.toUpperCase();
  let anchor: [number, number, string] | null = null;
  if (startsWithWord(upper, ['CENTER'])) anchor = [gridSpan * 0.5, gridSpan, tileExpr.slice(6)];
  else if (startsWithWord(upper, ['MIDDLE'])) anchor = [edgeSpan * 0.5, edgeSpan, tileExpr.slice(6)];
  else if (horizontal && startsWithWord(upper, ['WEST'])) anchor = [0, gridSpan, tileExpr.slice(4)];
  else if (horizontal && startsWithWord(upper, ['LEFT'])) anchor = [0, edgeSpan, tileExpr.slice(4)];
  else if (horizontal && startsWithWord(upper, ['EAST'])) anchor = [gridSpan, gridSpan, tileExpr.slice(4)];
  else if (horizontal && startsWithWord(upper, ['RIGHT'])) anchor = [edgeSpan, edgeSpan, tileExpr.slice(5)];
  else if (!horizontal && startsWithWord(upper, ['SOUTH'])) anchor = [0, gridSpan, tileExpr.slice(5)];
  else if (!horizontal && startsWithWord(upper, ['BOTTOM'])) anchor = [0, edgeSpan, tileExpr.slice(6)];
  else if (!horizontal && startsWithWord(upper, ['NORTH'])) anchor = [gridSpan, gridSpan, tileExpr.slice(5)];
  else if (!horizontal && startsWithWord(upper, ['TOP'])) anchor = [edgeSpan, edgeSpan, tileExpr.slice(3)];

  let totalPx: number;
  if (anchor !== null) {
    const [basePx, pctSpan, rest] = anchor;
    const restTrimmed = rest.trim();
    if (!restTrimmed) {
      totalPx = basePx + px;
    } else {
      const offset = parseSignedAxisTerms(restTrimmed, true, true);
      if (offset === null) return null;
      totalPx = basePx + offset.tile * TILE + offset.pct * pctSpan + px;
    }
  } else {
    const parsed = parseSignedAxisTerms(tileExpr, false, true);
    if (parsed === null) return null;
    totalPx = parsed.firstIsPct
      ? parsed.tile * TILE + parsed.pct * gridSpan + px
      : (parsed.tile - 1) * TILE + parsed.pct * gridSpan + px;
  }
  const rounded = Math.round(totalPx);
  return rounded === 0 ? 0 : rounded;
}

function expandSingleTokenPoint(trimmed: string): [string, string] | null {
  const upper = trimmed.toUpperCase();
  if (startsWithWord(upper, ['CENTER'])) return [trimmed, 'CENTER'];
  if (startsWithWord(upper, ['MIDDLE'])) return [trimmed, 'MIDDLE'];
  for (const [kw, xKw, yKw] of CORNER_EXPANSIONS) {
    if (startsWithWord(upper, [kw])) {
      const rest = trimmed.slice(kw.length);
      return [rest.trim() ? `${xKw}${rest}` : xKw, yKw];
    }
  }
  return null;
}

/** Every bottom-left pixel position a screen_loc puts its object at
 * ("x,y", "x1,y1 to x2,y2" fills the range; "map:x,y" targets the main map; other "id:x,y" is skipped). */
export function screenPositions(loc: string, w: number, h: number, iconW = TILE, iconH = TILE): [number, number][] {
  const out: [number, number][] = [];
  for (const rawPiece of loc.split(/\s*(?:;|\s{2,})\s*/)) {
    const piece = rawPiece.trim();
    if (!piece) continue;
    const pref = classifyMapPrefix(piece);
    if (pref.kind === 'secondary') continue;
    const effective = pref.kind === 'primary' ? pref.rest : piece;
    const [a, b] = effective.split(/\s+to\s+/i);
    const xy = (p: string) => {
      const trimmed = p.trim();
      if (!trimmed) return null;
      const comma = trimmed.indexOf(',');
      let x: string;
      let y: string;
      if (comma < 0) {
        const single = expandSingleTokenPoint(trimmed);
        if (!single) return null;
        [x, y] = single;
      } else {
        x = trimmed.slice(0, comma).trim();
        y = trimmed.slice(comma + 1).trim();
      }
      // BYOND reads the axes from their keywords: "SOUTH:6,CENTER-3" is y, x.
      if (startsWithWord(x.toUpperCase(), ['NORTH', 'SOUTH', 'TOP', 'BOTTOM'])
          || startsWithWord(y.toUpperCase(), ['EAST', 'WEST', 'LEFT', 'RIGHT'])) {
        [x, y] = [y, x];
      }
      const px = screenCoord(x, w, true, iconW);
      const py = screenCoord(y, h, false, iconH);
      return px === null || py === null ? null : ([px, py] as [number, number]);
    };
    const p1 = xy(a);
    if (!p1) continue;
    const p2 = b ? xy(b) : null;
    if (!p2) {
      out.push(p1);
      continue;
    }
    const MAX_SCREEN_POSITIONS = 4096;
    for (let y = Math.min(p1[1], p2[1]); y <= Math.max(p1[1], p2[1]) && out.length < MAX_SCREEN_POSITIONS; y += TILE) {
      for (let x = Math.min(p1[0], p2[0]); x <= Math.max(p1[0], p2[0]) && out.length < MAX_SCREEN_POSITIONS; x += TILE) out.push([x, y]);
    }
  }
  return out;
}

/** Sprites of screen objects on secondary maps ("id:x,y" screen_locs), by
 * lowercased map id. Secondary maps are drawn without the plane pipeline, but
 * a plane is only drawn if it reaches the screen: a plane master that renders
 * to a `*` target shows only through plain relays (render_source objects) on
 * planes that are themselves shown; lighting-only planes (tg's emissive) stay hidden. */
export function subMapOps(screen: ScreenObj[], append = flatten): Map<string, DrawOp[]> {
  type MapParts = { objs: ScreenObj[]; targets: Map<number, string>; relays: { source: string; plane: number }[] };
  const maps = new Map<string, MapParts>();
  for (const obj of screen) {
    // tg's map ids carry refs: "character_preview_[0x2001234]:1,1".
    const m = /^([a-z_][^:,\s]*):(.*)$/i.exec(obj[1].trim());
    if (!m || /^(TOPLEFT|TOPRIGHT|BOTTOMLEFT|BOTTOMRIGHT|NORTHWEST|NORTHEAST|SOUTHWEST|SOUTHEAST|CENTER|MIDDLE|WEST|EAST|NORTH|SOUTH|LEFT|RIGHT|TOP|BOTTOM)([+-]|$)/i.test(m[1])) continue;
    const id = m[1].toLowerCase();
    const parts: MapParts = maps.get(id) ?? { objs: [], targets: new Map(), relays: [] };
    maps.set(id, parts);
    const app = obj[3];
    if ((app.f ?? 0) & 128) { parts.targets.set(app.p ?? 0, app.rt ?? ''); continue; }
    if (app.rs) {
      // Only plain relays carry a plane's content to the screen; colored or
      // blended ones are lighting effects (emissives, bloom, masks).
      if ((app.b ?? 0) <= 1 && !app.c) parts.relays.push({ source: app.rs, plane: app.p ?? 0 });
      continue;
    }
    parts.objs.push([obj[0], m[2], obj[2], app] as ScreenObj);
  }
  const out = new Map<string, DrawOp[]>();
  for (const [id, { objs, targets, relays }] of maps) {
    const shown = new Map<number, boolean>();
    const visible = (plane: number): boolean => {
      const known = shown.get(plane);
      if (known !== undefined) return known;
      const target = targets.get(plane);
      if (target === undefined || !target.startsWith('*')) return true;
      shown.set(plane, false);
      const result = relays.some((r) => r.source === target && visible(r.plane));
      shown.set(plane, result);
      return result;
    };
    const ops: DrawOp[] = [];
    const seq = { n: 0 };
    for (const [oid, loc, name, app] of objs) {
      // A top-level FLOAT_PLANE is the lowest plane (Nova's preview background).
      const top = app.p === undefined || app.p <= FLOAT_PLANE ? { ...app, p: FLOAT_PLANE + 1 } : app;
      for (const pos of screenPositions(loc, 15, 15)) append([oid, 0, 0, 3, name, top], ops, seq, pos, ops, true);
    }
    const kept = ops.filter((op) => !op.source && !op.target?.startsWith('*') && visible(op.plane));
    // Preserve camera grids, including a single screen_loc range. Only an
    // isolated screen atom can define the canvas with its actual DMI size.
    const first = kept[0];
    if (kept.some(op => op.id !== first.id || op.abs?.[0] !== first.abs?.[0] || op.abs?.[1] !== first.abs?.[1])) {
      for (const op of kept) delete op.submapRoot;
    }
    kept.sort((a, b) => a.plane - b.plane || compareLayers(a.layer, b.layer, a.screen, b.screen) || ((a.stackSeq ?? 0) - (b.stackSeq ?? 0)) || a.sub - b.sub || a.seq - b.seq);
    out.set(id, kept);
  }
  return out;
}

export type PlaneHitMode = 'transparent' | 'opaque-box-only' | 'clickable';

export function isSecondaryMapScreenLoc(loc: string): boolean {
  const piece = loc.trim();
  if (!piece) return false;
  return classifyMapPrefix(piece).kind === 'secondary';
}

/**
 * Determine clickability of each plane in the current view, matching BYOND and
 * native-client (`compute_plane_hit_modes`):
 * - `transparent`: plane master has `mouse_opacity == 0`, OR renders to a `*`
 *   offscreen `render_target` with no non-`m===0` `render_source` relay chain
 *   reaching a directly displayed clickable plane (covers TG/Nova lighting,
 *   emissive, and mask planes).
 * - `opaque-box-only`: reaches viewport with `mouse_opacity > 0`, but effective
 *   alpha is `<= 0` along every reachable path (only `mouse_opacity == 2` hits).
 * - `clickable`: no plane master, or directly displayed / relayed to display
 *   with `mouse_opacity > 0` and `alpha > 0`.
 */
export function computePlaneHitModes(
  masters: ReadonlyMap<number, App>,
  screen: readonly ScreenObj[] | undefined,
  atoms: readonly Atom[],
): Map<number, PlaneHitMode> {
  const relays = new Map<string, { plane: number; mo: number; alpha: number }[]>();
  const addRelay = (rs: string, plane: number, mo: number, alpha: number) => {
    let list = relays.get(rs);
    if (!list) {
      list = [];
      relays.set(rs, list);
    }
    list.push({ plane, mo, alpha });
  };
  for (const scr of screen ?? []) {
    if (isSecondaryMapScreenLoc(scr[1])) continue;
    const app = scr[3];
    if (((app.f ?? 0) & 128) !== 0) continue;
    if (app.rs) addRelay(app.rs, app.p ?? 40, app.m ?? 1, app.a ?? 255);
  }
  for (const atom of atoms) {
    const app = atom[5];
    if (app.rs) {
      const plane = app.p !== undefined && app.p > FLOAT_PLANE ? app.p : (atom[11] ?? 0);
      const mo = app.m === 0 ? 0 : (atom[10] ?? app.m ?? 1);
      addRelay(app.rs, plane, mo, app.a ?? 255);
    }
  }
  const rank = (m: PlaneHitMode): number => (m === 'clickable' ? 2 : m === 'opaque-box-only' ? 1 : 0);
  const memo = new Map<number, PlaneHitMode>();
  const visiting = new Set<number>();
  const resolvePlane = (plane: number): PlaneHitMode => {
    const known = memo.get(plane);
    if (known !== undefined) return known;
    const pm = masters.get(plane);
    if (!pm) return 'clickable';
    if ((pm.m ?? 1) === 0) {
      memo.set(plane, 'transparent');
      return 'transparent';
    }
    if (visiting.has(plane)) return 'transparent';
    visiting.add(plane);
    const ownMode: PlaneHitMode = (pm.a ?? 255) <= 0 ? 'opaque-box-only' : 'clickable';
    let result: PlaneHitMode;
    if (pm.rt?.startsWith('*')) {
      let best: PlaneHitMode = 'transparent';
      for (const relay of relays.get(pm.rt) ?? []) {
        if (relay.mo === 0) continue;
        const dstMode = resolvePlane(relay.plane);
        if (dstMode === 'transparent') continue;
        const pathMode: PlaneHitMode =
          ownMode === 'opaque-box-only' || dstMode === 'opaque-box-only' || relay.alpha <= 0
            ? 'opaque-box-only'
            : 'clickable';
        if (rank(pathMode) > rank(best)) best = pathMode;
        if (best === 'clickable') break;
      }
      result = best;
    } else {
      result = ownMode;
    }
    visiting.delete(plane);
    memo.set(plane, result);
    return result;
  };
  for (const plane of masters.keys()) resolvePlane(plane);
  return memo;
}

/** Fit to the screen_loc grid, an isolated root canvas or a fixed emitter surface.
 * Child offsets and oversized overlay overhang never determine the viewport. */
export function subMapFitBox(op: DrawOp, w = 0, h = 0, tile = TILE): [number, number, number, number] | null {
  if (op.groupAnchor || (op.clip && !op.particleSurface)) return null;
  if (op.clip) {
    const place = op.clip;
    if (!(place.w > 0 && place.h > 0)) return null;
    return [(place.abs?.[0] ?? 0) + place.px, (place.abs?.[1] ?? 0) + place.py, place.w, place.h];
  }
  if (!(w > 0 && h > 0)) return null;
  if (op.abs) {
    // A 64/96 px root may carry a 32 px actor centered at +16/+32.
    // Keep a fixed bottom-left origin regardless of child transforms,
    // offsets, filters or animations. Offset machinery still fits its tile.
    if (op.submapRoot && !op.px && !op.py) {
      return [op.abs[0], op.abs[1], Math.max(tile, w), Math.max(tile, h)];
    }
    return [op.abs[0], op.abs[1], tile, tile];
  }
  if (Number.isFinite(op.tx) && Number.isFinite(op.ty) && (op.tx !== 0 || op.ty !== 0)) {
    return [op.tx * tile, op.ty * tile, tile, tile];
  }
  return [op.px, op.py, w, h];
}
