import { cacheKey } from './render-cache.js';
import { bandPixelsFlipped, cropCanvas } from './tile-atlas.js';
import { trySurfaceUploadPixels, type SurfacePixels } from './sight-shade.js';
import { colorMatrix, type Color } from './color.js';
import { icon, rawPixels, invalidateDeferredUpload } from './sprites.js';
import type { GPUBackend, GPUSprite, GPUSurface, GPUTextureRegion } from './gpu-types.js';

export type CpuBakedFilter =
  | { type: 'displace'; icon: string; x: number; y: number; size: number; flags: number }
  | { type: 'layer'; icon: string; x: number; y: number; blend: number; underlay: boolean; matrix?: readonly number[] };

export type GLSurface = GPUSurface;
export type GLSprite = GPUSprite;

export interface GLRawPixels { width: number; height: number; data: Uint8Array }
export type GLTextureRegion = GPUTextureRegion;

const UPLOAD_PIXEL_BUDGET = 512 * 512;
const BURST_PIXEL_BUDGET = 8 * UPLOAD_PIXEL_BUDGET;
const UPLOAD_TIME_BUDGET_MS = 2.0;
const BURST_TIME_BUDGET_MS = 5.0;
const DYNAMIC_ATLAS_SIZE = 2048;
const DYNAMIC_ATLAS_MAX_FRAME = 128;
const DYNAMIC_ATLAS_MAX_WHOLE = 256;
const DYNAMIC_ATLAS_MAX_WHOLE_PIXELS = 256 * 256;
const DYNAMIC_ATLAS_BYTES = DYNAMIC_ATLAS_SIZE * DYNAMIC_ATLAS_SIZE * 4;
// Protect recently-drawn dynamic atlas slots/pages so an earlier plane in frame E
// never evicts or wipes a live working-set page still needed by later planes in
// frame E (which would trigger cascading 32-upload-cap deferrals and flickering).
const ATLAS_SLOT_COLD_FRAMES = 4;
const ATLAS_PAGE_COLD_FRAMES = 8;
const ATLAS_SLOT_SYM = Symbol('atlasSlot');
type TaggedUv = readonly number[] & { [ATLAS_SLOT_SYM]?: AtlasSlot };

interface AtlasShelf {
  y: number;
  cellW: number;
  cellH: number;
  nextX: number;
  freeX: number[];
}
interface AtlasPage {
  key: string;
  surface: GPUSurface;
  entry: TextureEntry;
  binary: boolean;
  shelves: AtlasShelf[];
  nextY: number;
  pinnedEpoch: number;
  slots: Set<AtlasSlot>;
}
export interface TexturePinToken {
  readonly alive: boolean;
}

interface AtlasSlot extends TexturePinToken {
  readonly isSlot: true;
  readonly owner: GLTextures;
  key: string;
  page: AtlasPage;
  shelf: AtlasShelf;
  x: number;
  y: number;
  epoch: number;
  alive: boolean;
  region: GLTextureRegion;
  cells?: Map<number, CachedCell>;
  cell?: number;
}

interface TextureEntry extends TexturePinToken {
  readonly isSlot: false;
  readonly owner: GLTextures;
  key: string;
  surface: GPUSurface;
  bytes: number;
  epoch: number;
  alive: boolean;
  cells?: Map<number, CachedCell>;
  cell?: number;
  atlasPage?: AtlasPage;
}
type PinToken = AtlasSlot | TextureEntry;
interface CachedCell { owner?: TextureEntry; slot?: AtlasSlot; region: GLTextureRegion }

function atlasBucket(size: number): number {
  if (size <= 32) return 32;
  if (size <= 48) return 48;
  if (size <= 64) return 64;
  if (size <= 96) return 96;
  if (size <= 128) return 128;
  if (size <= 192) return 192;
  if (size <= 256) return 256;
  if (size <= 384) return 384;
  return 512;
}

const MAX_FLIP_SCRATCH_BYTES = 4 * 1024 * 1024;
let flipScratch = new Uint8Array(0);
function getFlipScratch(bytes: number): Uint8Array {
  if (bytes > MAX_FLIP_SCRATCH_BYTES) return new Uint8Array(bytes);
  if (flipScratch.length < bytes) flipScratch = new Uint8Array(Math.max(bytes, flipScratch.length * 2));
  return flipScratch.subarray(0, bytes);
}

function binaryAlpha(pixels: ArrayLike<number>): boolean {
  for (let i = 3; i < pixels.length; i += 4) if (pixels[i] !== 0 && pixels[i] !== 255) return false;
  return true;
}

function clampByte(v: number): number {
  return v <= 0 ? 0 : v >= 255 ? 255 : Math.round(v);
}

/** Sample straight-RGBA Y-up buffer bilinearly in premultiplied space (matches gl-compositor sampleBilinearUnprem). */
function sampleBilinearYUp(
  buf: Uint8Array, w: number, h: number, fx: number, fy: number, out: Float32Array,
): void {
  const cx = fx < 0 ? 0 : fx > w - 1 ? w - 1 : fx;
  const cy = fy < 0 ? 0 : fy > h - 1 ? h - 1 : fy;
  const x0 = Math.floor(cx), y0 = Math.floor(cy);
  const x1 = x0 + 1 < w ? x0 + 1 : x0;
  const y1 = y0 + 1 < h ? y0 + 1 : y0;
  const tx = cx - x0, ty = cy - y0;
  const w00 = (1 - tx) * (1 - ty), w10 = tx * (1 - ty), w01 = (1 - tx) * ty, w11 = tx * ty;
  const i00 = (y0 * w + x0) * 4, i10 = (y0 * w + x1) * 4;
  const i01 = (y1 * w + x0) * 4, i11 = (y1 * w + x1) * 4;
  const a00 = (buf[i00 + 3] / 255) * w00;
  const a10 = (buf[i10 + 3] / 255) * w10;
  const a01 = (buf[i01 + 3] / 255) * w01;
  const a11 = (buf[i11 + 3] / 255) * w11;
  const a = a00 + a10 + a01 + a11;
  if (a <= 1e-6) {
    out[0] = 0; out[1] = 0; out[2] = 0; out[3] = 0;
    return;
  }
  const invA = 1 / (255 * a);
  out[0] = (buf[i00] * a00 + buf[i10] * a10 + buf[i01] * a01 + buf[i11] * a11) * invA;
  out[1] = (buf[i00 + 1] * a00 + buf[i10 + 1] * a10 + buf[i01 + 1] * a01 + buf[i11 + 1] * a11) * invA;
  out[2] = (buf[i00 + 2] * a00 + buf[i10 + 2] * a10 + buf[i01 + 2] * a01 + buf[i11 + 2] * a11) * invA;
  out[3] = a;
}

