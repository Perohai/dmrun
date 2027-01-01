import type { GPUSprite } from './gpu-types.js';

/** Half-open bounds of potentially nonzero texels, in bottom-left texture coordinates. */
export type SurfaceBounds = [left: number, bottom: number, right: number, top: number];

export function isEmptyBounds(bounds: SurfaceBounds): boolean {
  return bounds[2] <= bounds[0] || bounds[3] <= bounds[1];
}

/** Whether a relay maps source texels directly to the same pixels in the destination.
 * The caller must also ensure the logical and backing coordinate scales are 1:1. */
export function relayContentBounds(sprite: GPUSprite, bounds: SurfaceBounds | undefined): SurfaceBounds | undefined {
  const source = sprite.image;
  if (!bounds || source.smooth || source.width < 480 || source.height < 480 || sprite.x !== 0 || sprite.y !== 0 ||
      source.width !== sprite.width || source.height !== sprite.height ||
      (sprite.blend !== 0 && sprite.blend !== 1) || !Number.isFinite(sprite.alpha) || sprite.matrix || sprite.uv ||
      sprite.transform || sprite.corners || sprite.clip) return undefined;
  return bounds;
}

/** Project known transparent margins into a higher-density destination.
 * Keep the original vertices and sampler, and pad beyond the source texel
 * footprint and destination rounding before using these bounds as a scissor. */
export function scaledRelayContentBounds(sprite: GPUSprite, bounds: SurfaceBounds | undefined, sx: number, sy: number,
  width: number, height: number): SurfaceBounds | undefined {
  const source = sprite.image;
  if (!bounds || source.width < 480 || source.height < 480 || sprite.x !== 0 || sprite.y !== 0 ||
      Math.abs(sprite.width * sx - width) > 1e-6 || Math.abs(sprite.height * sy - height) > 1e-6 ||
      (sprite.blend !== 0 && sprite.blend !== 1) || !Number.isFinite(sprite.alpha) || sprite.matrix || sprite.uv ||
      sprite.transform || sprite.corners || sprite.clip) return undefined;
  if (isEmptyBounds(bounds)) return [0, 0, 0, 0];
  const dx = width / source.width, dy = height / source.height;
  const pad = source.smooth ? 1 : 0;
  return finishSpriteBounds([
    Math.floor((bounds[0] - pad) * dx) - 1,
    Math.floor((bounds[1] - pad) * dy) - 1,
    Math.ceil((bounds[2] + pad) * dx) + 1,
    Math.ceil((bounds[3] + pad) * dy) + 1,
  ], width, height);
}

/** An empty full-plane relay is independent of its sampling scale. */
export function isEmptyScaledRelay(sprite: GPUSprite, bounds: SurfaceBounds | undefined, sx: number, sy: number,
  width: number, height: number): boolean {
  const source = sprite.image;
  return !!bounds && isEmptyBounds(bounds)
    && source.width >= 480 && source.height >= 480 && sprite.x === 0 && sprite.y === 0
    && Math.abs(sprite.width * sx - width) <= 1e-6 && Math.abs(sprite.height * sy - height) <= 1e-6
    && (sprite.blend === 0 || sprite.blend === 1) && Number.isFinite(sprite.alpha)
    && !sprite.matrix && !sprite.uv && !sprite.transform && !sprite.corners && !sprite.clip;
}

/** Include the sprite's output only when its geometry has known bounds.
 * The caller starts from a transparent surface and stops using bounds on false. */
export function expandSpriteBounds(bounds: SurfaceBounds, sprite: GPUSprite, sx: number, sy: number,
  sourceBounds?: SurfaceBounds, maxRight?: number, maxTop?: number): boolean {
  if (maxRight !== undefined && maxTop !== undefined &&
      bounds[0] <= 0 && bounds[1] <= 0 && bounds[2] >= maxRight && bounds[3] >= maxTop) {
    return true;
  }
  if (sprite.transform || sprite.corners || sprite.width < 0 || sprite.height < 0 ||
      !Number.isFinite(sprite.x + sprite.y + sprite.width + sprite.height)) return false;
  // Leave a texel at each geometry edge for float vertex rounding.
  const left = sourceBounds ? sourceBounds[0] : Math.floor(sprite.x * sx) - 1;
  const bottom = sourceBounds ? sourceBounds[1] : Math.floor(sprite.y * sy) - 1;
  const right = sourceBounds ? sourceBounds[2] : Math.ceil((sprite.x + sprite.width) * sx) + 1;
  const top = sourceBounds ? sourceBounds[3] : Math.ceil((sprite.y + sprite.height) * sy) + 1;
  if (left < bounds[0]) bounds[0] = left;
  if (bottom < bounds[1]) bounds[1] = bottom;
  if (right > bounds[2]) bounds[2] = right;
  if (top > bounds[3]) bounds[3] = top;
  return true;
}

export function finishSpriteBounds(bounds: SurfaceBounds, width: number, height: number): SurfaceBounds {
  bounds[0] = Math.max(0, bounds[0]);
  bounds[1] = Math.max(0, bounds[1]);
  bounds[2] = Math.min(width, bounds[2]);
  bounds[3] = Math.min(height, bounds[3]);
  return isEmptyBounds(bounds) ? [0, 0, 0, 0] : bounds;
}

