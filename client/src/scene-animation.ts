// A binding owns the flattened slots for one animated atom at one screen location.
// Static atoms and the plane/layer sort are independent of timeline sampling.
import { invalidateOpKey } from './render-cache.js';
import { appAlphaAnimationEnd, appEffectiveAlpha, appearanceEnd, animatesOnly, sample } from './animate.js';
import type { Color } from './color.js';
import { sideMapOffsetRow } from './layer.js';
import type { App, Atom } from './protocol.js';
import { FLOAT_PLANE, flatten, flattenState, TILE, type DrawOp, type MaptextOp } from './sprites.js';
import type { Transform } from './transform.js';

export interface AnimationBinding {
  end: number;
  update(time: number, dirty: Set<number>, scale?: readonly [number, number]): void;
}

const offsets = ['x', 'w', 'y', 'z'];
const numericKeys = [...offsets, 'a', 'tr', 'c'];

interface YRangeInfo {
  min: number;
  max: number;
  finite: boolean;
}

function yRange(app: App): YRangeInfo | null {
  const baseY = app.y ?? 0;
  if (!app.an?.length) return { min: baseY, max: baseY, finite: false };
  let hasY = false;
  let hasFiniteY = false;
  let minBase = Infinity, maxBase = -Infinity;
  let parallelMinDelta = 0, parallelMaxDelta = 0;
  let sawBaseY = false;
  for (const track of app.an) {
    let trackMin = Infinity, trackMax = -Infinity;
    let firstY: number | undefined;
    let hasTrackY = false;
    let overshoot = false;
    for (const step of track.st) {
      const curve = step.e & 63;
      const stepOvershoot = curve === 5 || curve === 6; // elastic / back
      for (const [key, from, to] of step.v) {
        if (key !== 'y') continue;
        if (typeof from !== 'number' || typeof to !== 'number' || !Number.isFinite(from) || !Number.isFinite(to)) return null;
        hasY = true;
        hasTrackY = true;
        if (firstY === undefined) firstY = from;
        if (from < trackMin) trackMin = from;
        if (from > trackMax) trackMax = from;
        if (to < trackMin) trackMin = to;
        if (to > trackMax) trackMax = to;
        if (stepOvershoot) overshoot = true;
      }
    }
    if (!hasTrackY) continue;
    if (track.l > 0) hasFiniteY = true;
    if (overshoot) {
      const pad = (trackMax - trackMin) * 0.5;
      trackMin -= pad;
      trackMax += pad;
    }
    if (track.parallel || track.mode === 'parallel') {
      const ref = firstY!;
      parallelMinDelta += Math.min(0, trackMin - ref);
      parallelMaxDelta += Math.max(0, trackMax - ref);
    } else {
      sawBaseY = true;
      if (trackMin < minBase) minBase = trackMin;
      if (trackMax > maxBase) maxBase = trackMax;
    }
  }
  if (!hasY) return { min: baseY, max: baseY, finite: false };
  const lo = (sawBaseY ? Math.min(baseY, minBase) : baseY) + parallelMinDelta;
  const hi = (sawBaseY ? Math.max(baseY, maxBase) : baseY) + parallelMaxDelta;
  return { min: lo, max: hi, finite: hasFiniteY };
}

function supported(app: App, plane: number, sideMap: boolean, lockedSideY = false, minAccum = 0, maxAccum = 0, top = true): boolean {
  if (app.particles || !animatesOnly(app.an, numericKeys)) return false;
  let nextMin = minAccum, nextMax = maxAccum;
  if (sideMap && !lockedSideY) {
    const range = yRange(app);
    if (!range) return false;
    const stepY = top ? (app.step?.[1] ?? 0) : 0;
    nextMin = minAccum + range.min - stepY;
    nextMax = maxAccum + range.max - stepY;
    if (sideMapOffsetRow(0, nextMin) !== sideMapOffsetRow(0, nextMax)) return false;
    if (range.finite || (nextMin !== nextMax && nextMin < 0)) return false;
  }
  const pl = app.p === undefined || app.p <= FLOAT_PLANE ? plane : app.p;
  const keepTogether = ((app.f ?? 0) & 32) !== 0;
  const openGroup = !!app.filters?.length || (keepTogether && ((app.o?.length ?? 0) > 0 || (app.u?.length ?? 0) > 0 || !!app.mt || !!app.particles));
  const childOk = (child: App) => {
    const planeChange = child.p !== undefined && child.p > FLOAT_PLANE && child.p !== pl;
    const keepApart = ((child.f ?? 0) & 64) !== 0;
    const detached = keepApart || planeChange;
    const multiTileOffset = !openGroup && !lockedSideY && Math.abs(child.y ?? 0) >= TILE;
    const childLockedSideY = !detached && !multiTileOffset && (lockedSideY || keepTogether);
    return supported(child, pl, sideMap, childLockedSideY, nextMin, nextMax, false);
  };
  return (app.o ?? []).every(childOk) && (app.u ?? []).every(childOk);
}