function applyColorMatrixStraight(buf: Uint8Array, m: readonly number[]): void {
  for (let i = 0; i < buf.length; i += 4) {
    const a = buf[i + 3] / 255;
    if (a === 0 && m[16] === 0 && m[17] === 0 && m[18] === 0 && m[19] === 0) continue;
    const r = buf[i] / 255, g = buf[i + 1] / 255, b = buf[i + 2] / 255;
    const nr = r * m[0] + g * m[4] + b * m[8] + a * m[12] + m[16];
    const ng = r * m[1] + g * m[5] + b * m[9] + a * m[13] + m[17];
    const nb = r * m[2] + g * m[6] + b * m[10] + a * m[14] + m[18];
    const na = r * m[3] + g * m[7] + b * m[11] + a * m[15] + m[19];
    buf[i] = clampByte(nr * 255);
    buf[i + 1] = clampByte(ng * 255);
    buf[i + 2] = clampByte(nb * 255);
    buf[i + 3] = clampByte(na * 255);
  }
}

function blendPremulOverDst(
  srcR: number, srcG: number, srcB: number, srcA: number,
  dstR: number, dstG: number, dstB: number, dstA: number,
  blend: number, out: Float32Array,
): void {
  const sPr = srcR * srcA, sPg = srcG * srcA, sPb = srcB * srcA;
  const dPr = dstR * dstA, dPg = dstG * dstA, dPb = dstB * dstA;
  const invS = 1 - srcA;
  let oPr: number, oPg: number, oPb: number, oA: number;
  if (blend === 2) {
    oPr = Math.min(1, sPr + dPr); oPg = Math.min(1, sPg + dPg); oPb = Math.min(1, sPb + dPb);
    oA = Math.min(1, srcA + dstA);
  } else if (blend === 3) {
    oPr = Math.max(0, dPr - sPr); oPg = Math.max(0, dPg - sPg); oPb = Math.max(0, dPb - sPb);
    oA = dstA;
  } else if (blend === 4) {
    oPr = sPr * dPr + dPr * invS; oPg = sPg * dPg + dPg * invS; oPb = sPb * dPb + dPb * invS;
    oA = dstA;
  } else if (blend === 5) {
    oPr = sPr * dstA + dPr * invS; oPg = sPg * dstA + dPg * invS; oPb = sPb * dstA + dPb * invS;
    oA = dstA;
  } else {
    oPr = sPr + dPr * invS; oPg = sPg + dPg * invS; oPb = sPb + dPb * invS;
    oA = srcA + dstA * invS;
  }
  if (oA <= 1e-6) {
    out[0] = 0; out[1] = 0; out[2] = 0; out[3] = 0;
  } else {
    const invA = 1 / oA;
    out[0] = Math.min(1, Math.max(0, oPr * invA));
    out[1] = Math.min(1, Math.max(0, oPg * invA));
    out[2] = Math.min(1, Math.max(0, oPb * invA));
    out[3] = Math.min(1, Math.max(0, oA));
  }
}

const sampleScratch = new Float32Array(4);
const maskSampleScratch = new Float32Array(4);
const blendScratch = new Float32Array(4);

/** GPU atlas and transformed-frame cache. References returned in a frame stay
 * valid until endFrame; old textures are evicted only after that frame. */
export class GLTextures {
  private ids = new WeakMap<object, number>();
  private nextId = 0;
  private nextAtlasPageId = 0;
  private decoded = new WeakMap<object, {
    rawId: number; iw: number; ih: number; width: number; height: number;
    cropped: boolean; cells: Map<number, CachedCell>;
  }>();
  private epoch = 0;
  private bytes = 0;
  private entries = new Map<string, TextureEntry>();
  private bySurface = new WeakMap<GPUSurface, TextureEntry>();
  private surfaceTiles = new WeakMap<GPUSurface, Map<number, number>>();
  private atlasPages: AtlasPage[] = [];
  private atlasSlots = new Map<string, AtlasSlot>();
  private filterIconPixels = new WeakMap<object, { rawId: number; w: number; h: number; yUp: Uint8Array }>();
  // A single cold atlas must also fit the budget on the CPU upload fallback.
  static wholeAtlasPixels = UPLOAD_PIXEL_BUDGET;
  private uploadedPixels = 0;
  private uploads = 0;
  private burstUploads = false;
  private frameStartMs = 0;
  private readonly deferred = new Set<string>();
  /** Planes whose contents did not change skip their sprites, so the atlases a
   * view needs are not all touched in every frame. The limit must hold the
   * atlases of a whole view, or every changed frame re-uploads them. */
  constructor(private gpu: GPUBackend, private limit = 256 * 1024 * 1024) {}

  private get maxAtlasPages(): number {
    return Math.max(1, Math.min(8, Math.floor(this.limit / DYNAMIC_ATLAS_BYTES)));
  }

