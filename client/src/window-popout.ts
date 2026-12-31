// Detachable pop-out OS window manager shared by both Web (`main.ts`) and
// Native Desktop Client (`native-shell.ts`) shells via `InGameShellController`.

export const POPOUT_HEADER_HEIGHT = 34;
const DEFAULT_POPOUT_WIDTH = 640;
const DEFAULT_POPOUT_HEIGHT = 520;
const MIN_POPOUT_WIDTH = 340;
const MAX_POPOUT_WIDTH = 1600;
const MIN_POPOUT_HEIGHT = 240;
const MAX_POPOUT_HEIGHT = 1100;
const MIN_STANDALONE_WIDTH = 240;
const MAX_STANDALONE_WIDTH = 2400;
const MIN_STANDALONE_HEIGHT = 160;
const MAX_STANDALONE_HEIGHT = 1600;
const MAX_REPLAY_ASSETS = 64;
const MAX_REPLAY_OUTPUTS = 64;
export const MAX_NATIVE_POPOUT_POOL = 2;
export const MAX_HIDDEN_KEPT_POPOUTS = 2;
const NATIVE_DRAG_THRESHOLD_PX = 4;

const NON_POPOUT_WINDOW_IDS = new Set([
  'tgui_say',
  'tooltip',
  'asset_cache_browser',
  'escape_menu',
  'title_browser',
  'nova_title_browser',
  'commandbar_spy',
]);

export type NativePopoutResizeDir = 'n' | 's' | 'e' | 'w' | 'ne' | 'nw' | 'se' | 'sw';

export type NativePopoutActionKind =
  | 'popout_window_show'
  | 'popout_window_hide'
  | 'popout_window_bounds'
  | 'popout_window_title'
  | 'popout_window_focus'
  | 'popout_window_drag'
  | 'popout_window_resize'
  | 'popout_window_close'
  | 'popout_window_close_all';

export interface NativePopoutBridge {
  token: string;
  sendAction(action: NativePopoutActionKind, payload: Record<string, unknown>): void;
}

export interface PopOutCandidate {
  id: string;
  docked?: 'stat' | 'chat';
  overlay?: unknown;
  utility?: boolean;
  disabled?: boolean;
  hasHtml?: boolean;
}

/**
 * Floating `browse()` and `selfManaged` TGUI windows can be popped out into
 * standalone OS windows for multi-monitor play. Docked side-panel iframes,
 * fullscreen overlays, hidden utilities, passive tooltips, empty map-only
 * submap popups, and the compact `tgui_say` bar stay in-page.
 */
export function canPopOutWindow(win: PopOutCandidate): boolean {
  if (!win || !win.id) return false;
  if (win.docked || win.overlay || win.utility || win.disabled) return false;
  if (win.hasHtml === false) return false;
  const id = win.id.toLowerCase();
  const leaf = id.includes('.') ? id.slice(id.lastIndexOf('.') + 1) : id;
  if (NON_POPOUT_WINDOW_IDS.has(leaf)) return false;
  return true;
}

export function isWindowsPopoutHost(hostWin: Window): boolean {
  const plat = hostWin.document?.body?.dataset?.windowPlatform?.toLowerCase();
  if (plat) return plat === 'windows';
  return /\bWindows\b/i.test(hostWin.navigator?.userAgent ?? '');
}

export function shouldOmitAutoPopOutCoords(hostWin: Window): boolean {
  if (isWindowsPopoutHost(hostWin)) return true;
  return hostWin.screenX === 0 && hostWin.screenY === 0;
}

export interface ReplayOutputItem {
  func: string;
  text: string;
  single?: true;
}

type NonAssetKind = 'open' | 'update-static' | 'update-data' | 'update-config' | 'data' | 'other';

