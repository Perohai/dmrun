// BYOND DreamSeeker-consistent Ad Splash Gate Overlay (`#byond-ad-modal`).
//
// Used by BOTH the Desktop Client (`native-shell.ts`) and standalone Web Client
// (`main.ts` when connected to `dmrun bridge`).
//
// Security invariants:
// - The embedded iframe NEVER grants `allow-same-origin` (`sandbox="allow-scripts allow-popups allow-popups-to-escape-sandbox"`),
//   uses `referrerpolicy="no-referrer"`, and only loads validated `https://` URLs.
// - Rust's `ReadyGate` remains the sole authority for releasing `C>S 0x00b7 (READY)`:
//   the client ticks down smoothly and sends `{"type":"byond_ad_done","t":"byond_ad_done"}`
//   once countdown reaches 0, while Rust enforces monotonic elapsed >= configured seconds.
// - `hide()` / `dispose()` clears `iframe.src = 'about:blank'` and removes the modal on
//   disconnect, reconnect, reboot, or session reset so it can never get stuck.

export const BYOND_MEMBERSHIP_URL = 'https://www.byond.com/membership';

export interface ByondAdEvent {
  t?: 'byond_ad';
  type?: 'byond_ad';
  action: 'show' | 'progress' | 'hide';
  url?: string;
  duration_secs?: number;
  remaining_secs?: number;
  skip_mode?: boolean;
  timeout_secs?: number;
  resources_done?: boolean;
  loaded?: number;
  total?: number;
  reason?: string;
  member_checked?: boolean;
  is_member?: boolean;
}

export interface ByondAdOverlayOptions {
  doc?: Document;
  getLocale?: () => string;
  onAdDone: () => void;
  onOpenExternal: (url: string) => void;
}

function isSafeHttpsAdUrl(raw: string | undefined): string {
  if (!raw) return '';
  const trimmed = raw.trim();
  if (!trimmed) return '';
  try {
    const parsed = new URL(trimmed);
    if (parsed.protocol !== 'https:') return '';
    if (parsed.username || parsed.password) return '';
    return parsed.toString();
  } catch {
    return '';
  }
}

function isZhLocale(locale: string | undefined): boolean {
  return typeof locale === 'string' && locale.toLowerCase().startsWith('zh');
}

export class ByondAdOverlay {
  private readonly doc: Document;
  private readonly getLocale: () => string;
  private readonly onAdDone: () => void;
  private readonly onOpenExternal: (url: string) => void;

  private rootEl: HTMLElement | null = null;
  private iframeEl: HTMLIFrameElement | null = null;
  private countdownEl: HTMLElement | null = null;
  private progressFillEl: HTMLElement | null = null;
  private progressLabelEl: HTMLElement | null = null;
  private memberLinkEl: HTMLAnchorElement | null = null;
  private fallbackTitleEl: HTMLElement | null = null;
  private fallbackSubEl: HTMLElement | null = null;

  private active = false;
  private remainingSecs = 0;
  private loaded = 0;
  private total = 0;
  private resourcesDone = false;
  private doneSent = false;
  private tickTimer: ReturnType<typeof setInterval> | null = null;

  constructor(opts: ByondAdOverlayOptions) {
    this.doc = opts.doc ?? document;
    this.getLocale = opts.getLocale ?? (() => this.doc.documentElement.lang || 'en');
    this.onAdDone = opts.onAdDone;
    this.onOpenExternal = opts.onOpenExternal;
  }

  get isVisible(): boolean {
    return this.active;
  }

  handleEvent(msg: ByondAdEvent): void {
    if (!msg || typeof msg !== 'object') return;
    if (msg.action === 'show') {
      this.show(msg);
    } else if (msg.action === 'progress') {
      this.updateProgress(msg);
    } else if (msg.action === 'hide') {
      this.hide();
    }
  }