  private id(value: object): number {
    let id = this.ids.get(value);
    if (id === undefined) { id = ++this.nextId; this.ids.set(value, id); }
    return id;
  }
  surfaceId(surface: GPUSurface): number {
    return this.id(surface);
  }
  beginFrame(burstUploads = false): void {
    this.burstUploads = burstUploads;
    this.epoch++;
    this.uploadedPixels = 0;
    this.uploads = 0;
    this.frameStartMs = performance.now();
  }
  endFrame(): void {
    // Incomplete planes and their dependent relays must be retried even if the
    // next frame has exactly the same view and animation state. Avoid bumping the
    // global structural assetRevision() so warm leaf caches, staticRows, and gpuPlan survive.
    for (const path of this.deferred) invalidateDeferredUpload(path);
    this.deferred.clear();
    if (this.bytes <= this.limit) return;
    for (const [key, entry] of this.entries) {
      if (this.bytes <= this.limit) break;
      if (entry.epoch === this.epoch) break;
      if (entry.atlasPage) {
        this.clearAtlasPageSlots(entry.atlasPage);
        const idx = this.atlasPages.indexOf(entry.atlasPage);
        if (idx >= 0) this.atlasPages.splice(idx, 1);
      } else if (entry.cell === undefined) {
        entry.cells?.clear();
      } else {
        entry.cells?.delete(entry.cell);
      }
      entry.alive = false;
      this.entries.delete(key); this.bySurface.delete(entry.surface);
      this.bytes -= entry.bytes; this.gpu.destroy(entry.surface);
    }
  }
  dispose(): void {
    for (const slot of this.atlasSlots.values()) slot.alive = false;
    this.atlasSlots.clear();
    this.atlasPages = [];
    for (const entry of this.entries.values()) {
      entry.alive = false;
      this.gpu.destroy(entry.surface);
    }
    this.decoded = new WeakMap();
    this.filterIconPixels = new WeakMap();
    this.entries.clear(); this.bySurface = new WeakMap(); this.surfaceTiles = new WeakMap(); this.bytes = 0;
  }
  private touch(entry: TextureEntry) {
    if (entry.epoch === this.epoch) return;
    this.entries.delete(entry.key);
    this.entries.set(entry.key, entry);
    entry.epoch = this.epoch;
  }
  private touchAtlasSlot(slot: AtlasSlot) {
    if (slot.epoch === this.epoch) return;
    this.atlasSlots.delete(slot.key);
    this.atlasSlots.set(slot.key, slot);
    slot.epoch = this.epoch;
    this.touch(slot.page.entry);
  }
  private releaseAtlasSlot(slot: AtlasSlot) {
    slot.alive = false;
    this.atlasSlots.delete(slot.key);
    slot.page.slots.delete(slot);
    if (slot.cell === undefined) slot.cells?.clear();
    else slot.cells?.delete(slot.cell);
    slot.shelf.freeX.push(slot.x);
  }
  private clearAtlasPageSlots(page: AtlasPage) {
    for (const slot of page.slots) {
      slot.alive = false;
      this.atlasSlots.delete(slot.key);
      if (slot.cell === undefined) slot.cells?.clear();
      else slot.cells?.delete(slot.cell);
    }
    page.slots.clear();
    page.shelves.length = 0;
    page.nextY = 0;
  }
  private allocateAtlasSlot(aw: number, ah: number, binary: boolean): { page: AtlasPage; shelf: AtlasShelf; x: number; y: number } | null {
    const cellW = atlasBucket(aw), cellH = atlasBucket(ah);
    // 1. Reuse a free slot or append on an existing matching shelf.
    for (const page of this.atlasPages) {
      if (page.binary !== binary) continue;
      for (const shelf of page.shelves) {
        if (shelf.cellW !== cellW || shelf.cellH !== cellH) continue;
        if (shelf.freeX.length > 0) return { page, shelf, x: shelf.freeX.pop()!, y: shelf.y };
        if (shelf.nextX + cellW <= DYNAMIC_ATLAS_SIZE) {
          const x = shelf.nextX;
          shelf.nextX += cellW;
          return { page, shelf, x, y: shelf.y };
        }
      }
      if (page.nextY + cellH <= DYNAMIC_ATLAS_SIZE) {
        const shelf: AtlasShelf = { y: page.nextY, cellW, cellH, nextX: cellW, freeX: [] };
        page.nextY += cellH;
        page.shelves.push(shelf);
        return { page, shelf, x: 0, y: shelf.y };
      }
    }
    // 2. Allocate a new 2048x2048 page if under dynamic atlas page cap.
    if (this.atlasPages.length < this.maxAtlasPages) {
      const surface = this.gpu.create(DYNAMIC_ATLAS_SIZE, DYNAMIC_ATLAS_SIZE);
      surface.smooth = false;
      surface.binaryAlpha = binary;
      const key = `dynamic-atlas:${++this.nextAtlasPageId}`;
      this.put(key, surface);
      const entry = this.entries.get(key)!;
      const shelf: AtlasShelf = { y: 0, cellW, cellH, nextX: cellW, freeX: [] };
      const page: AtlasPage = {
        key, surface, entry, binary, shelves: [shelf], nextY: cellH, pinnedEpoch: 0, slots: new Set(),
      };
      entry.atlasPage = page;
      this.atlasPages.push(page);
      return { page, shelf, x: 0, y: 0 };
    }
    // 3. Evict the oldest cold LRU slot of matching bucket not used in recent frames.
    for (const slot of this.atlasSlots.values()) {
      if (this.epoch - slot.epoch < ATLAS_SLOT_COLD_FRAMES || slot.page.pinnedEpoch === this.epoch) continue;
      if (slot.page.binary !== binary || slot.shelf.cellW !== cellW || slot.shelf.cellH !== cellH) continue;
      this.releaseAtlasSlot(slot);
      return { page: slot.page, shelf: slot.shelf, x: slot.shelf.freeX.pop()!, y: slot.shelf.y };
    }
    // 4. Recycle an entire cold LRU page of matching binary kind without reallocating GPU memory.
    let oldestPage: AtlasPage | undefined;
    for (const page of this.atlasPages) {
      if (page.binary !== binary || this.epoch - page.entry.epoch < ATLAS_PAGE_COLD_FRAMES || page.pinnedEpoch === this.epoch) continue;
      if (!oldestPage || page.entry.epoch < oldestPage.entry.epoch) oldestPage = page;
    }
    if (oldestPage) {
      this.clearAtlasPageSlots(oldestPage);
      const shelf: AtlasShelf = { y: 0, cellW, cellH, nextX: cellW, freeX: [] };
      oldestPage.shelves.push(shelf);
      oldestPage.nextY = cellH;
      return { page: oldestPage, shelf, x: 0, y: 0 };
    }
    return null;
  }
  pin(surface: GPUSurface, uv?: readonly number[]): boolean {
    const entry = this.bySurface.get(surface);
    if (!entry) return false;
    if (entry.atlasPage) {
      if (uv) {
        const slot = (uv as TaggedUv)[ATLAS_SLOT_SYM];
        if (!slot || !slot.alive || slot.page !== entry.atlasPage) return false;
        this.touchAtlasSlot(slot);
        return true;
      }
      entry.atlasPage.pinnedEpoch = this.epoch;
    }
    this.touch(entry);
    return true;
  }