const STATIC_DATA_KEY_RE = /(?:[{,]|%7b|%2c)(?:\s|%20|\+)*(?:"|%22)static_data(?:"|%22)(?:\s|%20|\+)*(?::|%3a)(?:\s|%20|\+)*(?:\{|%7b|\[|%5b)/i;
const DATA_KEY_RE = /(?:[{,]|%7b|%2c)(?:\s|%20|\+)*(?:"|%22)data(?:"|%22)(?:\s|%20|\+)*(?::|%3a)(?:\s|%20|\+)*(?:\{|%7b|\[|%5b)/i;

function classifyTguiUpdate(item: ReplayOutputItem): { hasStaticData: boolean; hasData: boolean } {
  const text = String(item.text);
  const ampIdx = item.single ? -1 : text.indexOf('&');
  const raw = ampIdx >= 0 ? text.slice(0, ampIdx) : text;
  return {
    hasStaticData: STATIC_DATA_KEY_RE.test(raw),
    hasData: DATA_KEY_RE.test(raw),
  };
}

const FAST_TYPE_RE = /^\s*\{\s*"type"\s*:\s*"([^"\\]+)"/;

function trimIncompletePercentEscape(s: string): string {
  let end = s.length;
  if (end >= 1 && s[end - 1] === '%') end -= 1;
  else if (end >= 2 && s[end - 2] === '%') end -= 2;
  // Trim up to 4 trailing non-ASCII percent-encoded bytes (one UTF-8 codepoint)
  // so slicing a large URL-encoded payload never splits a multi-byte sequence.
  for (let steps = 0; steps < 4 && end >= 3 && s[end - 3] === '%'; steps++) {
    const hi = s.charCodeAt(end - 2);
    if ((hi >= 56 && hi <= 57) || (hi >= 65 && hi <= 70) || (hi >= 97 && hi <= 102)) {
      end -= 3;
    } else {
      break;
    }
  }
  return end === s.length ? s : s.slice(0, end);
}

function decodeFirstOutputArg(item: ReplayOutputItem): string {
  const text = String(item.text);
  const ampIdx = item.single ? -1 : text.indexOf('&');
  const raw = ampIdx >= 0 ? text.slice(0, ampIdx) : text;
  try {
    return decodeURIComponent(item.single ? raw : raw.replace(/\+/g, ' '));
  } catch {
    return raw;
  }
}

function parseTguiPacketType(item: ReplayOutputItem): string | null {
  const text = String(item.text);
  const ampIdx = item.single ? -1 : text.indexOf('&');
  const rawLen = ampIdx >= 0 ? ampIdx : text.length;
  const sliceLen = Math.min(rawLen, 384);
  const rawPrefix = sliceLen < rawLen ? trimIncompletePercentEscape(text.slice(0, sliceLen)) : text.slice(0, rawLen);
  let prefixDecoded = '';
  try {
    prefixDecoded = decodeURIComponent(item.single ? rawPrefix : rawPrefix.replace(/\+/g, ' '));
  } catch {
    prefixDecoded = '';
  }
  if (prefixDecoded) {
    const trimmedPrefix = prefixDecoded.trimStart();
    if (trimmedPrefix.length > 0 && !trimmedPrefix.startsWith('{')) return null;
    const fast = FAST_TYPE_RE.exec(trimmedPrefix);
    if (fast) return fast[1];
  }
  const decoded = decodeFirstOutputArg(item).trim();
  if (!decoded.startsWith('{')) return null;
  try {
    const parsed = JSON.parse(decoded) as { type?: unknown };
    return typeof parsed?.type === 'string' ? parsed.type : null;
  } catch {
    return null;
  }
}

/**
 * Bounded per-window output replay buffer so popping out or docking back a live
 * TGUI / `browse()` window replays assets and latest state with zero state loss
 * and bounded memory.
 */
export class WindowOutputReplayBuffer {
  private assets: ReplayOutputItem[] = [];
  private assetKeys = new Set<string>();
  private nonAssets: { kind: NonAssetKind; item: ReplayOutputItem }[] = [];
  private sawTgui = false;

  constructor(
    private readonly maxAssets = MAX_REPLAY_ASSETS,
    private readonly maxOutputs = MAX_REPLAY_OUTPUTS,
  ) {}

  get isTgui(): boolean {
    return this.sawTgui;
  }

  get size(): number {
    return this.assets.length + this.nonAssets.length;
  }

  record(item: ReplayOutputItem): void {
    const type = parseTguiPacketType(item);
    if (type !== null) {
      this.sawTgui = true;
      const lower = type.toLowerCase();
      if (lower === 'ping' || lower === 'pingreply' || lower === 'ping/soft' || lower === 'ping/reply') {
        return;
      }
      if (lower === 'assets' || lower.startsWith('asset/') || lower.startsWith('assets/')) {
        const key = `${item.func}\0${item.text}`;
        if (!this.assetKeys.has(key)) {
          if (this.assets.length >= this.maxAssets) {
            const dropped = this.assets.shift();
            if (dropped) this.assetKeys.delete(`${dropped.func}\0${dropped.text}`);
          }
          this.assetKeys.add(key);
          this.assets.push(item);
        }
        return;
      }
      if (lower === 'close' || lower === 'suspend') {
        this.nonAssets.length = 0;
        return;
      }
      if (lower === 'update') {
        const { hasStaticData, hasData } = classifyTguiUpdate(item);
        if (hasStaticData) {
          // A full TGUI `update` carries `static_data` (and its i18n overlay), superseding any prior
          // static snapshot and config; if it also carries `data`, it supersedes prior partial updates too.
          this.nonAssets = this.nonAssets.filter((e) =>
            e.kind !== 'update-static' &&
            e.kind !== 'update-config' &&
            (!hasData || (e.kind !== 'update-data' && e.kind !== 'data')));
          this.pushNonAsset('update-static', item);
        } else if (hasData) {
          // Periodic 1 Hz `send_update()` omits `static_data` and static `i18n` translations; keep any
          // earlier `update-static` intact ahead of it so popout/dock-back replays never lose `static_data`.
          this.nonAssets = this.nonAssets.filter(
            (e) => e.kind !== 'update-data' && e.kind !== 'update-config' && e.kind !== 'data',
          );
          this.pushNonAsset('update-data', item);
        } else {
          // Status/config-only `update` (e.g. `UI_DISABLED` status change without data/static_data).
          this.nonAssets = this.nonAssets.filter((e) => e.kind !== 'update-config');
          this.pushNonAsset('update-config', item);
        }
        return;
      }
      if (lower === 'data') {
        // Incremental/full `data` supersedes prior `data` while preserving the earlier `update` config.
        this.nonAssets = this.nonAssets.filter((e) => e.kind !== 'data');
        this.pushNonAsset('data', item);
        return;
      }
      if (lower === 'open') {
        this.nonAssets = this.nonAssets.filter((e) => e.kind !== 'open');
        this.pushNonAsset('open', item);
        return;
      }
    }
    this.pushNonAsset('other', item);
  }

  private pushNonAsset(kind: NonAssetKind, item: ReplayOutputItem): void {
    if (this.nonAssets.length >= this.maxOutputs) {
      const evictIdx = this.nonAssets.findIndex((e) => e.kind === 'other');
      if (evictIdx >= 0) this.nonAssets.splice(evictIdx, 1);
      else this.nonAssets.shift();
    }
    this.nonAssets.push({ kind, item });
  }

  snapshot(): ReplayOutputItem[] {
    return [...this.assets, ...this.nonAssets.map((e) => e.item)];
  }

  clear(): void {
    this.assets.length = 0;
    this.assetKeys.clear();
    this.nonAssets.length = 0;
    this.sawTgui = false;
  }
}

export interface PopOutGeometry {
  width: number;
  height: number;
  left?: number;
  top?: number;
}

const clamp = (n: number, min: number, max: number) => Math.min(max, Math.max(min, n));

export function computePopOutGeometry(
  hostWin: Window,
  preferred?: { width?: number; height?: number },
  headerHeight = POPOUT_HEADER_HEIGHT,
): PopOutGeometry {
  const rawW = Number.isFinite(preferred?.width) && (preferred!.width as number) > 0
    ? (preferred!.width as number)
    : DEFAULT_POPOUT_WIDTH;
  const rawH = Number.isFinite(preferred?.height) && (preferred!.height as number) > 0
    ? (preferred!.height as number)
    : DEFAULT_POPOUT_HEIGHT;
  const width = Math.round(clamp(rawW, MIN_POPOUT_WIDTH, MAX_POPOUT_WIDTH));
  const height = Math.round(clamp(rawH, MIN_POPOUT_HEIGHT, MAX_POPOUT_HEIGHT) + Math.max(0, headerHeight));

  const hostX = typeof hostWin.screenX === 'number' && Number.isFinite(hostWin.screenX) ? hostWin.screenX : NaN;
  const hostY = typeof hostWin.screenY === 'number' && Number.isFinite(hostWin.screenY) ? hostWin.screenY : NaN;
  const hostW = typeof hostWin.outerWidth === 'number' && hostWin.outerWidth > 0
    ? hostWin.outerWidth : (hostWin.innerWidth || 1280);
  const hostH = typeof hostWin.outerHeight === 'number' && hostWin.outerHeight > 0
    ? hostWin.outerHeight : (hostWin.innerHeight || 720);

  if (Number.isFinite(hostX) && Number.isFinite(hostY)) {
    // Open cleanly offset toward the right side of the main window so it stays
    // off the map center and is effortless to drag onto a second monitor.
    const left = Math.round(hostX + Math.max(40, Math.min(hostW - width - 24, Math.round(hostW * 0.52))));
    const top = Math.round(hostY + Math.max(32, Math.round((hostH - height) * 0.42)));
    return { width, height, left, top };
  }
  return { width, height };
}

export function computeStandalonePopOutGeometry(
  hostWin: Window,
  preferred?: { width?: number; height?: number; x?: number; y?: number },
  headerHeight = 0,
  cascadeIndex = 0,
): PopOutGeometry {
  const rawW = Number.isFinite(preferred?.width) && (preferred!.width as number) > 0
    ? (preferred!.width as number)
    : DEFAULT_POPOUT_WIDTH;
  const rawH = Number.isFinite(preferred?.height) && (preferred!.height as number) > 0
    ? (preferred!.height as number)
    : DEFAULT_POPOUT_HEIGHT;
  const width = Math.round(clamp(rawW, MIN_STANDALONE_WIDTH, MAX_STANDALONE_WIDTH));
  const height = Math.round(clamp(rawH, MIN_STANDALONE_HEIGHT, MAX_STANDALONE_HEIGHT) + Math.max(0, headerHeight));

  if (typeof preferred?.x === 'number' && Number.isFinite(preferred.x) &&
      typeof preferred?.y === 'number' && Number.isFinite(preferred.y)) {
    return { width, height, left: Math.round(preferred.x), top: Math.round(preferred.y) };
  }

  const hostX = typeof hostWin.screenX === 'number' && Number.isFinite(hostWin.screenX) ? hostWin.screenX : NaN;
  const hostY = typeof hostWin.screenY === 'number' && Number.isFinite(hostWin.screenY) ? hostWin.screenY : NaN;
  const hostW = typeof hostWin.outerWidth === 'number' && hostWin.outerWidth > 0
    ? hostWin.outerWidth : (hostWin.innerWidth || 1280);
  const hostH = typeof hostWin.outerHeight === 'number' && hostWin.outerHeight > 0
    ? hostWin.outerHeight : (hostWin.innerHeight || 720);

  if (Number.isFinite(hostX) && Number.isFinite(hostY)) {
    const step = (Math.max(0, cascadeIndex) % 6) * 28;
    const baseLeft = Math.round(hostX + Math.max(24, Math.round((hostW - width) * 0.5)));
    const baseTop = Math.round(hostY + Math.max(36, Math.round((hostH - height) * 0.45)));
    return { width, height, left: baseLeft + step, top: baseTop + step };
  }
  return { width, height };
}

export function buildManagedPopOutUrl(
  slotId: string,
  token: string,
  opts?: { hidden?: boolean; prewarm?: boolean; width?: number; height?: number; x?: number; y?: number },
): string {
  const params = new URLSearchParams();
  params.set('dmrun_slot', slotId);
  params.set('token', token);
  if (opts?.hidden) params.set('hidden', '1');
  if (opts?.prewarm === true) params.set('prewarm', '1');
  if (typeof opts?.width === 'number' && Number.isFinite(opts.width) && opts.width > 0) {
    params.set('w', String(Math.round(clamp(opts.width, MIN_STANDALONE_WIDTH, MAX_STANDALONE_WIDTH))));
  }
  if (typeof opts?.height === 'number' && Number.isFinite(opts.height) && opts.height > 0) {
    params.set('h', String(Math.round(clamp(opts.height, MIN_STANDALONE_HEIGHT, MAX_STANDALONE_HEIGHT))));
  }
  if (typeof opts?.x === 'number' && Number.isFinite(opts.x)) params.set('x', String(Math.round(opts.x)));
  if (typeof opts?.y === 'number' && Number.isFinite(opts.y)) params.set('y', String(Math.round(opts.y)));
  return `about:blank?${params.toString()}`;
}

export function formatPopOutFeatures(geom: PopOutGeometry): string {
  const parts = [
    'popup=yes',
    'resizable=yes',
    'scrollbars=yes',
    `width=${geom.width}`,
    `height=${geom.height}`,
  ];
  if (typeof geom.left === 'number' && Number.isFinite(geom.left)) parts.push(`left=${Math.round(geom.left)}`);
  if (typeof geom.top === 'number' && Number.isFinite(geom.top)) parts.push(`top=${Math.round(geom.top)}`);
  return parts.join(',');
}

export function safePopupWindowName(id: string): string {
  const clean = id.replace(/[^a-zA-Z0-9_-]/g, '_').replace(/_+/g, '_').slice(0, 48) || 'window';
  return `dmrun_popout_${clean}`;
}

export interface PopOutLabels {
  dockBack: string;
  contentLabel: (title: string) => string;
}

export interface PopOutBounds {
  x: number;
  y: number;
  width: number;
  height: number;
  outerWidth: number;
  outerHeight: number;
}

export interface PopOutLoadOptions {
  srcdoc?: string;
  externalUrl?: string;
  sandbox: string;
  allow?: string;
  framed?: boolean;
}

export interface PopOutSession {
  readonly id: string;
  readonly popup: Window;
  readonly container: HTMLElement;
  readonly frame: HTMLIFrameElement;
  readonly closed: boolean;
  readonly visible: boolean;
  readonly isNativeManaged: boolean;
  readonly slotId?: string;
  setTitle(title: string): void;
  setLabels(labels: PopOutLabels): void;
  setTheme(theme: string | null | undefined): void;
  setVisible(visible: boolean, opts?: { x?: number; y?: number; width?: number; height?: number; focus?: boolean; cascadeIndex?: number }): void;
  setBounds(bounds: { x?: number; y?: number; width?: number; height?: number }): void;
  setFrameless(frameless: boolean): void;
  setWindowFlags(flags: { canClose?: boolean; canResize?: boolean }): void;
  startNativeDrag(): void;
  startNativeResize(dir: NativePopoutResizeDir): void;
  postToFrame(msg: unknown): void;
  loadDocument(opts: PopOutLoadOptions): HTMLIFrameElement;
  getBounds(): PopOutBounds;
  focus(): void;
  dockBack(): void;
  closeFromHost(): void;
}

export interface OpenPopOutOptions {
  hostWin: Window;
  id: string;
  title: string;
  preferredSize?: { width?: number; height?: number };
  theme?: string | null;
  labels: PopOutLabels;
  onFrameMessage: (data: unknown) => void;
  onResize: (bounds: PopOutBounds) => void;
  onDockBack: () => void;
  onUserClosed: () => void;
}

const POPOUT_DOCK_SVG =
  '<svg width="13" height="13" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
  '<path d="M5.5 2.5H3a1 1 0 0 0-1 1v7.5a1 1 0 0 0 1 1h7.5a1 1 0 0 0 1-1V8.5"/>' +
  '<path d="M11.5 2.5 6.5 7.5"/>' +
  '<path d="M6.5 4.2v3.3h3.3"/>' +
  '</svg>';

const POPOUT_STYLE = `
:root {
  color-scheme: dark;
  --pop-bg: #181818;
  --pop-bar: #181818;
  --pop-btn: #4c4c4c;
  --pop-btn-hover: #585858;
  --pop-fg: #ffffff;
  --pop-muted: #c2c2c2;
  --pop-line: #3e3e3e;
  --pop-accent: #8fb4ff;
}
:root[data-theme="light"] {
  color-scheme: light;
  --pop-bg: #dedede;
  --pop-bar: #cbcbcb;
  --pop-btn: #f1f1f1;
  --pop-btn-hover: #e4e4e4;
  --pop-fg: #141414;
  --pop-muted: #3a3a3a;
  --pop-line: #b5b5b5;
  --pop-accent: #2459bd;
}
*, *::before, *::after { box-sizing: border-box; }
html, body {
  margin: 0;
  padding: 0;
  width: 100%;
  height: 100%;
  overflow: hidden;
  background: var(--pop-bg);
  color: var(--pop-fg);
  font-family: "Inter", system-ui, "Noto Sans SC", "PingFang SC", "Microsoft YaHei", sans-serif;
  display: flex;
  flex-direction: column;
}
.dmrun-popout-bar {
  flex: none;
  height: ${POPOUT_HEADER_HEIGHT}px;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 0 4px 0 12px;
  background: var(--pop-bar);
  border-bottom: 0;
  user-select: none;
  -webkit-user-select: none;
}
:root[data-frameless="1"] .dmrun-popout-bar {
  display: none;
}
:root[data-native-owned="1"] .dmrun-popout-bar {
  cursor: default;
}
.dmrun-popout-close {
  flex: none;
  width: 30px;
  height: 26px;
  border-radius: 4px;
  border: 0;
  background: transparent;
  color: var(--pop-muted);
  font-family: inherit;
  font-size: 15px;
  font-weight: 600;
  line-height: 1;
  cursor: pointer;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  transition: background 120ms ease, color 120ms ease;
}
.dmrun-popout-close:hover {
  background: #c42b1c;
  color: #ffffff;
}
.dmrun-popout-close:focus-visible {
  outline: 2px solid var(--pop-accent);
  outline-offset: 1px;
}
.dmrun-popout-close[hidden],
.dmrun-popout-resize[hidden] {
  display: none !important;
}
.dmrun-popout-resize {
  position: fixed;
  z-index: 2147483640;
  background: transparent;
  user-select: none;
  -webkit-user-select: none;
}
.dmrun-popout-resize[data-dir="n"]  { top: 0; left: 6px; right: 6px; height: 4px; cursor: ns-resize; }
.dmrun-popout-resize[data-dir="s"]  { bottom: 0; left: 6px; right: 6px; height: 4px; cursor: ns-resize; }
.dmrun-popout-resize[data-dir="w"]  { left: 0; top: 6px; bottom: 6px; width: 4px; cursor: ew-resize; }
.dmrun-popout-resize[data-dir="e"]  { right: 0; top: 6px; bottom: 6px; width: 4px; cursor: ew-resize; }
.dmrun-popout-resize[data-dir="nw"] { top: 0; left: 0; width: 8px; height: 8px; cursor: nwse-resize; }
.dmrun-popout-resize[data-dir="ne"] { top: 0; right: 0; width: 4px; height: 4px; cursor: nesw-resize; }
.dmrun-popout-resize[data-dir="sw"] { bottom: 0; left: 0; width: 8px; height: 8px; cursor: nesw-resize; }
.dmrun-popout-resize[data-dir="se"] { bottom: 0; right: 0; width: 8px; height: 8px; cursor: nwse-resize; }
.dmrun-popout-title {
  flex: 1 1 auto;
  min-width: 0;
  font-size: 13px;
  font-weight: 500;
  line-height: 1.2;
  color: var(--pop-fg);
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.dmrun-popout-dock {
  flex: none;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  height: 26px;
  padding: 0 8px;
  border-radius: 4px;
  border: 0;
  background: var(--pop-btn);
  color: var(--pop-fg);
  font-family: inherit;
  font-size: 12px;
  font-weight: 500;
  line-height: 1;
  cursor: pointer;
  transition: background 120ms ease, color 120ms ease;
}
.dmrun-popout-dock:hover {
  background: var(--pop-btn-hover);
  color: var(--pop-fg);
}
.dmrun-popout-dock:focus-visible {
  outline: 2px solid var(--pop-accent);
  outline-offset: 1px;
}
.dmrun-popout-stage {
  position: relative;
  flex: 1 1 auto;
  width: 100%;
  min-height: 0;
  overflow: hidden;
}
.dmrun-popout-stage > .submap {
  position: absolute;
  pointer-events: none;
  image-rendering: pixelated;
  display: block;
  background: #000;
  z-index: 1;
}
.dmrun-popout-stage > .submap[hidden] {
  display: none !important;
}
.dmrun-popout-frame {
  width: 100%;
  height: 100%;
  border: 0;
  display: block;
  background: var(--pop-bg);
}
.dmrun-popout-frame.framed {
  background: #fff;
  color-scheme: light;
}
`;

// Executed in the popup window's own realm so `frame.contentWindow.postMessage`
// produces `event.source === window.parent` inside the sandboxed `about:srcdoc`
// iframe (required by `BRIDGE` in `browse.ts` across Chromium, WebView2,
// WebKitGTK, and Firefox).
const POPOUT_RELAY_SCRIPT = `(function () {
  window.__dmrunPopoutRelayReady = true;
  window.addEventListener('message', function (e) {
    if (e.source !== window.opener || !e.data || e.data.__dmrunPopoutRelay !== true) return;
    var f = document.getElementById('dmrun-popout-frame');
    if (f && f.contentWindow) f.contentWindow.postMessage(e.data.payload, '*');
  });
})();`;

export function openPopOutWindow(options: OpenPopOutOptions): PopOutSession | null {
  const { hostWin, id, preferredSize, onFrameMessage, onResize, onDockBack, onUserClosed } = options;
  let currentTitle = options.title || id;
  let currentLabels = options.labels;
  const geom = computePopOutGeometry(hostWin, preferredSize);
  let popup: Window | null = null;
  try {
    popup = hostWin.open('about:blank', safePopupWindowName(id), formatPopOutFeatures(geom));
  } catch {
    return null;
  }
  if (!popup) return null;

  let doc: Document;
  try {
    doc = popup.document;
    if (!doc) {
      popup.close();
      return null;
    }
  } catch {
    try { popup.close(); } catch { /* ignore */ }
    return null;
  }

  // Ensure clean initial document skeleton in case the browser reused a named popup.
  if (!doc.head) {
    const head = doc.createElement('head');
    doc.documentElement.prepend(head);
  }
  if (!doc.body) {
    const body = doc.createElement('body');
    doc.documentElement.append(body);
  }
  doc.head.replaceChildren();
  doc.body.replaceChildren();

  const metaCharset = doc.createElement('meta');
  metaCharset.setAttribute('charset', 'utf-8');
  const style = doc.createElement('style');
  style.textContent = POPOUT_STYLE;
  const relayScript = doc.createElement('script');
  relayScript.textContent = POPOUT_RELAY_SCRIPT;
  doc.head.append(metaCharset, style, relayScript);

  const applyTheme = (theme: string | null | undefined) => {
    if (theme === 'light' || theme === 'dark') {
      doc.documentElement.dataset.theme = theme;
    } else {
      delete doc.documentElement.dataset.theme;
    }
  };
  doc.documentElement.dataset.style = 'flat';
  applyTheme(options.theme);
  doc.title = currentTitle;

  const bar = doc.createElement('div');
  bar.className = 'dmrun-popout-bar';
  bar.addEventListener('contextmenu', (e) => e.preventDefault());

  const titleEl = doc.createElement('span');
  titleEl.className = 'dmrun-popout-title';
  titleEl.textContent = currentTitle;

  const dockBtn = doc.createElement('button');
  dockBtn.type = 'button';
  dockBtn.className = 'dmrun-popout-dock';
  dockBtn.innerHTML = POPOUT_DOCK_SVG;
  const dockText = doc.createElement('span');
  dockText.textContent = currentLabels.dockBack;
  dockBtn.append(dockText);
  dockBtn.title = currentLabels.dockBack;
  dockBtn.setAttribute('aria-label', currentLabels.dockBack);

  bar.append(titleEl, dockBtn);

  const stage = doc.createElement('div');
  stage.className = 'dmrun-popout-stage';

  let currentFrame = doc.createElement('iframe');
  currentFrame.id = 'dmrun-popout-frame';
  currentFrame.className = 'dmrun-popout-frame';
  currentFrame.setAttribute('title', currentLabels.contentLabel(currentTitle));
  currentFrame.setAttribute('aria-label', currentLabels.contentLabel(currentTitle));

  stage.append(currentFrame);
  doc.body.append(bar, stage);

  let settled = false;
  let dockingBack = false;
  let closingFromHost = false;
  let pollTimer: ReturnType<typeof setInterval> | undefined;
  let resizeRaf: number | undefined;

  const computeBounds = (): PopOutBounds => {
    const rawW = (typeof popup!.innerWidth === 'number' && popup!.innerWidth > 0)
      ? popup!.innerWidth : geom.width;
    const rawH = (typeof popup!.innerHeight === 'number' && popup!.innerHeight > 0)
      ? popup!.innerHeight : geom.height;
    const width = Math.max(1, Math.round(rawW));
    const height = Math.max(1, Math.round(rawH - POPOUT_HEADER_HEIGHT));
    const outerWidth = (typeof popup!.outerWidth === 'number' && popup!.outerWidth > 0)
      ? Math.round(popup!.outerWidth) : width;
    const outerHeight = (typeof popup!.outerHeight === 'number' && popup!.outerHeight > 0)
      ? Math.round(popup!.outerHeight) : height + POPOUT_HEADER_HEIGHT;
    const x = typeof popup!.screenX === 'number' && Number.isFinite(popup!.screenX) ? Math.round(popup!.screenX) : 0;
    const y = typeof popup!.screenY === 'number' && Number.isFinite(popup!.screenY) ? Math.round(popup!.screenY) : 0;
    return { x, y, width, height, outerWidth, outerHeight };
  };

  const cleanup = () => {
    if (pollTimer !== undefined) {
      clearInterval(pollTimer);
      pollTimer = undefined;
    }
    if (resizeRaf !== undefined) {
      try { popup!.cancelAnimationFrame?.(resizeRaf); } catch { /* ignore */ }
      resizeRaf = undefined;
    }
    try {
      popup!.removeEventListener('message', onPopupMessage);
      popup!.removeEventListener('resize', onPopupResize);
      popup!.removeEventListener('focus', onPopupFocus);
      popup!.removeEventListener('keydown', onPopupKeyDown);
      popup!.removeEventListener('beforeunload', onPopupUnload);
      popup!.removeEventListener('pagehide', onPopupUnload);
    } catch { /* window already torn down */ }
  };

  const onPopupMessage = (e: MessageEvent) => {
    if (settled) return;
    if (e.source !== currentFrame.contentWindow) return;
    onFrameMessage(e.data);
  };

  const onPopupResize = () => {
    if (settled || popup!.closed) return;
    if (typeof popup!.requestAnimationFrame === 'function') {
      if (resizeRaf !== undefined) return;
      resizeRaf = popup!.requestAnimationFrame(() => {
        resizeRaf = undefined;
        if (settled || popup!.closed) return;
        onResize(computeBounds());
      });
    } else {
      onResize(computeBounds());
    }
  };

  const onPopupFocus = () => {
    if (settled || popup!.closed) return;
    const activeEl = doc.activeElement as HTMLElement | null;
    if (activeEl && bar.contains(activeEl) && typeof activeEl.closest === 'function' && activeEl.closest('button')) {
      return;
    }
    try { currentFrame.contentWindow?.focus(); } catch { /* ignore */ }
  };

  const onPopupKeyDown = (e: KeyboardEvent) => {
    if (e.defaultPrevented || e.isComposing) return;
    const code = e.code || '';
    const key = (e.key || '').toLowerCase();
    const mod = e.ctrlKey || e.metaKey;
    if (
      code === 'F5' || key === 'f5' ||
      (mod && !e.altKey && (code === 'KeyR' || key === 'r' || code === 'KeyW' || key === 'w'))
    ) {
      e.preventDefault();
    }
  };

  const onPopupUnload = (e?: Event) => {
    if (settled) return;
    if (e && e.target && e.target !== popup && e.target !== doc) return;
    settled = true;
    cleanup();
    if (!dockingBack && !closingFromHost) {
      onUserClosed();
    }
  };

  popup.addEventListener('message', onPopupMessage);
  popup.addEventListener('resize', onPopupResize);
  popup.addEventListener('focus', onPopupFocus);
  popup.addEventListener('keydown', onPopupKeyDown);
  popup.addEventListener('beforeunload', onPopupUnload);
  popup.addEventListener('pagehide', onPopupUnload);

  // Safety net for window managers / embedded WebViews where native close may
  // skip `beforeunload`/`pagehide` delivery to the opener.
  if (typeof setInterval === 'function') {
    pollTimer = setInterval(() => {
      if (settled) {
        cleanup();
        return;
      }
      if (popup!.closed) {
        onPopupUnload();
      }
    }, 500);
    const timerObj = pollTimer as unknown as { unref?: () => void };
    if (typeof timerObj?.unref === 'function') {
      timerObj.unref();
    }
  }

  const session: PopOutSession = {
    id,
    popup,
    container: stage,
    get frame() { return currentFrame; },
    get closed() { return settled || popup!.closed; },
    get visible() { return !settled && !popup!.closed; },
    isNativeManaged: false,
    setTitle(next: string) {
      currentTitle = next || id;
      if (settled || popup!.closed) return;
      try {
        doc.title = currentTitle;
        titleEl.textContent = currentTitle;
        const lbl = currentLabels.contentLabel(currentTitle);
        currentFrame.setAttribute('title', lbl);
        currentFrame.setAttribute('aria-label', lbl);
      } catch { /* ignore */ }
    },
    setLabels(labels: PopOutLabels) {
      currentLabels = labels;
      if (settled || popup!.closed) return;
      try {
        dockText.textContent = labels.dockBack;
        dockBtn.title = labels.dockBack;
        dockBtn.setAttribute('aria-label', labels.dockBack);
        const lbl = labels.contentLabel(currentTitle);
        currentFrame.setAttribute('title', lbl);
        currentFrame.setAttribute('aria-label', lbl);
      } catch { /* ignore */ }
    },
    setTheme(theme: string | null | undefined) {
      if (settled || popup!.closed) return;
      try { applyTheme(theme); } catch { /* ignore */ }
    },
    setVisible(visible: boolean) {
      if (visible && !settled && !popup!.closed) {
        try { popup!.focus(); } catch { /* ignore */ }
      }
    },
    setBounds() {},
    setFrameless() {},
    setWindowFlags() {},
    startNativeDrag() {},
    startNativeResize() {},
    postToFrame(msg: unknown) {
      if (settled || popup!.closed) return;
      try {
        const relayReady = (popup as unknown as { __dmrunPopoutRelayReady?: boolean }).__dmrunPopoutRelayReady === true;
        if (relayReady) {
          popup!.postMessage({ __dmrunPopoutRelay: true, payload: msg }, '*');
        } else {
          currentFrame.contentWindow?.postMessage(msg, '*');
        }
      } catch { /* detached */ }
    },
    loadDocument(opts: PopOutLoadOptions): HTMLIFrameElement {
      const nextFrame = doc.createElement('iframe');
      nextFrame.id = 'dmrun-popout-frame';
      nextFrame.className = opts.framed ? 'dmrun-popout-frame framed' : 'dmrun-popout-frame';
      nextFrame.setAttribute('sandbox', opts.sandbox);
      if (opts.allow) {
        nextFrame.setAttribute('allow', opts.allow);
        nextFrame.allow = opts.allow;
      }
      const lbl = currentLabels.contentLabel(currentTitle);
      nextFrame.setAttribute('title', lbl);
      nextFrame.setAttribute('aria-label', lbl);
      if (currentFrame.parentNode) currentFrame.replaceWith(nextFrame);
      else stage.prepend(nextFrame);
      currentFrame = nextFrame;
      if (opts.externalUrl) {
        nextFrame.src = opts.externalUrl;
      } else if (opts.srcdoc !== undefined) {
        nextFrame.srcdoc = opts.srcdoc;
      }
      return nextFrame;
    },
    getBounds: computeBounds,
    focus() {
      if (settled || popup!.closed) return;
      try { popup!.focus(); } catch { /* ignore */ }
    },
    dockBack() {
      if (settled) return;
      dockingBack = true;
      settled = true;
      cleanup();
      try {
        onDockBack();
      } finally {
        try { popup!.close(); } catch { /* ignore */ }
      }
    },
    closeFromHost() {
      if (settled) return;
      closingFromHost = true;
      settled = true;
      cleanup();
      try { popup!.close(); } catch { /* ignore */ }
    },
  };

  dockBtn.onclick = () => session.dockBack();
  return session;
}

const RESIZE_DIRS: readonly NativePopoutResizeDir[] = ['n', 's', 'e', 'w', 'nw', 'ne', 'sw', 'se'];

interface ManagedSlotDom {
  readonly slotId: string;
  readonly popup: Window;
  readonly doc: Document;
  readonly bar: HTMLElement;
  readonly titleEl: HTMLElement;
  readonly closeBtn: HTMLButtonElement;
  readonly resizeGrips: HTMLElement[];
  readonly stage: HTMLElement;
  frame: HTMLIFrameElement;
  activeCallbacks?: {
    onFrameMessage: (data: unknown) => void;
    onResize: () => void;
    onUserClosed: () => void;
  };
  cleanupWindowListeners: () => void;
}

export interface AcquireManagedPopOutOptions extends OpenPopOutOptions {
  bridge: NativePopoutBridge;
  frameless: boolean;
  preferredPosition?: { x?: number; y?: number };
  cascadeIndex?: number;
  initialVisible?: boolean;
  canClose?: boolean;
  canResize?: boolean;
}

/**
 * Reusable pool of native-owned hidden OS popup windows (`dmrun_slot_N`) for the
 * desktop client's BYOND-style standalone game window mode.
 *
 * Closing or hiding a game panel returns its live OS window slot to the hidden idle
 * pool (capped at `MAX_NATIVE_POPOUT_POOL`), so subsequent TGUI / `browse()` windows
 * open immediately without spawning a new OS HWND or WebView controller.
 */
export class NativePopoutPool {
  private readonly idle: ManagedSlotDom[] = [];
  private readonly active = new Map<string, ManagedSlotDom>();
  private nextSlotNum = 1;

  constructor(private readonly maxIdle = MAX_NATIVE_POPOUT_POOL) {}

  get idleCount(): number {
    this.pruneClosedIdle();
    return this.idle.length;
  }

  get activeCount(): number {
    return this.active.size;
  }

  private pruneClosedIdle(): void {
    for (let i = this.idle.length - 1; i >= 0; i--) {
      if (this.idle[i].popup.closed) {
        this.idle[i].cleanupWindowListeners();
        this.idle.splice(i, 1);
      }
    }
  }

  private createSlot(
    hostWin: Window,
    bridge: NativePopoutBridge,
    geom: PopOutGeometry,
    prewarm = false,
  ): ManagedSlotDom | null {
    if (!bridge.token) return null;
    const slotId = `slot_${this.nextSlotNum++}`;
    const url = buildManagedPopOutUrl(slotId, bridge.token, {
      hidden: true,
      prewarm,
      width: geom.width,
      height: geom.height,
      x: geom.left,
      y: geom.top,
    });
    let popup: Window | null = null;
    try {
      popup = hostWin.open(url, `dmrun_${slotId}`, formatPopOutFeatures(geom));
    } catch {
      return null;
    }
    if (!popup) return null;

    let doc: Document;
    try {
      doc = popup.document;
      if (!doc) {
        popup.close();
        return null;
      }
    } catch {
      try { popup.close(); } catch { /* ignore */ }
      return null;
    }

    if (!doc.head) {
      doc.documentElement.prepend(doc.createElement('head'));
    }
    if (!doc.body) {
      doc.documentElement.append(doc.createElement('body'));
    }
    doc.head.replaceChildren();
    doc.body.replaceChildren();

    const metaCharset = doc.createElement('meta');
    metaCharset.setAttribute('charset', 'utf-8');
    const style = doc.createElement('style');
    style.textContent = POPOUT_STYLE;
    const relayScript = doc.createElement('script');
    relayScript.textContent = POPOUT_RELAY_SCRIPT;
    doc.head.append(metaCharset, style, relayScript);

    doc.documentElement.dataset.style = 'flat';
    doc.documentElement.dataset.nativeOwned = '1';
    doc.documentElement.dataset.frameless = '1';

    const bar = doc.createElement('div');
    bar.className = 'dmrun-popout-bar';
    bar.addEventListener('contextmenu', (e) => e.preventDefault());

    const titleEl = doc.createElement('span');
    titleEl.className = 'dmrun-popout-title';

    const closeBtn = doc.createElement('button');
    closeBtn.type = 'button';
    closeBtn.className = 'dmrun-popout-close';
    closeBtn.textContent = '×';
    closeBtn.setAttribute('aria-label', 'Close');

    bar.append(titleEl, closeBtn);

    const stage = doc.createElement('div');
    stage.className = 'dmrun-popout-stage';

    const frame = doc.createElement('iframe');
    frame.id = 'dmrun-popout-frame';
    frame.className = 'dmrun-popout-frame';
    stage.append(frame);
    doc.body.append(bar, stage);

    const resizeGrips: HTMLElement[] = [];
    for (const dir of RESIZE_DIRS) {
      const grip = doc.createElement('div');
      grip.className = 'dmrun-popout-resize';
      grip.dataset.dir = dir;
      grip.addEventListener('pointerdown', (e) => {
        if (grip.hidden || e.button !== 0) return;
        e.preventDefault();
        e.stopPropagation();
        bridge.sendAction('popout_window_resize', { slotId, dir });
      });
      doc.body.append(grip);
      resizeGrips.push(grip);
    }

    let barDragArmed: { pointerId?: number; x: number; y: number } | null = null;
    const releaseBarCapture = (pointerId?: number) => {
      if (typeof pointerId !== 'number') return;
      try {
        if (typeof bar.releasePointerCapture === 'function') {
          bar.releasePointerCapture(pointerId);
        }
      } catch { /* capture already released or unsupported */ }
    };
    const disarmBar = (pointerId?: number) => {
      const pid = typeof pointerId === 'number' ? pointerId : barDragArmed?.pointerId;
      barDragArmed = null;
      releaseBarCapture(pid);
    };
    bar.addEventListener('pointerdown', (e) => {
      if (e.button !== 0) return;
      const target = e.target as HTMLElement | null;
      if (target?.closest('button, input, a, select')) return;
      const pid = typeof e.pointerId === 'number' ? e.pointerId : undefined;
      barDragArmed = { pointerId: pid, x: e.clientX, y: e.clientY };
      if (typeof pid === 'number' && typeof bar.setPointerCapture === 'function') {
        try { bar.setPointerCapture(pid); } catch { /* synthetic event or unsupported */ }
      }
    });
    bar.addEventListener('pointermove', (e) => {
      if (!barDragArmed) return;
      const pid = typeof e.pointerId === 'number' ? e.pointerId : undefined;
      if (barDragArmed.pointerId !== undefined && pid !== undefined && pid !== barDragArmed.pointerId) return;
      if ((e.buttons & 1) === 0) {
        disarmBar(pid);
        return;
      }
      if (Math.hypot(e.clientX - barDragArmed.x, e.clientY - barDragArmed.y) >= NATIVE_DRAG_THRESHOLD_PX) {
        const armedPid = barDragArmed.pointerId;
        barDragArmed = null;
        releaseBarCapture(armedPid);
        bridge.sendAction('popout_window_drag', { slotId });
      }
    });
    bar.addEventListener('pointerup', (e) => disarmBar(typeof e.pointerId === 'number' ? e.pointerId : undefined));
    bar.addEventListener('pointercancel', (e) => disarmBar(typeof e.pointerId === 'number' ? e.pointerId : undefined));

    const slot: ManagedSlotDom = {
      slotId,
      popup,
      doc,
      bar,
      titleEl,
      closeBtn,
      resizeGrips,
      stage,
      frame,
      cleanupWindowListeners: () => {},
    };

    let resizeRaf: number | undefined;
    const onMessage = (e: MessageEvent) => {
      const cbs = slot.activeCallbacks;
      if (!cbs || e.source !== slot.frame.contentWindow) return;
      cbs.onFrameMessage(e.data);
    };
    const onResize = () => {
      if (slot.popup.closed) return;
      if (typeof slot.popup.requestAnimationFrame === 'function') {
        if (resizeRaf !== undefined) return;
        resizeRaf = slot.popup.requestAnimationFrame(() => {
          resizeRaf = undefined;
          if (slot.popup.closed) return;
          slot.activeCallbacks?.onResize();
        });
      } else {
        slot.activeCallbacks?.onResize();
      }
    };
    const onFocus = () => {
      if (slot.popup.closed || !slot.activeCallbacks) return;
      const activeEl = slot.doc.activeElement as HTMLElement | null;
      if (activeEl && slot.bar.contains(activeEl) && typeof activeEl.closest === 'function' && activeEl.closest('button')) {
        return;
      }
      try { slot.frame.contentWindow?.focus(); } catch { /* ignore */ }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.isComposing) return;
      const code = e.code || '';
      const key = (e.key || '').toLowerCase();
      const mod = e.ctrlKey || e.metaKey;
      if (
        code === 'F5' || key === 'f5' ||
        (mod && !e.altKey && (code === 'KeyR' || key === 'r' || code === 'KeyW' || key === 'w'))
      ) {
        e.preventDefault();
      }
    };
    const onUnload = (e?: Event) => {
      if (e && e.target && e.target !== popup && e.target !== doc) return;
      const cbs = slot.activeCallbacks;
      slot.activeCallbacks = undefined;
      this.active.delete(slotId);
      const idleIdx = this.idle.indexOf(slot);
      if (idleIdx >= 0) this.idle.splice(idleIdx, 1);
      cbs?.onUserClosed();
    };

    popup.addEventListener('message', onMessage);
    popup.addEventListener('resize', onResize);
    popup.addEventListener('focus', onFocus);
    popup.addEventListener('keydown', onKeyDown);
    popup.addEventListener('beforeunload', onUnload);
    popup.addEventListener('pagehide', onUnload);
    slot.cleanupWindowListeners = () => {
      if (resizeRaf !== undefined) {
        try { popup!.cancelAnimationFrame?.(resizeRaf); } catch { /* ignore */ }
        resizeRaf = undefined;
      }
      try {
        popup!.removeEventListener('message', onMessage);
        popup!.removeEventListener('resize', onResize);
        popup!.removeEventListener('focus', onFocus);
        popup!.removeEventListener('keydown', onKeyDown);
        popup!.removeEventListener('beforeunload', onUnload);
        popup!.removeEventListener('pagehide', onUnload);
      } catch { /* window already torn down */ }
    };

    closeBtn.onclick = () => {
      if (closeBtn.hidden) return;
      bridge.sendAction('popout_window_hide', { slotId });
      slot.activeCallbacks?.onUserClosed();
    };

    return slot;
  }

  /** Pre-warm 1 hidden owned OS slot in the background so the first game panel opens instantly. */
  prewarm(hostWin: Window, bridge: NativePopoutBridge): boolean {
    this.pruneClosedIdle();
    if (!bridge.token || this.idle.length >= 1 || this.active.size + this.idle.length >= this.maxIdle) {
      return false;
    }
    const slot = this.createSlot(
      hostWin,
      bridge,
      { width: DEFAULT_POPOUT_WIDTH, height: DEFAULT_POPOUT_HEIGHT },
      true,
    );
    if (!slot) return false;
    this.idle.push(slot);
    return true;
  }

  /** Handle OS close (`WM_CLOSE` / GTK `delete-event`) forwarded by the native host. */
  handleNativeCloseRequested(slotId: string): boolean {
    const slot = this.active.get(slotId);
    if (!slot) return false;
    slot.activeCallbacks?.onUserClosed();
    return true;
  }

  acquire(options: AcquireManagedPopOutOptions): PopOutSession | null {
    this.pruneClosedIdle();
    const {
      hostWin,
      id,
      bridge,
      preferredSize,
      preferredPosition,
      cascadeIndex = 0,
      onFrameMessage,
      onResize,
      onDockBack,
      onUserClosed,
    } = options;
    let isFrameless = options.frameless;
    let currentTitle = options.title || id;
    let currentLabels = options.labels;
    const headerHeight = () => (isFrameless ? 0 : POPOUT_HEADER_HEIGHT);
    const hasExplicitPos =
      typeof preferredPosition?.x === 'number' && Number.isFinite(preferredPosition.x) &&
      typeof preferredPosition?.y === 'number' && Number.isFinite(preferredPosition.y);
    const omitAutoPos = !hasExplicitPos && shouldOmitAutoPopOutCoords(hostWin);
    const geom = computeStandalonePopOutGeometry(
      hostWin,
      {
        width: preferredSize?.width,
        height: preferredSize?.height,
        x: preferredPosition?.x,
        y: preferredPosition?.y,
      },
      headerHeight(),
      cascadeIndex,
    );
    const slotGeom: PopOutGeometry = omitAutoPos ? { width: geom.width, height: geom.height } : geom;

    const slot = this.idle.pop() ?? this.createSlot(hostWin, bridge, slotGeom, false);
    if (!slot || slot.popup.closed) return null;

    this.active.set(slot.slotId, slot);

    const applyTheme = (theme: string | null | undefined) => {
      if (theme === 'light' || theme === 'dark') {
        slot.doc.documentElement.dataset.theme = theme;
      } else {
        delete slot.doc.documentElement.dataset.theme;
      }
    };
    const applyFrameless = (frameless: boolean) => {
      isFrameless = frameless;
      slot.doc.documentElement.dataset.frameless = frameless ? '1' : '0';
    };
    const applyWindowFlags = (flags: { canClose?: boolean; canResize?: boolean }) => {
      if (flags.canClose !== undefined) {
        slot.closeBtn.hidden = !flags.canClose;
      }
      if (flags.canResize !== undefined) {
        const hideResize = !flags.canResize;
        for (const grip of slot.resizeGrips) {
          grip.hidden = hideResize;
        }
      }
    };

    applyTheme(options.theme);
    applyFrameless(isFrameless);
    applyWindowFlags({
      canClose: options.canClose ?? true,
      canResize: options.canResize ?? true,
    });
    slot.doc.title = currentTitle;
    slot.titleEl.textContent = currentTitle;
    const initLabel = currentLabels.contentLabel(currentTitle);
    slot.frame.setAttribute('title', initLabel);
    slot.frame.setAttribute('aria-label', initLabel);

    let settled = false;
    let isVisible = false;
    let requestedContentW = Math.max(1, geom.width);
    let requestedContentH = Math.max(1, geom.height - headerHeight());

    const computeBounds = (): PopOutBounds => {
      const hdr = headerHeight();
      const rawW = (isVisible && typeof slot.popup.innerWidth === 'number' && slot.popup.innerWidth > 0)
        ? slot.popup.innerWidth
        : requestedContentW;
      const rawH = (isVisible && typeof slot.popup.innerHeight === 'number' && slot.popup.innerHeight > 0)
        ? slot.popup.innerHeight
        : (requestedContentH + hdr);
      const width = Math.max(1, Math.round(rawW));
      const height = Math.max(1, Math.round(rawH - hdr));
      const outerWidth = (isVisible && typeof slot.popup.outerWidth === 'number' && slot.popup.outerWidth > 0)
        ? Math.round(slot.popup.outerWidth) : width;
      const outerHeight = (isVisible && typeof slot.popup.outerHeight === 'number' && slot.popup.outerHeight > 0)
        ? Math.round(slot.popup.outerHeight) : height + hdr;
      const x = typeof slot.popup.screenX === 'number' && Number.isFinite(slot.popup.screenX) ? Math.round(slot.popup.screenX) : (geom.left ?? 0);
      const y = typeof slot.popup.screenY === 'number' && Number.isFinite(slot.popup.screenY) ? Math.round(slot.popup.screenY) : (geom.top ?? 0);
      return { x, y, width, height, outerWidth, outerHeight };
    };

    const releaseSlot = (destroy: boolean) => {
      if (settled) return;
      settled = true;
      isVisible = false;
      slot.activeCallbacks = undefined;
      this.active.delete(slot.slotId);

      try {
        for (const el of Array.from(slot.stage.querySelectorAll('.submap'))) {
          el.remove();
        }
        const blank = slot.doc.createElement('iframe');
        blank.id = 'dmrun-popout-frame';
        blank.className = 'dmrun-popout-frame';
        if (slot.frame.parentNode) slot.frame.replaceWith(blank);
        else slot.stage.prepend(blank);
        slot.frame = blank;
        slot.closeBtn.hidden = false;
        for (const grip of slot.resizeGrips) {
          grip.hidden = false;
        }
      } catch { /* window already torn down */ }

      this.pruneClosedIdle();
      if (!destroy && !slot.popup.closed && this.idle.length < this.maxIdle) {
        bridge.sendAction('popout_window_hide', { slotId: slot.slotId });
        this.idle.push(slot);
      } else {
        slot.cleanupWindowListeners();
        bridge.sendAction('popout_window_close', { slotId: slot.slotId });
        try { slot.popup.close(); } catch { /* ignore */ }
      }
    };

    slot.activeCallbacks = {
      onFrameMessage: (data) => {
        if (settled) return;
        onFrameMessage(data);
      },
      onResize: () => {
        if (settled || !isVisible) return;
        onResize(computeBounds());
      },
      onUserClosed: () => {
        if (settled) return;
        isVisible = false;
        onUserClosed();
      },
    };

    const session: PopOutSession = {
      id,
      popup: slot.popup,
      container: slot.stage,
      get frame() { return slot.frame; },
      get closed() { return settled || slot.popup.closed; },
      get visible() { return !settled && !slot.popup.closed && isVisible; },
      isNativeManaged: true,
      slotId: slot.slotId,
      setTitle(next: string) {
        currentTitle = next || id;
        if (settled || slot.popup.closed) return;
        try {
          slot.doc.title = currentTitle;
          slot.titleEl.textContent = currentTitle;
          const lbl = currentLabels.contentLabel(currentTitle);
          slot.frame.setAttribute('title', lbl);
          slot.frame.setAttribute('aria-label', lbl);
        } catch { /* ignore */ }
        bridge.sendAction('popout_window_title', { slotId: slot.slotId, title: currentTitle });
      },
      setLabels(labels: PopOutLabels) {
        currentLabels = labels;
        if (settled || slot.popup.closed) return;
        try {
          const lbl = currentLabels.contentLabel(currentTitle);
          slot.frame.setAttribute('title', lbl);
          slot.frame.setAttribute('aria-label', lbl);
        } catch { /* ignore */ }
      },
      setTheme(theme: string | null | undefined) {
        if (settled || slot.popup.closed) return;
        try { applyTheme(theme); } catch { /* ignore */ }
      },
      setFrameless(frameless: boolean) {
        if (settled || slot.popup.closed) return;
        const prevFrameless = isFrameless;
        try { applyFrameless(frameless); } catch { /* ignore */ }
        if (prevFrameless !== isFrameless && isVisible) {
          bridge.sendAction('popout_window_bounds', {
            slotId: slot.slotId,
            width: requestedContentW,
            height: requestedContentH + headerHeight(),
          });
        }
      },
      setWindowFlags(flags: { canClose?: boolean; canResize?: boolean }) {
        if (settled || slot.popup.closed) return;
        try { applyWindowFlags(flags); } catch { /* ignore */ }
      },
      setVisible(visible: boolean, opts?: { x?: number; y?: number; width?: number; height?: number; focus?: boolean; cascadeIndex?: number }) {
        if (settled || slot.popup.closed) return;
        if (visible) {
          isVisible = true;
          if (typeof opts?.width === 'number' && Number.isFinite(opts.width) && opts.width > 0) {
            requestedContentW = Math.round(clamp(opts.width, MIN_STANDALONE_WIDTH, MAX_STANDALONE_WIDTH));
          }
          if (typeof opts?.height === 'number' && Number.isFinite(opts.height) && opts.height > 0) {
            requestedContentH = Math.round(clamp(opts.height, MIN_STANDALONE_HEIGHT, MAX_STANDALONE_HEIGHT));
          }
          const payload: Record<string, unknown> = {
            slotId: slot.slotId,
            width: requestedContentW,
            height: requestedContentH + headerHeight(),
            focus: opts?.focus ?? true,
            title: currentTitle,
          };
          if (typeof opts?.x === 'number' && Number.isFinite(opts.x)) payload.x = Math.round(opts.x);
          if (typeof opts?.y === 'number' && Number.isFinite(opts.y)) payload.y = Math.round(opts.y);
          if (typeof opts?.cascadeIndex === 'number' && Number.isFinite(opts.cascadeIndex)) {
            payload.cascadeIndex = Math.max(0, Math.round(opts.cascadeIndex));
          }
          bridge.sendAction('popout_window_show', payload);
        } else {
          isVisible = false;
          bridge.sendAction('popout_window_hide', { slotId: slot.slotId });
        }
      },
      setBounds(bounds: { x?: number; y?: number; width?: number; height?: number }) {
        if (settled || slot.popup.closed) return;
        const payload: Record<string, unknown> = { slotId: slot.slotId };
        let changed = false;
        if (typeof bounds.width === 'number' && Number.isFinite(bounds.width) && bounds.width > 0) {
          requestedContentW = Math.round(clamp(bounds.width, MIN_STANDALONE_WIDTH, MAX_STANDALONE_WIDTH));
          payload.width = requestedContentW;
          changed = true;
        }
        if (typeof bounds.height === 'number' && Number.isFinite(bounds.height) && bounds.height > 0) {
          requestedContentH = Math.round(clamp(bounds.height, MIN_STANDALONE_HEIGHT, MAX_STANDALONE_HEIGHT));
          payload.height = requestedContentH + headerHeight();
          changed = true;
        }
        if (typeof bounds.x === 'number' && Number.isFinite(bounds.x)) {
          payload.x = Math.round(bounds.x);
          changed = true;
        }
        if (typeof bounds.y === 'number' && Number.isFinite(bounds.y)) {
          payload.y = Math.round(bounds.y);
          changed = true;
        }
        if (changed) {
          bridge.sendAction('popout_window_bounds', payload);
        }
      },
      startNativeDrag() {
        if (settled || slot.popup.closed) return;
        bridge.sendAction('popout_window_drag', { slotId: slot.slotId });
      },
      startNativeResize(dir: NativePopoutResizeDir) {
        if (settled || slot.popup.closed) return;
        bridge.sendAction('popout_window_resize', { slotId: slot.slotId, dir });
      },
      postToFrame(msg: unknown) {
        if (settled || slot.popup.closed) return;
        try {
          const relayReady = (slot.popup as unknown as { __dmrunPopoutRelayReady?: boolean }).__dmrunPopoutRelayReady === true;
          if (relayReady) {
            slot.popup.postMessage({ __dmrunPopoutRelay: true, payload: msg }, '*');
          } else {
            slot.frame.contentWindow?.postMessage(msg, '*');
          }
        } catch { /* detached */ }
      },
      loadDocument(opts: PopOutLoadOptions): HTMLIFrameElement {
        const nextFrame = slot.doc.createElement('iframe');
        nextFrame.id = 'dmrun-popout-frame';
        nextFrame.className = opts.framed ? 'dmrun-popout-frame framed' : 'dmrun-popout-frame';
        nextFrame.setAttribute('sandbox', opts.sandbox);
        if (opts.allow) {
          nextFrame.setAttribute('allow', opts.allow);
          nextFrame.allow = opts.allow;
        }
        const lbl = currentLabels.contentLabel(currentTitle);
        nextFrame.setAttribute('title', lbl);
        nextFrame.setAttribute('aria-label', lbl);
        if (slot.frame.parentNode) slot.frame.replaceWith(nextFrame);
        else slot.stage.prepend(nextFrame);
        slot.frame = nextFrame;
        if (opts.externalUrl) {
          nextFrame.src = opts.externalUrl;
        } else if (opts.srcdoc !== undefined) {
          nextFrame.srcdoc = opts.srcdoc;
        }
        return nextFrame;
      },
      getBounds: computeBounds,
      focus() {
        if (settled || slot.popup.closed) return;
        bridge.sendAction('popout_window_focus', { slotId: slot.slotId });
        try { slot.popup.focus(); } catch { /* ignore */ }
      },
      dockBack() {
        if (settled) return;
        try {
          onDockBack();
        } finally {
          releaseSlot(false);
        }
      },
      closeFromHost() {
        releaseSlot(false);
      },
    };

    if (options.initialVisible !== false) {
      session.setVisible(true, {
        ...(omitAutoPos ? {} : { x: geom.left, y: geom.top }),
        ...(!hasExplicitPos ? { cascadeIndex } : {}),
        width: requestedContentW,
        height: requestedContentH,
        focus: true,
      });
    }
    return session;
  }

  destroyAll(bridge?: NativePopoutBridge): void {
    const allSlots = [...this.idle, ...this.active.values()];
    this.idle.length = 0;
    this.active.clear();
    bridge?.sendAction('popout_window_close_all', {});
    for (const slot of allSlots) {
      slot.activeCallbacks = undefined;
      slot.cleanupWindowListeners();
      try { slot.popup.close(); } catch { /* ignore */ }
    }
  }
}