// Colors can contain matrices; compare their small numeric arrays without
// serializing a string per sprite per frame.
export function sameValue(a: unknown, b: unknown): boolean {
  return a === b || (Array.isArray(a) && Array.isArray(b) && a.length === b.length &&
    a.every((value, i) => sameValue(value, b[i])));
}

function sameFilter(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object') return false;
  const oa = a as Record<string, unknown>;
  const ob = b as Record<string, unknown>;
  const keysA = Object.keys(oa);
  const keysB = Object.keys(ob);
  if (keysA.length !== keysB.length) return false;
  for (const k of keysA) {
    if (k === 'an') continue;
    if (!sameValue(oa[k], ob[k])) return false;
  }
  return true;
}

export function sameFilters(a: readonly unknown[] | undefined, b: readonly unknown[] | undefined): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (!sameFilter(a[i], b[i])) return false;
  return true;
}

type Slot = DrawOp | MaptextOp;
function copyValues(dest: Slot, src: Slot, dirty: Set<number>, scale?: readonly [number, number]) {
  if ('hitOrigin' in dest && 'hitOrigin' in src) dest.hitOrigin = src.hitOrigin;
  const filtersChanged = !('html' in dest) && !('html' in src) && !sameFilters(dest.filters, src.filters);
  if (!filtersChanged && dest.px === src.px && dest.py === src.py && dest.alpha === src.alpha &&
      sameValue(dest.colors, src.colors) && sameValue(dest.transform, src.transform)) return;
  const prevPx = dest.px, prevPy = dest.py, prevAlpha = dest.alpha;
  const visualChanged = !scale || filtersChanged || !!dest.transform || !!src.transform
    || ('html' in dest)
    || !sameValue(dest.colors, src.colors) || !sameValue(dest.transform, src.transform)
    || Math.round(prevAlpha * 255) !== Math.round(src.alpha * 255)
    || Math.round(prevPx * scale[0]) !== Math.round(src.px * scale[0])
    || Math.round(prevPy * scale[1]) !== Math.round(src.py * scale[1]);
  dest.px = src.px;
  dest.py = src.py;
  dest.alpha = src.alpha;
  dest.transform = src.transform;
  if ('html' in dest) dest.colors = src.colors;
  else {
    dest.colors = src.colors ?? [];
    if (filtersChanged && !('html' in src)) dest.filters = src.filters;
  }
  if (visualChanged) {
    invalidateOpKey(dest);
    dirty.add(dest.plane);
  }
}