  getPinToken(surface: GPUSurface, uv?: readonly number[]): TexturePinToken | null {
    if (uv) {
      const slot = (uv as TaggedUv)[ATLAS_SLOT_SYM];
      if (slot) return slot.alive && slot.owner === this ? slot : null;
    }
    const entry = this.bySurface.get(surface);
    if (!entry || !entry.alive || entry.atlasPage) return null;
    return entry;
  }

  touchPinToken(token: TexturePinToken | null | undefined): boolean {
    if (!token) return false;
    const t = token as PinToken;
    if (!t.alive || t.owner !== this) return false;
    if (t.epoch !== this.epoch) {
      if (t.isSlot) this.touchAtlasSlot(t);
      else this.touch(t);
    }
    return true;
  }

  touchPinTokens(tokens: readonly TexturePinToken[]): boolean {
    const curEpoch = this.epoch;
    for (let i = 0; i < tokens.length; i++) {
      const t = tokens[i] as PinToken;
      if (!t.alive || t.owner !== this) return false;
      if (t.epoch !== curEpoch) {
        if (t.isSlot) this.touchAtlasSlot(t);
        else this.touch(t);
      }
    }
    return true;
  }

  private get(key: string): GPUSurface | undefined {
    const entry = this.entries.get(key);
    if (!entry) return undefined;
    this.touch(entry);
    return entry.surface;
  }
  private put(key: string, surface: GPUSurface): void {
    const bytes = surface.width * surface.height * 4;
    const entry: TextureEntry = { isSlot: false, owner: this, key, surface, bytes, epoch: this.epoch, alive: true };
    this.entries.set(key, entry);
    this.bySurface.set(surface, entry);
    this.bytes += bytes;
  }

  /** Rasterize a single-sprite render target once per distinct appearance. */
  slate(region: GLTextureRegion, width: number, height: number, alpha: number, transform?: GPUSprite['transform']): GPUSurface {
    const key = cacheKey(['slate', this.id(region.image), region.uv, width, height, alpha, transform]);
    let surface = this.get(key);
    if (surface) return surface;
    const premultiplied = this.gpu.create(width, height);
    try {
      surface = this.gpu.create(width, height);
      try {
        this.gpu.sprites(premultiplied, [{ ...region, x:0, y:0, width, height, alpha, blend:0, transform }]);
        this.gpu.unpremultiply(surface, premultiplied);
      } catch (error) { this.gpu.destroy(surface); throw error; }
    } finally { this.gpu.destroy(premultiplied); }
    this.put(key, surface);
    return surface;
  }

  /** Extract straight-RGBA Y-up bytes for a rectangular sub-region of a loaded icon. */
  private extractRegionYUp(
    image: HTMLImageElement | HTMLCanvasElement,
    raw: GLRawPixels | null | undefined,
    ax: number, ay: number, aw: number, ah: number,
  ): Uint8Array | null {
    const iw = image instanceof HTMLImageElement ? image.naturalWidth : image.width;
    const ih = image instanceof HTMLImageElement ? image.naturalHeight : image.height;
    if (!Number.isFinite(iw) || !Number.isFinite(ih) || iw <= 0 || ih <= 0
        || ax < 0 || ay < 0 || aw <= 0 || ah <= 0 || ax + aw > iw || ay + ah > ih) return null;
    if (raw && raw.width === iw && raw.height === ih && raw.data.length === iw * ih * 4) {
      const out = new Uint8Array(aw * ah * 4);
      const stride = iw * 4, row = aw * 4;
      for (let y = 0; y < ah; y++) {
        const from = (ay + y) * stride + ax * 4;
        out.set(raw.data.subarray(from, from + row), (ah - y - 1) * row);
      }
      return out;
    }
    const banded = bandPixelsFlipped(image, ax, ay, aw, ah);
    if (banded) return banded.slice();
    const crop = cropCanvas(aw, ah);
    const ctx = crop.getContext('2d', { willReadFrequently: true });
    if (!ctx || typeof ctx.clearRect !== 'function' || typeof ctx.drawImage !== 'function' || typeof ctx.getImageData !== 'function') return null;
    ctx.clearRect(0, 0, aw, ah);
    ctx.drawImage(image, ax, ay, aw, ah, 0, 0, aw, ah);
    const imgData = ctx.getImageData(0, 0, aw, ah);
    if (imgData.data.length !== aw * ah * 4) return null;
    const out = new Uint8Array(aw * ah * 4);
    const row = aw * 4;
    for (let y = 0; y < ah; y++) {
      const from = y * row;
      out.set(imgData.data.subarray(from, from + row), (ah - y - 1) * row);
    }
    return out;
  }

  /** Cached Y-up straight-RGBA pixels of a static filter icon's first physical DMI cell. */
  private filterIconYUp(path: string): { w: number; h: number; yUp: Uint8Array } | null {
    const loaded = icon(path);
    if (!loaded) return null;
    const raw = rawPixels.get(loaded.img);
    const rawId = raw ? this.id(raw) : 0;
    const cached = this.filterIconPixels.get(loaded.img);
    if (cached && cached.rawId === rawId) return cached;
    const w = loaded.meta.w, h = loaded.meta.h;
    const yUp = this.extractRegionYUp(loaded.img, raw, 0, 0, w, h);
    if (!yUp) return null;
    const entry = { rawId, w, h, yUp };
    this.filterIconPixels.set(loaded.img, entry);
    return entry;
  }