export function relayBoundsClip(bounds: SurfaceBounds, sprite: GPUSprite, sx = 1, sy = 1): GPUSprite['clip'] {
  if (bounds[0] || bounds[1] || bounds[2] !== sprite.width * sx || bounds[3] !== sprite.height * sy) {
    return [bounds[0] / sx, bounds[1] / sy, (bounds[2] - bounds[0]) / sx, (bounds[3] - bounds[1]) / sy];
  }
  return undefined;
}

const CELL_SIZE = 32;
const MAX_SPRITE_CELLS = 16;
const CELL_BIAS = 1_048_576;
const CELL_STRIDE = 2_097_152;

function spriteClipKey(clip: GPUSprite['clip']): string {
  return clip ? `${clip[0]},${clip[1]},${clip[2]},${clip[3]}` : '';
}

function spriteCellBounds(sprite: GPUSprite): [number, number, number, number] | null {
  if (sprite.transform || sprite.corners) return null;
  let x0 = Math.min(sprite.x, sprite.x + sprite.width);
  let x1 = Math.max(sprite.x, sprite.x + sprite.width);
  let y0 = Math.min(sprite.y, sprite.y + sprite.height);
  let y1 = Math.max(sprite.y, sprite.y + sprite.height);
  if (sprite.clip) {
    const [cx, cy, cw, ch] = sprite.clip;
    x0 = Math.max(x0, cx);
    y0 = Math.max(y0, cy);
    x1 = Math.max(x0, Math.min(x1, cx + cw));
    y1 = Math.max(y0, Math.min(y1, cy + ch));
  }
  if (!Number.isFinite(x0) || !Number.isFinite(y0) || !Number.isFinite(x1) || !Number.isFinite(y1)) {
    return null;
  }
  const cx0 = Math.floor(x0 / CELL_SIZE);
  const cy0 = Math.floor(y0 / CELL_SIZE);
  const cx1 = Math.floor(Math.max(x0, x1 - 5e-4) / CELL_SIZE);
  const cy1 = Math.floor(Math.max(y0, y1 - 5e-4) / CELL_SIZE);
  if (cx1 < cx0 || cy1 < cy0) return null;
  if ((cx1 - cx0 + 1) * (cy1 - cy0 + 1) > MAX_SPRITE_CELLS) return null;
  if (cx0 < -CELL_BIAS || cy0 < -CELL_BIAS || cx1 >= CELL_BIAS || cy1 >= CELL_BIAS) return null;
  return [cx0, cy0, cx1, cy1];
}

/**
 * Compact alternating non-overlapping sprite blend runs (e.g. per-tile liquid base + `BLEND_ADD`
 * shine overlays) into minimal same-blend batches while strictly preserving Painter's Algorithm
 * Z-order across any overlapping sprites. Zero-allocation O(N) fast path when fewer than 2
 * blend/clip transitions occur.
 */
export function coalesceNonOverlappingSpriteBlends(sprites: readonly GPUSprite[]): readonly GPUSprite[] {
  const n = sprites.length;
  if (n < 3) return sprites;

  let runs = 1;
  let prevBlend = sprites[0].blend;
  let prevClip = spriteClipKey(sprites[0].clip);
  for (let i = 1; i < n; i++) {
    const b = sprites[i].blend;
    const c = spriteClipKey(sprites[i].clip);
    if (b !== prevBlend || c !== prevClip) {
      runs++;
      prevBlend = b;
      prevClip = c;
    }
  }
  if (runs < 3) return sprites;

  const cellLastBucket = new Map<number, number>();
  const buckets: { blend: number; clipKey: string; list: GPUSprite[] }[] = [];
  let globalBarrier = -1;

  for (let i = 0; i < n; i++) {
    const sprite = sprites[i];
    const b = sprite.blend;
    const clipKey = spriteClipKey(sprite.clip);
    const cells = spriteCellBounds(sprite);
    let minBucket = 0;
    if (cells) {
      let blocker = globalBarrier;
      const [cx0, cy0, cx1, cy1] = cells;
      for (let cy = cy0; cy <= cy1; cy++) {
        for (let cx = cx0; cx <= cx1; cx++) {
          const hit = cellLastBucket.get((cx + CELL_BIAS) * CELL_STRIDE + (cy + CELL_BIAS));
          if (hit !== undefined && hit > blocker) blocker = hit;
        }
      }
      minBucket = blocker >= 0 ? blocker : 0;
    } else {
      minBucket = Math.max(0, buckets.length - 1);
    }

    let chosen = -1;
    for (let k = minBucket; k < buckets.length; k++) {
      if (buckets[k].blend === b && buckets[k].clipKey === clipKey) {
        chosen = k;
        break;
      }
    }
    if (chosen >= 0) {
      buckets[chosen].list.push(sprite);
    } else {
      chosen = buckets.length;
      buckets.push({ blend: b, clipKey, list: [sprite] });
    }

    if (cells) {
      const [cx0, cy0, cx1, cy1] = cells;
      for (let cy = cy0; cy <= cy1; cy++) {
        for (let cx = cx0; cx <= cx1; cx++) {
          cellLastBucket.set((cx + CELL_BIAS) * CELL_STRIDE + (cy + CELL_BIAS), chosen);
        }
      }
    } else if (chosen > globalBarrier) {
      globalBarrier = chosen;
    }
  }

  if (buckets.length >= runs) return sprites;

  const out: GPUSprite[] = new Array(n);
  let cursor = 0;
  for (let k = 0; k < buckets.length; k++) {
    const list = buckets[k].list;
    for (let j = 0; j < list.length; j++) out[cursor++] = list[j];
  }
  return out;
}
