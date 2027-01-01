import { blurKernel, type GPUPlaneFilter, type GPUSprite, type GPUSurface } from './gpu-types.js';
import { expandSpriteBounds, finishSpriteBounds, isEmptyBounds, relayContentBounds, type SurfaceBounds } from './gpu-sprite-bounds.js';

export interface SurfaceWrite {
  revision: number;
  previous: number;
  region?: SurfaceBounds;
}

interface SpriteSnapshot {
  image: GPUSurface;
  x: number;
  y: number;
  width: number;
  height: number;
  alpha: number;
  blend: number;
  uv: GPUSprite['uv'];
  transform: GPUSprite['transform'];
  pivot: GPUSprite['pivot'];
  corners: readonly number[] | undefined;
  clip: GPUSprite['clip'];
  matrix: readonly number[] | undefined;
  imageRevision: number;
  premultiplied: boolean;
  smooth: boolean;
  coverage: SurfaceBounds;
}

function sameNumbers(a?: readonly number[], b?: readonly number[]): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  const len = a.length;
  if (len !== b.length) return false;
  for (let i = 0; i < len; i++) if (a[i] !== b[i]) return false;
  return true;
}

function sameSpriteToSnapshot(snap: SpriteSnapshot, b: GPUSprite): boolean {
  return snap.image === b.image && snap.x === b.x && snap.y === b.y &&
    snap.width === b.width && snap.height === b.height && snap.alpha === b.alpha &&
    snap.blend === b.blend && sameNumbers(snap.uv, b.uv) && sameNumbers(snap.transform, b.transform) &&
    sameNumbers(snap.pivot, b.pivot) && sameNumbers(snap.corners, b.corners) &&
    sameNumbers(snap.clip, b.clip) && sameNumbers(snap.matrix, b.matrix);
}

function sameSnapshotsGeometry(a: SpriteSnapshot, b: SpriteSnapshot): boolean {
  return a.image === b.image && a.x === b.x && a.y === b.y &&
    a.width === b.width && a.height === b.height && a.alpha === b.alpha &&
    a.blend === b.blend && sameNumbers(a.uv, b.uv) && sameNumbers(a.transform, b.transform) &&
    sameNumbers(a.pivot, b.pivot) && sameNumbers(a.corners, b.corners) &&
    sameNumbers(a.clip, b.clip) && sameNumbers(a.matrix, b.matrix);
}

function createSnapshot(
  sprite: GPUSprite,
  imageRevision: number,
  smooth: boolean,
  width: number,
  height: number,
  getBounds: (image: GPUSurface) => SurfaceBounds | undefined,
): SpriteSnapshot {
  const { image } = sprite;
  const sourceBounds = relayContentBounds(sprite, getBounds(image));
  const coverage: SurfaceBounds = [width, height, 0, 0];
  return {
    image,
    x: sprite.x,
    y: sprite.y,
    width: sprite.width,
    height: sprite.height,
    alpha: sprite.alpha,
    blend: sprite.blend,
    uv: sprite.uv ? [sprite.uv[0], sprite.uv[1], sprite.uv[2], sprite.uv[3]] : undefined,
    transform: sprite.transform ? [
      sprite.transform[0], sprite.transform[1], sprite.transform[2],
      sprite.transform[3], sprite.transform[4], sprite.transform[5],
    ] : undefined,
    pivot: sprite.pivot ? [sprite.pivot[0], sprite.pivot[1]] : undefined,
    corners: sprite.corners?.slice(),
    clip: sprite.clip ? sprite.clip.slice() as GPUSprite['clip'] : undefined,
    matrix: sprite.matrix?.slice(),
    imageRevision,
    premultiplied: image.premultiplied,
    smooth,
    coverage: expandSpriteBounds(coverage, sprite, 1, 1, sourceBounds)
      ? finishSpriteBounds(coverage, width, height) : [0, 0, width, height],
  };
}

function unionInPlace(dst: SurfaceBounds, src: SurfaceBounds): void {
  if (isEmptyBounds(src)) return;
  if (isEmptyBounds(dst)) {
    dst[0] = src[0];
    dst[1] = src[1];
    dst[2] = src[2];
    dst[3] = src[3];
    return;
  }
  if (src[0] < dst[0]) dst[0] = src[0];
  if (src[1] < dst[1]) dst[1] = src[1];
  if (src[2] > dst[2]) dst[2] = src[2];
  if (src[3] > dst[3]) dst[3] = src[3];
}

function compareSnapshots(
  old: SpriteSnapshot,
  current: SpriteSnapshot,
  getWrite: (image: GPUSurface) => SurfaceWrite,
  region: SurfaceBounds,
): boolean {
  if (old === current) return true;
  if (!sameSnapshotsGeometry(old, current) || old.premultiplied !== current.premultiplied ||
      old.smooth !== current.smooth) return false;
  if (old.imageRevision === current.imageRevision) return true;
  const write = getWrite(current.image);
  if (write.previous === old.imageRevision && write.region &&
      // A nearest, untransformed full-size relay maps the dirty pixels 1:1.
      relayContentBounds(current, write.region)) {
    unionInPlace(region, write.region);
    return true;
  }
  return false;
}