  /** CPU-bake a static-icon `displace` / `layer` filter chain straight into the
   * 2048x2048 dynamic shelf atlas, collapsing hundreds of offscreen FBO/RenderPass
   * groups (e.g. TG13 custom-height human clothing overlays) into plain atlas quads. */
  bakedFilterFrame(
    image: HTMLImageElement | HTMLCanvasElement,
    raw: GLRawPixels | null | undefined,
    sx: number, sy: number, width: number, height: number,
    pad: number,
    baseColorMatrices: readonly (readonly number[])[],
    filters: readonly CpuBakedFilter[],
    cacheSuffix: string,
  ): GLTextureRegion | null {
    const outW = width + pad * 2, outH = height + pad * 2;
    if (outW <= 0 || outH <= 0 || outW > DYNAMIC_ATLAS_MAX_FRAME || outH > DYNAMIC_ATLAS_MAX_FRAME) return null;
    if (this.limit < DYNAMIC_ATLAS_BYTES || typeof this.gpu.upload !== 'function') return null;
    const rawId = raw ? this.id(raw) : 0;
    const key = `baked:${this.id(image)}:${rawId}:${sx},${sy},${width}x${height}:${pad}:${cacheSuffix}`;
    const existingSlot = this.atlasSlots.get(key);
    if (existingSlot && existingSlot.alive) {
      this.touchAtlasSlot(existingSlot);
      return existingSlot.region;
    }
    const existingSurf = this.get(key);
    if (existingSurf) return { image: existingSurf, uv: [0, 0, 1, 1] };

    // Resolve all filter icons before doing any pixel work.
    const iconData: { w: number; h: number; yUp: Uint8Array }[] = [];
    for (let i = 0; i < filters.length; i++) {
      const fIcon = this.filterIconYUp(filters[i].icon);
      if (!fIcon) return null;
      iconData.push(fIcon);
    }
    const srcCell = this.extractRegionYUp(image, raw, sx, sy, width, height);
    if (!srcCell) return null;

    // Place source sprite centered in padded outW x outH Y-up buffer.
    let cur = new Uint8Array(outW * outH * 4);
    const rowBytes = width * 4;
    for (let y = 0; y < height; y++) {
      const dstOff = ((pad + y) * outW + pad) * 4;
      cur.set(srcCell.subarray(y * rowBytes, y * rowBytes + rowBytes), dstOff);
    }
    for (let ci = 0; ci < baseColorMatrices.length; ci++) {
      applyColorMatrixStraight(cur, baseColorMatrices[ci]);
    }

    // Apply each static-icon displace/layer filter sequentially in exact Y-up texel space.
    let next = new Uint8Array(outW * outH * 4);
    for (let fi = 0; fi < filters.length; fi++) {
      const f = filters[fi];
      const fIcon = iconData[fi];
      if (f.type === 'displace') {
        const mw = fIcon.w, mh = fIcon.h, mask = fIcon.yUp;
        const mbX = (outW - mw) * 0.5 + f.x;
        const mbY = (outH - mh) * 0.5 + f.y;
        const sizeScale = (255 / 128) * f.size;
        const overlayOrig = (f.flags & 1) !== 0;
        next.fill(0);
        for (let oy = 0; oy < outH; oy++) {
          const fragY = oy + 0.5;
          const localY = fragY - mbY;
          const inY = localY > 0 && localY <= mh;
          for (let ox = 0; ox < outW; ox++) {
            const fragX = ox + 0.5;
            const localX = fragX - mbX;
            let pullX = 0, pullY = 0;
            if (inY && localX >= 0 && localX < mw) {
              sampleBilinearYUp(mask, mw, mh, localX - 0.5, localY - 0.5, maskSampleScratch);
              const sc = sizeScale * maskSampleScratch[3];
              pullX = (maskSampleScratch[0] - 128 / 255) * sc;
              pullY = -(maskSampleScratch[1] - 128 / 255) * sc;
            }
            const sx2 = fragX + pullX, sy2 = fragY + pullY;
            let dr = 0, dg = 0, db = 0, da = 0;
            if (sx2 >= 0 && sy2 >= 0 && sx2 <= outW && sy2 <= outH) {
              sampleBilinearYUp(cur, outW, outH, sx2 - 0.5, sy2 - 0.5, sampleScratch);
              dr = sampleScratch[0]; dg = sampleScratch[1]; db = sampleScratch[2]; da = sampleScratch[3];
            }
            const dstOff = (oy * outW + ox) * 4;
            if (overlayOrig) {
              const or = cur[dstOff] / 255, og = cur[dstOff + 1] / 255, ob = cur[dstOff + 2] / 255, oa = cur[dstOff + 3] / 255;
              const a = da + oa * (1 - da);
              if (a > 1e-6) {
                const invA = 1 / a;
                next[dstOff] = clampByte((dr * da + or * oa * (1 - da)) * invA * 255);
                next[dstOff + 1] = clampByte((dg * da + og * oa * (1 - da)) * invA * 255);
                next[dstOff + 2] = clampByte((db * da + ob * oa * (1 - da)) * invA * 255);
                next[dstOff + 3] = clampByte(a * 255);
              }
            } else if (da > 0) {
              next[dstOff] = clampByte(dr * 255);
              next[dstOff + 1] = clampByte(dg * 255);
              next[dstOff + 2] = clampByte(db * 255);
              next[dstOff + 3] = clampByte(da * 255);
            }
          }
        }
      } else {
        // Static-icon `layer` filter (matches GLPlaneGraph.applyFilters layer + GLCompositor blend modes 0..5).
        let layerBuf = fIcon.yUp;
        if (f.matrix) {
          layerBuf = layerBuf.slice();
          applyColorMatrixStraight(layerBuf, f.matrix);
        }
        const lw = fIcon.w, lh = fIcon.h;
        const lx0 = (outW - lw) * 0.5 + f.x;
        const ly0 = (outH - lh) * 0.5 + f.y;
        next.fill(0);
        for (let oy = 0; oy < outH; oy++) {
          const ly = oy + 0.5 - ly0;
          const inY = ly >= 0 && ly < lh;
          for (let ox = 0; ox < outW; ox++) {
            const dstOff = (oy * outW + ox) * 4;
            const br = cur[dstOff] / 255, bg = cur[dstOff + 1] / 255, bb = cur[dstOff + 2] / 255, ba = cur[dstOff + 3] / 255;
            const lx = ox + 0.5 - lx0;
            let lr = 0, lg = 0, lb = 0, la = 0;
            if (inY && lx >= 0 && lx < lw) {
              const ilx = Math.min(lw - 1, Math.max(0, Math.floor(lx)));
              const ily = Math.min(lh - 1, Math.max(0, Math.floor(ly)));
              const lOff = (ily * lw + ilx) * 4;
              lr = layerBuf[lOff] / 255; lg = layerBuf[lOff + 1] / 255; lb = layerBuf[lOff + 2] / 255; la = layerBuf[lOff + 3] / 255;
            }
            if (f.underlay) {
              blendPremulOverDst(br, bg, bb, ba, lr, lg, lb, la, f.blend, blendScratch);
            } else {
              blendPremulOverDst(lr, lg, lb, la, br, bg, bb, ba, f.blend, blendScratch);
            }
            if (blendScratch[3] > 0) {
              next[dstOff] = clampByte(blendScratch[0] * 255);
              next[dstOff + 1] = clampByte(blendScratch[1] * 255);
              next[dstOff + 2] = clampByte(blendScratch[2] * 255);
              next[dstOff + 3] = clampByte(blendScratch[3] * 255);
            }
          }
        }
      }
      const tmp = cur; cur = next; next = tmp;
    }

    const isBinary = binaryAlpha(cur);
    const packed = this.allocateAtlasSlot(outW, outH, isBinary);
    if (packed) {
      const { page, shelf, x, y } = packed;
      try {
        this.gpu.upload(page.surface, cur, [x, y, outW, outH]);
      } catch (error) {
        shelf.freeX.push(x);
        throw error;
      }
      const slotUv: GLTextureRegion['uv'] = [
        x / DYNAMIC_ATLAS_SIZE,
        y / DYNAMIC_ATLAS_SIZE,
        (x + outW) / DYNAMIC_ATLAS_SIZE,
        (y + outH) / DYNAMIC_ATLAS_SIZE,
      ];
      const slot: AtlasSlot = {
        isSlot: true, owner: this,
        key, page, shelf, x, y, epoch: this.epoch, alive: true,
        region: { image: page.surface, uv: slotUv },
      };
      this.atlasSlots.set(key, slot);
      Object.defineProperty(slotUv, ATLAS_SLOT_SYM, { value: slot, enumerable: false });
      page.slots.add(slot);
      this.touch(page.entry);
      return slot.region;
    }
    const surface = this.gpu.create(outW, outH);
    try {
      this.gpu.upload(surface, cur);
      surface.binaryAlpha = isBinary;
    } catch (error) {
      this.gpu.destroy(surface);
      throw error;
    }
    this.put(key, surface);
    return { image: surface, uv: [0, 0, 1, 1] };
  }