  show(msg: ByondAdEvent): void {
    this.stopTimer();
    this.active = true;
    this.doneSent = false;
    const initialSecs =
      typeof msg.remaining_secs === 'number' && Number.isFinite(msg.remaining_secs)
        ? Math.max(0, Math.ceil(msg.remaining_secs))
        : typeof msg.duration_secs === 'number' && Number.isFinite(msg.duration_secs)
          ? Math.max(0, Math.ceil(msg.duration_secs))
          : 0;
    this.remainingSecs = initialSecs;
    this.loaded = typeof msg.loaded === 'number' && Number.isFinite(msg.loaded) ? Math.max(0, msg.loaded) : 0;
    this.total = typeof msg.total === 'number' && Number.isFinite(msg.total) ? Math.max(0, msg.total) : 0;
    this.resourcesDone = Boolean(msg.resources_done);

    this.ensureDom();
    if (this.rootEl) {
      this.rootEl.hidden = false;
      this.rootEl.classList.add('open');
      this.rootEl.dataset.skipMode = msg.skip_mode ? 'true' : 'false';
    }

    const safeUrl = isSafeHttpsAdUrl(msg.url);
    if (this.iframeEl) {
      this.iframeEl.src = safeUrl || 'about:blank';
      this.iframeEl.hidden = !safeUrl;
    }

    this.renderState();

    if (this.remainingSecs <= 0) {
      this.emitAdDoneOnce();
    } else {
      this.tickTimer = setInterval(() => {
        if (!this.active) {
          this.stopTimer();
          return;
        }
        if (this.remainingSecs > 0) {
          this.remainingSecs = Math.max(0, this.remainingSecs - 1);
          this.renderState();
        }
        if (this.remainingSecs <= 0) {
          this.stopTimer();
          this.emitAdDoneOnce();
        }
      }, 1000);
    }
  }

  updateProgress(msg: ByondAdEvent): void {
    if (!this.active) return;
    if (typeof msg.remaining_secs === 'number' && Number.isFinite(msg.remaining_secs)) {
      this.remainingSecs = Math.max(0, Math.ceil(msg.remaining_secs));
    }
    if (typeof msg.loaded === 'number' && Number.isFinite(msg.loaded)) {
      this.loaded = Math.max(0, msg.loaded);
    }
    if (typeof msg.total === 'number' && Number.isFinite(msg.total)) {
      this.total = Math.max(0, msg.total);
    }
    if (typeof msg.resources_done === 'boolean') {
      this.resourcesDone = msg.resources_done;
    }
    this.renderState();
    if (this.remainingSecs <= 0) {
      this.stopTimer();
      this.emitAdDoneOnce();
    }
  }

  hide(): void {
    this.stopTimer();
    this.active = false;
    this.doneSent = false;
    if (this.iframeEl) {
      this.iframeEl.src = 'about:blank';
    }
    if (this.rootEl) {
      this.rootEl.classList.remove('open');
      this.rootEl.hidden = true;
      this.rootEl.remove();
    }
    this.rootEl = null;
    this.iframeEl = null;
    this.countdownEl = null;
    this.progressFillEl = null;
    this.progressLabelEl = null;
    this.memberLinkEl = null;
    this.fallbackTitleEl = null;
    this.fallbackSubEl = null;
  }

  dispose(): void {
    this.hide();
  }

  private stopTimer(): void {
    if (this.tickTimer !== null) {
      clearInterval(this.tickTimer);
      this.tickTimer = null;
    }
  }

  private emitAdDoneOnce(): void {
    if (this.doneSent) return;
    this.doneSent = true;
    this.onAdDone();
  }