export function unionDamage(a: SurfaceBounds, b: SurfaceBounds): SurfaceBounds {
  if (isEmptyBounds(a)) return b;
  if (isEmptyBounds(b)) return a;
  return [Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[2], b[2]), Math.max(a[3], b[3])];
}

export function spriteDamage(sprites: readonly GPUSprite[], width: number, height: number,
  getWrite: (image: GPUSurface) => SurfaceWrite, getBounds: (image: GPUSurface) => SurfaceBounds | undefined, previous?: readonly SpriteSnapshot[]) {
  const len = sprites.length;
  let snapshots: SpriteSnapshot[] | undefined;
  const prevLen = previous ? previous.length : -1;
  if (previous && prevLen === len) {
    for (let i = 0; i < len; i++) {
      const sprite = sprites[i];
      const image = sprite.image;
      const imageRevision = getWrite(image).revision;
      const smooth = !!image.smooth;
      const old = previous[i];
      if (old.imageRevision === imageRevision && old.premultiplied === image.premultiplied &&
          old.smooth === smooth && sameSpriteToSnapshot(old, sprite)) {
        if (snapshots) snapshots[i] = old;
      } else {
        if (!snapshots) {
          snapshots = new Array<SpriteSnapshot>(len);
          for (let k = 0; k < i; k++) snapshots[k] = previous[k];
        }
        snapshots[i] = createSnapshot(sprite, imageRevision, smooth, width, height, getBounds);
      }
    }
    if (!snapshots) {
      return { snapshots: previous, region: [0, 0, 0, 0] as SurfaceBounds };
    }
  } else {
    snapshots = new Array<SpriteSnapshot>(len);
    for (let i = 0; i < len; i++) {
      const sprite = sprites[i];
      const image = sprite.image;
      const imageRevision = getWrite(image).revision;
      const smooth = !!image.smooth;
      const old = previous && i < prevLen ? previous[i] : undefined;
      if (old && old.imageRevision === imageRevision && old.premultiplied === image.premultiplied &&
          old.smooth === smooth && sameSpriteToSnapshot(old, sprite)) {
        snapshots[i] = old;
      } else {
        snapshots[i] = createSnapshot(sprite, imageRevision, smooth, width, height, getBounds);
      }
    }
  }
  if (!previous) return { snapshots, region: undefined };
  const region: SurfaceBounds = [0, 0, 0, 0];
  let start = 0, oldEnd = previous.length, newEnd = snapshots.length;
  while (start < oldEnd && start < newEnd && compareSnapshots(previous[start], snapshots[start], getWrite, region)) start++;
  while (oldEnd > start && newEnd > start && compareSnapshots(previous[oldEnd - 1], snapshots[newEnd - 1], getWrite, region)) {
    oldEnd--;
    newEnd--;
  }
  if (oldEnd - start === newEnd - start) {
    for (let i = start; i < oldEnd; i++) {
      if (!compareSnapshots(previous[i], snapshots[i], getWrite, region)) {
        unionInPlace(region, previous[i].coverage);
        unionInPlace(region, snapshots[i].coverage);
      }
    }
  } else {
    for (let i = start; i < oldEnd; i++) unionInPlace(region, previous[i].coverage);
    for (let i = start; i < newEnd; i++) unionInPlace(region, snapshots[i].coverage);
  }
  return { snapshots, region };
}

/** Propagate input damage through each sampling pass, in execution order. */
export function spatialDamage(damage: SurfaceBounds, width: number, height: number,
  filter: Extract<GPUPlaneFilter, { type: 'shadow' | 'bloom' | 'blur' }>): SurfaceBounds[] {
  const expand = (region: SurfaceBounds, x: number, y: number): SurfaceBounds => finishSpriteBounds(
    [region[0] - x, region[1] - y, region[2] + x, region[3] + y], width, height);
  if (filter.type === 'shadow') {
    const grow = Math.min(16, Math.max(0, Math.ceil(filter.offset ?? 0)));
    const radius = Math.ceil(filter.blur * 1.5);
    const grown = expand(damage, grow, grow);
    // Linear taps may reach the texel past the last nominal sample.
    const horizontal = expand(grown, radius + 1, 0);
    const vertical = expand(horizontal, Math.ceil(Math.abs(filter.x)) + 1,
      radius + Math.ceil(Math.abs(filter.y)) + 1);
    return grow > 0 ? [grown, horizontal, vertical] : [horizontal, vertical];
  } else {
    const radius = blurKernel(filter.size, width, height).radius;
    if (filter.type === 'bloom') {
      const grow = Math.min(32, Math.max(0, Math.ceil(filter.offset)));
      const extract = expand(damage, grow, grow);
      const horizontal = expand(extract, radius, 0);
      const vertical = expand(horizontal, 0, radius);
      return filter.size > 0 ? [extract, horizontal, vertical, vertical] : [extract, extract];
    } else {
      const horizontal = expand(damage, radius, 0);
      return [horizontal, expand(horizontal, 0, radius)];
    }
  }
}