  /** Filter icons use the first physical DMI cell, like the Canvas icon mask.
   * frame() pins the atlas (or large-atlas crop) and keys straight RGBA
   * replacements separately from the initial browser decode. */
  filterIcon(path: string): GLTextureRegion | null {
    const loaded = icon(path);
    if (!loaded) return null;
    return this.frame(loaded.img, rawPixels.get(loaded.img), 0, 0, loaded.meta.w, loaded.meta.h, [], path);
  }

  /** Cache each supersampled raster by canvas identity. */
  maptext(canvas: HTMLCanvasElement, pixelated = false): GLTextureRegion {
    const w = Math.max(1, canvas.width), h = Math.max(1, canvas.height);
    const key = `canvas:${this.id(canvas)}:${w}x${h}`;
    let surface = this.get(key);
    if (!surface) {
      surface = this.gpu.create(w, h);
      try { this.gpu.uploadImage(surface, canvas, true); }
      catch (error) { this.gpu.destroy(surface); throw error; }
      surface.smooth = !pixelated;
      this.put(key, surface);
    }
    return { image: surface, uv: [0, 0, 1, 1] };
  }

  /** Reuse a page across view changes, writing only newly captured tile slots. */
  surfaceTile(page: object, slot: number, tilesPerSide: number, tile: SurfacePixels): GLTextureRegion {
    const edge = tile.image.width, size = edge * tilesPerSide;
    const key = `surface-memory:${this.id(page)}`;
    let surface = this.get(key);
    if (!surface) {
      surface = this.gpu.create(size, size);
      surface.smooth = false;
      this.put(key, surface);
    }
    let slots = this.surfaceTiles.get(surface);
    if (!slots) this.surfaceTiles.set(surface, slots = new Map());
    const x = slot % tilesPerSide * edge, y = Math.floor(slot / tilesPerSide) * edge;
    const tileId = this.id(tile.image);
    if (slots.get(slot) !== tileId) {
      if (this.gpu.kind === 'webgpu') {
        tile.pixels ??= trySurfaceUploadPixels(tile.image);
        if (tile.pixels) {
          this.gpu.upload(surface, tile.pixels, [x, y, edge, edge]);
          // Frozen tiles are fully opaque, so the prepared RGBA is premultiplied too.
          surface.premultiplied = true;
        }
      } else this.gpu.uploadImage(surface, tile.image, true, [x, y]);
      slots.set(slot, tileId);
    }
    return { image: surface, uv: [x / size, y / size, (x + edge) / size, (y + edge) / size] };
  }