  private ensureDom(): void {
    if (this.rootEl && this.rootEl.isConnected) return;
    const existing = this.doc.getElementById('byond-ad-modal');
    if (existing) existing.remove();

    const modal = this.doc.createElement('div');
    modal.id = 'byond-ad-modal';
    modal.className = 'byond-ad-modal';
    modal.setAttribute('role', 'dialog');
    modal.setAttribute('aria-modal', 'true');
    modal.setAttribute('aria-label', 'BYOND Splash');
    modal.setAttribute('data-shell-control', '');

    const card = this.doc.createElement('div');
    card.className = 'byond-ad-card';

    const stage = this.doc.createElement('div');
    stage.className = 'byond-ad-stage';

    // Clean BYOND branding fallback layered underneath the iframe so the overlay
    // looks complete even when www.byond.com is slow or unreachable.
    const fallback = this.doc.createElement('div');
    fallback.className = 'byond-ad-fallback';

    const badge = this.doc.createElement('div');
    badge.className = 'byond-ad-fallback-badge';
    badge.textContent = 'BYOND';

    const fbTitle = this.doc.createElement('div');
    fbTitle.className = 'byond-ad-fallback-title';
    fbTitle.textContent = 'Your game will begin shortly.';

    const fbSub = this.doc.createElement('div');
    fbSub.className = 'byond-ad-fallback-sub';
    fbSub.textContent = 'BYOND depends on our Members!';

    fallback.append(badge, fbTitle, fbSub);

    const iframe = this.doc.createElement('iframe');
    iframe.name = 'dmrun-byond-ad';
    iframe.className = 'byond-ad-iframe';
    iframe.title = 'BYOND Splash';
    // STRICTLY NO `allow-same-origin`! Keeps ad content in an opaque origin isolated from loopback shell.
    iframe.setAttribute('sandbox', 'allow-scripts allow-popups allow-popups-to-escape-sandbox');
    iframe.setAttribute('referrerpolicy', 'no-referrer');
    iframe.src = 'about:blank';

    stage.append(fallback, iframe);

    const footer = this.doc.createElement('div');
    footer.className = 'byond-ad-footer';

    const statusRow = this.doc.createElement('div');
    statusRow.className = 'byond-ad-status-row';

    const countdown = this.doc.createElement('div');
    countdown.id = 'byond-ad-countdown';
    countdown.className = 'byond-ad-countdown';
    countdown.setAttribute('role', 'status');
    countdown.setAttribute('aria-live', 'polite');

    const memberLink = this.doc.createElement('a');
    memberLink.id = 'byond-ad-member-link';
    memberLink.className = 'byond-ad-member-link';
    memberLink.href = BYOND_MEMBERSHIP_URL;
    memberLink.target = '_blank';
    memberLink.rel = 'noopener noreferrer';
    memberLink.addEventListener('click', (e) => {
      e.preventDefault();
      this.onOpenExternal(BYOND_MEMBERSHIP_URL);
    });

    statusRow.append(countdown, memberLink);

    const progressWrap = this.doc.createElement('div');
    progressWrap.className = 'byond-ad-progress-wrap';

    const progressTrack = this.doc.createElement('div');
    progressTrack.className = 'byond-ad-progress-track';
    const progressFill = this.doc.createElement('div');
    progressFill.id = 'byond-ad-progress-fill';
    progressFill.className = 'byond-ad-progress-fill';
    progressTrack.append(progressFill);

    const progressLabel = this.doc.createElement('div');
    progressLabel.id = 'byond-ad-progress-label';
    progressLabel.className = 'byond-ad-progress-label';

    progressWrap.append(progressTrack, progressLabel);
    footer.append(statusRow, progressWrap);

    card.append(stage, footer);
    modal.append(card);
    this.doc.body.append(modal);

    this.rootEl = modal;
    this.iframeEl = iframe;
    this.countdownEl = countdown;
    this.progressFillEl = progressFill;
    this.progressLabelEl = progressLabel;
    this.memberLinkEl = memberLink;
    this.fallbackTitleEl = fbTitle;
    this.fallbackSubEl = fbSub;
  }

  private renderState(): void {
    const zh = isZhLocale(this.getLocale());
    if (this.fallbackTitleEl) {
      this.fallbackTitleEl.textContent = zh
        ? '游戏即将开始 · Your game will begin shortly.'
        : 'Your game will begin shortly.';
    }
    if (this.fallbackSubEl) {
      this.fallbackSubEl.textContent = zh
        ? 'BYOND 依赖会员支持运行 · BYOND depends on our Members!'
        : 'BYOND depends on our Members!';
    }
    if (this.countdownEl) {
      if (this.remainingSecs > 0) {
        this.countdownEl.textContent = zh
          ? `游戏将在 ${this.remainingSecs} 秒后开始…`
          : `Entering game in ${this.remainingSecs}s…`;
      } else if (!this.resourcesDone) {
        this.countdownEl.textContent = zh
          ? '广告倒计时结束，正在完成资源预加载…'
          : 'Finishing resource preload…';
      } else {
        this.countdownEl.textContent = zh ? '正在进入游戏…' : 'Entering game…';
      }
      this.countdownEl.dataset.remainingSecs = String(this.remainingSecs);
    }
    if (this.memberLinkEl) {
      this.memberLinkEl.textContent = zh
        ? '除 BYOND 会员外连接公服会显示此广告 · BYOND 会员 →'
        : 'Public BYOND servers show ads except for BYOND Members →';
    }
    const pct = this.resourcesDone
      ? 100
      : this.total > 0
        ? Math.min(100, Math.max(0, Math.round((this.loaded / this.total) * 100)))
        : 0;
    if (this.progressFillEl) {
      this.progressFillEl.style.width = `${pct}%`;
    }
    if (this.progressLabelEl) {
      if (this.resourcesDone) {
        this.progressLabelEl.textContent = zh
          ? (this.total > 0 ? `资源预加载完成 (${this.total}/${this.total})` : '资源预加载完成')
          : (this.total > 0 ? `Resources ready (${this.total}/${this.total})` : 'Resources ready');
      } else if (this.total > 0) {
        this.progressLabelEl.textContent = zh
          ? `正在预加载资源 ${this.loaded} / ${this.total} (${pct}%)`
          : `Preloading resources ${this.loaded} / ${this.total} (${pct}%)`;
      } else {
        this.progressLabelEl.textContent = zh ? '正在同步世界资源…' : 'Syncing world resources…';
      }
    }
  }
}
