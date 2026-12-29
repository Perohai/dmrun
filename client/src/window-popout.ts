// Detachable pop-out OS window manager shared by both Web (`main.ts`) and
// Native Desktop Client (`native-shell.ts`) shells via `InGameShellController`.

export const POPOUT_HEADER_HEIGHT = 28;
const DEFAULT_POPOUT_WIDTH = 640;
const DEFAULT_POPOUT_HEIGHT = 520;
const MIN_POPOUT_WIDTH = 340;
const MAX_POPOUT_WIDTH = 1600;
const MIN_POPOUT_HEIGHT = 240;
const MAX_POPOUT_HEIGHT = 1100;
const MAX_REPLAY_ASSETS = 64;
const MAX_REPLAY_OUTPUTS = 64;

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
  if (id === 'tgui_say' || id === 'tooltip' || id === 'asset_cache_browser') return false;
  return true;
}

export interface ReplayOutputItem {
  func: string;
  text: string;
  single?: true;
}

type NonAssetKind = 'open' | 'update' | 'data' | 'other';

function decodeFirstOutputArg(item: ReplayOutputItem): string {
  const raw = item.single ? String(item.text) : String(item.text).split('&', 1)[0] ?? '';
  try {
    return decodeURIComponent(item.single ? raw : raw.replace(/\+/g, ' '));
  } catch {
    return raw;
  }
}

function parseTguiPacketType(item: ReplayOutputItem): string | null {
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
        // A full TGUI `update` carries both `config` and `data`, superseding prior `update` & `data`.
        this.nonAssets = this.nonAssets.filter((e) => e.kind !== 'update' && e.kind !== 'data');
        this.pushNonAsset('update', item);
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
): PopOutGeometry {
  const rawW = Number.isFinite(preferred?.width) && (preferred!.width as number) > 0
    ? (preferred!.width as number)
    : DEFAULT_POPOUT_WIDTH;
  const rawH = Number.isFinite(preferred?.height) && (preferred!.height as number) > 0
    ? (preferred!.height as number)
    : DEFAULT_POPOUT_HEIGHT;
  const width = Math.round(clamp(rawW, MIN_POPOUT_WIDTH, MAX_POPOUT_WIDTH));
  const height = Math.round(clamp(rawH, MIN_POPOUT_HEIGHT, MAX_POPOUT_HEIGHT) + POPOUT_HEADER_HEIGHT);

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
  readonly frame: HTMLIFrameElement;
  readonly closed: boolean;
  setTitle(title: string): void;
  setLabels(labels: PopOutLabels): void;
  setTheme(theme: string | null | undefined): void;
  setStyle(style: string | null | undefined): void;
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
  style?: string | null;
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
  --pop-bg: #101219;
  --pop-bar: #151a24;
  --pop-btn: #1f2634;
  --pop-btn-hover: #283244;
  --pop-fg: #e6edf3;
  --pop-muted: #9aa7b8;
  --pop-line: #273042;
  --pop-accent: #58a6ff;
}
:root[data-theme="light"] {
  color-scheme: light;
  --pop-bg: #f3f5f8;
  --pop-bar: #e8ecf2;
  --pop-btn: #ffffff;
  --pop-btn-hover: #dce3ee;
  --pop-fg: #18202c;
  --pop-muted: #526074;
  --pop-line: #cdd6e3;
  --pop-accent: #175bb4;
}
:root[data-style="flat"] {
  color-scheme: dark;
  --pop-bg: #181818;
  --pop-bar: #181818;
  --pop-btn: #4c4c4c;
  --pop-btn-hover: #585858;
  --pop-fg: #ffffff;
  --pop-muted: #c2c2c2;
  --pop-line: #3e3e3e;
  --pop-accent: #6fa0ff;
}
:root[data-style="flat"][data-theme="light"] {
  color-scheme: light;
  --pop-bg: #dedede;
  --pop-bar: #cbcbcb;
  --pop-btn: #cdcdcd;
  --pop-btn-hover: #bdbdbd;
  --pop-fg: #141414;
  --pop-muted: #3a3a3a;
  --pop-line: #b5b5b5;
  --pop-accent: #2459bd;
}
:root[data-style="flat"] html,
:root[data-style="flat"] body {
  font-family: "Inter", system-ui, "Noto Sans SC", "PingFang SC", "Microsoft YaHei", sans-serif;
}
:root[data-style="flat"] .dmrun-popout-title {
  font-weight: 500;
}
:root[data-style="flat"] .dmrun-popout-dock {
  border: 0;
  border-radius: 4px;
  font-family: inherit;
}
:root[data-style="flat"] .dmrun-popout-dock:hover {
  border-color: transparent;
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
  font-family: system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
  display: flex;
  flex-direction: column;
}
.dmrun-popout-bar {
  flex: none;
  height: ${POPOUT_HEADER_HEIGHT}px;
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 0 8px 0 10px;
  background: var(--pop-bar);
  border-bottom: 1px solid var(--pop-line);
  user-select: none;
  -webkit-user-select: none;
}
.dmrun-popout-title {
  flex: 1 1 auto;
  min-width: 0;
  font-size: 12px;
  font-weight: 600;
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
  height: 22px;
  padding: 0 8px;
  border-radius: 5px;
  border: 1px solid var(--pop-line);
  background: var(--pop-btn);
  color: var(--pop-fg);
  font: 500 11.5px/1 system-ui, -apple-system, "Segoe UI", Roboto, sans-serif;
  cursor: pointer;
  transition: background 120ms ease, border-color 120ms ease, color 120ms ease;
}
.dmrun-popout-dock:hover {
  background: var(--pop-btn-hover);
  border-color: var(--pop-accent);
  color: var(--pop-fg);
}
.dmrun-popout-dock:focus-visible {
  outline: 2px solid var(--pop-accent);
  outline-offset: 1px;
}
.dmrun-popout-frame {
  flex: 1 1 auto;
  width: 100%;
  height: 100%;
  min-height: 0;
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
  const applyStyle = (nextStyle: string | null | undefined) => {
    if (nextStyle === 'flat') {
      doc.documentElement.dataset.style = 'flat';
    } else {
      delete doc.documentElement.dataset.style;
    }
  };
  applyTheme(options.theme);
  applyStyle(options.style);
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

  let currentFrame = doc.createElement('iframe');
  currentFrame.id = 'dmrun-popout-frame';
  currentFrame.className = 'dmrun-popout-frame';
  currentFrame.setAttribute('title', currentLabels.contentLabel(currentTitle));
  currentFrame.setAttribute('aria-label', currentLabels.contentLabel(currentTitle));

  doc.body.append(bar, currentFrame);

  let settled = false;
  let dockingBack = false;
  let closingFromHost = false;
  let pollTimer: ReturnType<typeof setInterval> | undefined;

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
    try {
      popup!.removeEventListener('message', onPopupMessage);
      popup!.removeEventListener('resize', onPopupResize);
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
    onResize(computeBounds());
  };

  const onPopupUnload = () => {
    if (settled) return;
    settled = true;
    cleanup();
    if (!dockingBack && !closingFromHost) {
      onUserClosed();
    }
  };

  popup.addEventListener('message', onPopupMessage);
  popup.addEventListener('resize', onPopupResize);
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
    get frame() { return currentFrame; },
    get closed() { return settled || popup!.closed; },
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
    setStyle(nextStyle: string | null | undefined) {
      if (settled || popup!.closed) return;
      try { applyStyle(nextStyle); } catch { /* ignore */ }
    },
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
      else doc.body.append(nextFrame);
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
      try { popup!.close(); } catch { /* ignore */ }
      onDockBack();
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