  /** Cache colors applied to a completed render target (or atlas sub-region), after its alpha and transform. */
  tintRegion(region: GLTextureRegion, width: number, height: number, matrices: readonly (readonly number[])[]): GPUSurface {
    if (!matrices.length) return region.image;
    const isFull = region.uv[0] === 0 && region.uv[1] === 0 && region.uv[2] === 1 && region.uv[3] === 1
      && region.image.width === width && region.image.height === height;
    const key = isFull
      ? cacheKey(['target-colors', this.id(region.image), matrices])
      : cacheKey(['target-colors', this.id(region.image), region.uv, width, height, matrices]);
    let surface = this.get(key);
    if (surface) return surface;
    let input = region.image;
    let bounds: [number, number, number, number] = isFull ? [0, 0, 1, 1] : region.uv;
    try {
      for (let i = 0; i < matrices.length; i++) {
        const output = this.gpu.create(width, height);
        try {
          if (i + 1 < matrices.length && this.gpu.colorPair) {
            this.gpu.colorPair(
              output,
              input,
              { values: matrices[i], space: 0, preserveTransparent: true },
              { values: matrices[i + 1], space: 0, preserveTransparent: i + 1 < matrices.length - 1 },
              bounds,
            );
            i++;
          } else {
            this.gpu.color(output, input, matrices[i], bounds, i < matrices.length - 1);
          }
        } catch (error) { this.gpu.destroy(output); throw error; }
        if (input !== region.image) this.gpu.destroy(input);
        input = output;
        bounds = [0, 0, 1, 1];
      }
    } catch (error) { if (input !== region.image) this.gpu.destroy(input); throw error; }
    surface = input; this.put(key, surface); return surface;
  }

  /** Cache colors applied to a completed render target, after its alpha and transform. */
  tintSurface(source: GPUSurface, matrices: readonly (readonly number[])[]): GPUSurface {
    if (!matrices.length) return source;
    return this.tintRegion({ image: source, uv: [0, 0, 1, 1] }, source.width, source.height, matrices);
  }