export function bindAnimation(row: Atom, end: number, time: number | null, sequence: number,
  pos: [number, number] | undefined, sprites: DrawOp[], hits: DrawOp[] | undefined,
  texts: MaptextOp[], sideMap = false, locApp?: App): AnimationBinding | undefined {
  const app = row[5];
  // Under SIDE_MAP, animating pixel_y (`y`) only requires structural re-layout
  // when keyframes can cross a sideMapOffsetRow bucket boundary; small bobbing
  // (e.g. ghost pixel_y in [0, 2]) stays on the fast in-place binding.
  const anchorY = row[9] ?? 0;
  if (!supported(app, row[11] ?? 0, sideMap && !pos, false, anchorY, anchorY, true)) return;
  const locAlphaAnimated = !!locApp && appAlphaAnimationEnd(locApp) > -Infinity;
  // A KEEP_TOGETHER root with children opens/closes a composite groupAnchor when
  // its effective alpha crosses 1.0, so fall back to structural re-layout if a
  // loc alpha animation starts without an anchor already open.
  if (locAlphaAnimated && ((app.f ?? 0) & 32) !== 0
      && ((app.o?.length ?? 0) > 0 || (app.u?.length ?? 0) > 0 || !!app.mt || !!app.particles)
      && !sprites.some(op => op.groupAnchor)) {
    return;
  }
  const onlyRootOffsets = !locAlphaAnimated && app.an && animatesOnly(app.an, offsets)
    && !(app.filters?.some(f => f.an?.length))
    && !(app.o ?? []).some(child => appearanceEnd(child) > -Infinity)
    && !(app.u ?? []).some(child => appearanceEnd(child) > -Infinity);
  if (onlyRootOffsets) {
    const position = (wt: number | null) => {
      const v = wt === null ? null : sample(app.an!, wt, app.as, app) as Partial<App> | null;
      return [(v?.x ?? app.x ?? 0) + (v?.w ?? app.w ?? 0), (v?.y ?? app.y ?? 0) + (v?.z ?? app.z ?? 0)];
    };
    const [x, y] = position(time);
    const slots = [...sprites, ...(hits ?? []), ...texts].map(op => ({
      op, x: op.px - x, y: op.py - y,
      hasVisualDetail: 'html' in op || !!op.transform || !!('filters' in op && op.filters?.length),
      lastQx: Math.round(op.px), lastQy: Math.round(op.py), lastSx: 1, lastSy: 1,
    }));
    let lastX = x, lastY = y;
    return { end, update(wt, dirty, scale) {
      const [dx, dy] = position(wt);
      if (lastX === dx && lastY === dy) return;
      lastX = dx;
      lastY = dy;
      const sx = scale ? scale[0] : 0, sy = scale ? scale[1] : 0;
      for (const slot of slots) {
        const nx = slot.x + dx, ny = slot.y + dy;
        slot.op.px = nx;
        slot.op.py = ny;
        if (scale && !slot.hasVisualDetail) {
          const qx = Math.round(nx * sx), qy = Math.round(ny * sy);
          if (qx === slot.lastQx && qy === slot.lastQy && sx === slot.lastSx && sy === slot.lastSy) continue;
          slot.lastQx = qx; slot.lastQy = qy; slot.lastSx = sx; slot.lastSy = sy;
        }
        invalidateOpKey(slot.op);
        dirty.add(slot.op.plane);
      }
    } };
  }

  // Root-only numeric animations touching offsets, alpha (`a`), transform (`tr`),
  // and/or color (`c`) without overlays, underlays, animated filters, KEEP_TOGETHER,
  // or animated loc alpha. Updates flattened slots in-place with a single `sample()`
  // call per frame and preserves `op.colors` array identity whenever `c` is static
  // or unchanged so downstream `leafColors` WeakMaps stay 100% warm.
  const onlyRootNumeric = !locAlphaAnimated && !!app.an && animatesOnly(app.an, numericKeys)
    && !(app.filters?.some(f => f.an?.length))
    && !(app.o?.length) && !(app.u?.length)
    && ((app.f ?? 0) & 32) === 0;
  if (onlyRootNumeric) {
    let animXY = false, animA = false, animTr = false, animC = false;
    for (let ti = 0; ti < app.an!.length; ti++) {
      const steps = app.an![ti].st;
      for (let si = 0; si < steps.length; si++) {
        const vars = steps[si].v;
        for (let vi = 0; vi < vars.length; vi++) {
          const k = vars[vi][0];
          if (k === 'x' || k === 'w' || k === 'y' || k === 'z') animXY = true;
          else if (k === 'a') animA = true;
          else if (k === 'tr') animTr = true;
          else if (k === 'c') animC = true;
        }
      }
    }
    const rootAlphaScale = ((app.f ?? 0) & 4) !== 0
      ? 1 : (locApp ? appEffectiveAlpha(locApp, null) : 1);
    const readSample = (wt: number | null) => {
      const v = wt === null ? null : sample(app.an!, wt, app.as, app) as Partial<App> | null;
      const dx = ((v && 'x' in v ? (v.x as number | undefined) : app.x) ?? 0)
        + ((v && 'w' in v ? (v.w as number | undefined) : app.w) ?? 0);
      const dy = ((v && 'y' in v ? (v.y as number | undefined) : app.y) ?? 0)
        + ((v && 'z' in v ? (v.z as number | undefined) : app.z) ?? 0);
      const rawA = (v && 'a' in v ? (v.a as number | undefined) : app.a) ?? 255;
      const alpha = rootAlphaScale * (rawA / 255);
      const tr = (v && 'tr' in v ? v.tr : app.tr) as Transform | undefined;
      const c = (v && 'c' in v ? v.c : app.c) as Color | undefined;
      return { dx, dy, alpha, tr, c };
    };
    const init = readSample(time);
    const slots = [...sprites, ...(hits ?? []), ...texts].map(op => {
      const isAnchor = 'groupAnchor' in op && !!op.groupAnchor;
      return {
        op,
        isAnchor,
        baseX: op.px - init.dx,
        baseY: op.py - init.dy,
        hasVisualDetail: 'html' in op || !!('filters' in op && op.filters?.length),
        lastQx: Math.round(op.px),
        lastQy: Math.round(op.py),
        lastQa: Math.round(op.alpha * 255),
        lastSx: 1,
        lastSy: 1,
      };
    });
    let lastX = init.dx, lastY = init.dy, lastA = init.alpha;
    let lastTr: Transform | undefined = init.tr;
    let lastC: Color | undefined = init.c;
    return {
      end,
      update(wt, dirty, scale) {
        const v = sample(app.an!, wt, app.as, app) as Partial<App> | null;
        const dx = animXY
          ? (((v && 'x' in v ? (v.x as number | undefined) : app.x) ?? 0)
            + ((v && 'w' in v ? (v.w as number | undefined) : app.w) ?? 0))
          : lastX;
        const dy = animXY
          ? (((v && 'y' in v ? (v.y as number | undefined) : app.y) ?? 0)
            + ((v && 'z' in v ? (v.z as number | undefined) : app.z) ?? 0))
          : lastY;
        const na = animA
          ? rootAlphaScale * (((v && 'a' in v ? (v.a as number | undefined) : app.a) ?? 255) / 255)
          : lastA;
        const ntr = animTr
          ? ((v && 'tr' in v ? v.tr : app.tr) as Transform | undefined)
          : lastTr;
        const nc = animC
          ? ((v && 'c' in v ? v.c : app.c) as Color | undefined)
          : lastC;

        const xyChanged = animXY && (dx !== lastX || dy !== lastY);
        const aChanged = animA && na !== lastA;
        const trChanged = animTr && !sameValue(lastTr, ntr);
        const cChanged = animC && !sameValue(lastC, nc);
        if (!xyChanged && !aChanged && !trChanged && !cChanged) return;

        lastX = dx;
        lastY = dy;
        lastA = na;
        lastTr = ntr;
        lastC = nc;
        const nextColors: Color[] | undefined = cChanged ? (nc ? [nc] : []) : undefined;
        const sx = scale ? scale[0] : 0, sy = scale ? scale[1] : 0;

        for (let i = 0; i < slots.length; i++) {
          const slot = slots[i];
          const op = slot.op;
          if (slot.isAnchor) {
            // For !KEEP_TOGETHER filtered groups, groupAnchor holds only position
            // (alpha=1, colors=[], transform=undefined stay invariant).
            if (!xyChanged) continue;
            op.px = slot.baseX + dx;
            op.py = slot.baseY + dy;
            invalidateOpKey(op);
            dirty.add(op.plane);
            continue;
          }
          const prevHadTr = !!op.transform;
          if (xyChanged) {
            op.px = slot.baseX + dx;
            op.py = slot.baseY + dy;
          }
          if (aChanged) op.alpha = na;
          if (trChanged) op.transform = ntr;
          if (cChanged) op.colors = nextColors!;

          if (scale && !slot.hasVisualDetail && !prevHadTr && !op.transform && !cChanged && !trChanged) {
            const qx = Math.round(op.px * sx);
            const qy = Math.round(op.py * sy);
            const qa = Math.round(op.alpha * 255);
            if (qx === slot.lastQx && qy === slot.lastQy && qa === slot.lastQa
                && sx === slot.lastSx && sy === slot.lastSy) {
              continue;
            }
            slot.lastQx = qx;
            slot.lastQy = qy;
            slot.lastQa = qa;
            slot.lastSx = sx;
            slot.lastSy = sy;
          }
          invalidateOpKey(op);
          dirty.add(op.plane);
        }
      },
    };
  }

  // Re-evaluate inherited appearance values for this tree only. Sequence numbers
  // and op counts stay invariant for numeric keys, including KEEP_TOGETHER groups.
  const next: DrawOp[] = [], nextHits: DrawOp[] = [], nextText: MaptextOp[] = [];
  const select = flattenState.sprite;
  return { end, update(wt, dirty, scale) {
    next.length = nextHits.length = nextText.length = 0;
    flattenState.animTime = wt;
    flattenState.maptext = nextText;
    flattenState.sprite = select;
    try {
      const inheritedAlpha = locApp ? appEffectiveAlpha(locApp, wt) : 1;
      flatten(row, next, { n: sequence }, pos, hits && nextHits, false, sideMap, 0, inheritedAlpha);
    } finally {
      flattenState.animTime = null;
      flattenState.maptext = null;
      flattenState.sprite = null;
    }
    sprites.forEach((op, i) => copyValues(op, next[i], dirty, scale));
    hits?.forEach((op, i) => copyValues(op, nextHits[i], dirty, scale));
    texts.forEach((op, i) => copyValues(op, nextText[i], dirty, scale));
  } };
}