  frame(image: HTMLImageElement | HTMLCanvasElement, raw: GLRawPixels | null | undefined,
        sx: number, sy: number, width: number, height: number, colors: readonly Color[], path: string): GLTextureRegion | null {
    const iw = image instanceof HTMLImageElement ? image.naturalWidth : image.width;
    const ih = image instanceof HTMLImageElement ? image.naturalHeight : image.height;
    if (raw && (raw.width !== iw || raw.height !== ih || raw.data.length !== iw * ih * 4)) throw new Error('Invalid raw atlas');
    if (sx < 0 || sy < 0 || width <= 0 || height <= 0 || sx + width > iw || sy + height > ih) throw new Error('Invalid atlas frame');
    // Large atlases (tg has DMIs up to 6144x6144) are uploaded one frame at a
    // time: a view uses few of their frames, and whole uploads would crowd
    // every other atlas out of the cache.
    const region = iw * ih > GLTextures.wholeAtlasPixels;
    let decoded = this.decoded.get(image);
    // A DMI normally has one cell size. Only aligned integer cells use the
    // numeric index so arbitrary frame rectangles keep their complete key.
    const aligned = !colors.length && Number.isInteger(width) && Number.isInteger(height)
      && sx % width === 0 && sy % height === 0;
    const cell = sy * iw + sx;
    const rawId = raw ? this.id(raw) : 0;
    if (aligned) {
      if (!decoded || decoded.rawId !== rawId || decoded.iw !== iw || decoded.ih !== ih ||
          decoded.width !== width || decoded.height !== height || decoded.cropped !== region) {
        decoded?.cells.clear();
        decoded = { rawId, iw, ih, width, height, cropped: region, cells: new Map() };
        this.decoded.set(image, decoded);
      }
      const hit = decoded.cells.get(cell);
      if (hit && (!hit.slot || hit.slot.alive) && (!hit.owner || hit.owner.alive)) {
        if (hit.slot) this.touchAtlasSlot(hit.slot);
        else if (hit.owner) this.touch(hit.owner);
        return hit.region;
      }
    }
    let uv: GLTextureRegion['uv'] = region ? [0, 0, 1, 1]
      : [sx / iw, 1 - (sy + height) / ih, (sx + width) / iw, 1 - sy / ih];
    const key = `${this.id(image)}:${rawId}:${iw}x${ih}` + (region ? `:${sx},${sy},${width},${height}` : '');
    const [ax, ay, aw, ah] = region ? [sx, sy, width, height] : [0, 0, iw, ih];
    const maxAtlasEdge = region ? DYNAMIC_ATLAS_MAX_FRAME : DYNAMIC_ATLAS_MAX_WHOLE;
    const useDynamicAtlas = aw <= maxAtlasEdge && ah <= maxAtlasEdge
      && (region || aw * ah <= DYNAMIC_ATLAS_MAX_WHOLE_PIXELS)
      && this.limit >= DYNAMIC_ATLAS_BYTES;
    const slotCellUv = (slot: AtlasSlot): GLTextureRegion['uv'] => {
      if (region || (sx === 0 && sy === 0 && width === iw && height === ih)) return slot.region.uv;
      const subUv: GLTextureRegion['uv'] = [
        (slot.x + sx) / DYNAMIC_ATLAS_SIZE,
        (slot.y + ih - sy - height) / DYNAMIC_ATLAS_SIZE,
        (slot.x + sx + width) / DYNAMIC_ATLAS_SIZE,
        (slot.y + ih - sy) / DYNAMIC_ATLAS_SIZE,
      ];
      Object.defineProperty(subUv, ATLAS_SLOT_SYM, { value: slot, enumerable: false });
      return subUv;
    };
    let atlasSlot: AtlasSlot | undefined;
    let atlas: GPUSurface | undefined;
    if (useDynamicAtlas) {
      atlasSlot = this.atlasSlots.get(key);
      if (atlasSlot) {
        this.touchAtlasSlot(atlasSlot);
        atlas = atlasSlot.page.surface;
        uv = slotCellUv(atlasSlot);
      }
    }
    if (!atlas) atlas = this.get(key);
    if (!atlas) {
      const pixels = aw * ah;
      const elapsedMs = this.uploads > 0 ? performance.now() - this.frameStartMs : 0;
      const exceeded = this.burstUploads
        ? this.uploads > 0 && (this.uploadedPixels + pixels > BURST_PIXEL_BUDGET || elapsedMs >= BURST_TIME_BUDGET_MS)
        : this.uploads > 0 && (this.uploadedPixels + pixels > UPLOAD_PIXEL_BUDGET || this.uploads >= 32 || elapsedMs >= UPLOAD_TIME_BUDGET_MS);
      if (exceeded) {
        this.deferred.add(path);
        return null;
      }
      this.uploads++;
      this.uploadedPixels += pixels;
      let flipped: Uint8Array | undefined;
      let crop: HTMLCanvasElement | undefined;
      let useDirectRegionUpload = false;
      let isBinary = false;
      if (raw) {
        flipped = getFlipScratch(aw * ah * 4);
        const stride = iw * 4, row = aw * 4;
        for (let y = 0; y < ah; y++) {
          const from = (ay + y) * stride + ax * 4;
          flipped.set(raw.data.subarray(from, from + row), (ah - y - 1) * row);
        }
        isBinary = binaryAlpha(flipped);
      } else if (region || useDynamicAtlas) {
        flipped = bandPixelsFlipped(image, ax, ay, aw, ah);
        if (flipped) {
          isBinary = binaryAlpha(flipped);
        } else if (region) {
          if (this.gpu.uploadImageRegion) {
            // WebGPU copies [ax, ay, aw, ah] directly on the GPU via copyExternalImageToTexture
            // with flipY: true, bypassing slow 2D canvas getImageData readback and CPU row-flip.
            useDirectRegionUpload = true;
          } else {
            crop = cropCanvas(aw, ah);
            // A GPU-backed temporary would synchronously drain the render queue.
            const cropCtx = crop.getContext('2d', { willReadFrequently: true })!;
            cropCtx.drawImage(image, ax, ay, aw, ah, 0, 0, aw, ah);
            // Upload cropped small frames as flipped CPU RGBA bytes rather than passing
            // HTMLCanvasElement to texSubImage2D on a busy 2048x2048 dynamic atlas, which
            // triggers 10-27ms ANGLE/Mesa cross-context sync stalls on Intel iGPUs.
            const imgData = typeof cropCtx.getImageData === 'function' ? cropCtx.getImageData(0, 0, aw, ah) : null;
            if (imgData && imgData.data.length === aw * ah * 4) {
              flipped = getFlipScratch(aw * ah * 4);
              const row = aw * 4;
              for (let y = 0; y < ah; y++) {
                const from = y * row;
                flipped.set(imgData.data.subarray(from, from + row), (ah - y - 1) * row);
              }
              isBinary = binaryAlpha(flipped);
              crop = undefined;
            }
          }
        }
      }
      const packed = useDynamicAtlas ? this.allocateAtlasSlot(aw, ah, isBinary) : null;
      if (packed) {
        const { page, shelf, x, y } = packed;
        try {
          if (flipped) this.gpu.upload(page.surface, flipped, [x, y, aw, ah]);
          else if (useDirectRegionUpload) this.gpu.uploadImageRegion!(page.surface, image, [ax, ay, aw, ah], false, [x, y]);
          else this.gpu.uploadImage(page.surface, crop ?? image, false, [x, y]);
        } catch (error) {
          shelf.freeX.push(x);
          throw error;
        }
        const slotUv: GLTextureRegion['uv'] = [
          x / DYNAMIC_ATLAS_SIZE,
          y / DYNAMIC_ATLAS_SIZE,
          (x + aw) / DYNAMIC_ATLAS_SIZE,
          (y + ah) / DYNAMIC_ATLAS_SIZE,
        ];
        atlas = page.surface;
        atlasSlot = {
          isSlot: true, owner: this,
          key, page, shelf, x, y, epoch: this.epoch, alive: true,
          region: { image: page.surface, uv: slotUv },
        };
        this.atlasSlots.set(key, atlasSlot);
        Object.defineProperty(slotUv, ATLAS_SLOT_SYM, { value: atlasSlot, enumerable: false });
        page.slots.add(atlasSlot);
        this.touch(page.entry);
        uv = slotCellUv(atlasSlot);
      } else {
        atlas = this.gpu.create(aw, ah);
        try {
          if (flipped) {
            this.gpu.upload(atlas, flipped);
            atlas.binaryAlpha = isBinary;
          } else if (useDirectRegionUpload) {
            this.gpu.uploadImageRegion!(atlas, image, [ax, ay, aw, ah], false);
          } else if (crop) {
            this.gpu.uploadImage(atlas, crop);
          } else {
            this.gpu.uploadImage(atlas, image);
          }
        } catch (error) { this.gpu.destroy(atlas); throw error; }
        this.put(key, atlas);
      }
    }
    if (!colors.length) {
      const result = atlasSlot && uv === atlasSlot.region.uv ? atlasSlot.region : { image: atlas, uv };
      if (aligned && decoded) {
        if (atlasSlot) {
          atlasSlot.cells = decoded.cells;
          atlasSlot.cell = region ? cell : undefined;
          decoded.cells.set(cell, { slot: atlasSlot, region: result });
        } else {
          const owner = this.entries.get(key)!;
          owner.cells = decoded.cells;
          owner.cell = region ? cell : undefined;
          decoded.cells.set(cell, { owner, region: result });
        }
      }
      return result;
    }
    const matrices: number[][] = [];
    for (let i = 0; i < colors.length; i++) {
      const m = colorMatrix(colors[i]);
      if (m) matrices.push(m);
    }
    if (!matrices.length) return { image: atlas, uv };
    const frameKey = cacheKey([key, sx, sy, width, height, matrices]);
    let frame = this.get(frameKey);
    if (!frame) {
      let input = atlas;
      try {
        for (let i = 0; i < matrices.length; i++) {
          const output = this.gpu.create(width, height);
          try { this.gpu.color(output, input, matrices[i], i === 0 ? uv : [0, 0, 1, 1], i < matrices.length - 1); }
          catch (error) { this.gpu.destroy(output); throw error; }
          if (input !== atlas) this.gpu.destroy(input);
          input = output;
        }
      } catch (error) { if (input !== atlas) this.gpu.destroy(input); throw error; }
      frame = input; this.put(frameKey, frame);
    }
    return { image: frame, uv: [0, 0, 1, 1] };
  }
}
