export interface SideHeaderOverflowHandle {
  fit(): void;
  close(refocus?: boolean): void;
  dispose(): void;
}

interface CandidateSpec {
  id: string;
  kbd?: string;
  isLang?: boolean;
  group: 'main' | 'dev';
  menuOrder: number;
}

// Fold order: lowest-priority items fold first as #side-primary narrows.
const FOLD_CANDIDATES: readonly CandidateSpec[] = [
  { id: 'btn-inspector', kbd: 'F4', group: 'dev', menuOrder: 21 },
  { id: 'btn-telemetry', kbd: 'F3', group: 'dev', menuOrder: 20 },
  { id: 'btn-center-windows', group: 'main', menuOrder: 13 },
  { id: 'help-toggle', kbd: 'F1', group: 'main', menuOrder: 12 },
  { id: 'header-lang-picker', isLang: true, group: 'main', menuOrder: 11 },
  { id: 'fullscreen', group: 'main', menuOrder: 10 },
  { id: 'quick-mute', group: 'main', menuOrder: 9 },
];

const CANDIDATE_IDS = new Set(FOLD_CANDIDATES.map((spec) => spec.id));
const OVERFLOW_ATTR = 'data-side-overflow';

function measureWidth(el: HTMLElement, win?: Window | null): number {
  let width = el.offsetWidth || 0;
  if (typeof el.getBoundingClientRect === 'function') {
    const rect = el.getBoundingClientRect();
    if (rect && rect.width > 0) width = rect.width;
  }
  const scroll = el.scrollWidth || 0;
  if (scroll > width) {
    let borderX = 0;
    if (win && typeof win.getComputedStyle === 'function') {
      const style = win.getComputedStyle(el);
      borderX = (parseFloat(style.borderLeftWidth) || 0) + (parseFloat(style.borderRightWidth) || 0);
    }
    width = Math.max(width, scroll + borderX);
  }
  return width;
}

function measureBox(el: HTMLElement): { width: number; height: number } {
  if (typeof el.getBoundingClientRect === 'function') {
    const rect = el.getBoundingClientRect();
    if (rect && (rect.width > 0 || rect.height > 0)) {
      return { width: rect.width, height: rect.height };
    }
  }
  return { width: el.offsetWidth || 204, height: el.offsetHeight || 160 };
}

function trimShortcutHint(label: string, hasKbd: boolean): string {
  if (!hasKbd) return label;
  const trimmed = label.replace(/\s*[（(][^（()）]*[）)]\s*$/, '').trim();
  return trimmed || label;
}

function triggerElement(spec: CandidateSpec, el: HTMLElement): HTMLButtonElement | null {
  if (spec.isLang) return el.querySelector<HTMLButtonElement>('#lang-btn, button');
  return el as HTMLButtonElement;
}

function isCandidateEligible(spec: CandidateSpec, el: HTMLElement): boolean {
  if (el.hidden) return false;
  if (spec.id === 'btn-center-windows' && (el as HTMLButtonElement).disabled) return false;
  return true;
}

function isCandidateActive(spec: CandidateSpec, el: HTMLElement): boolean {
  if (spec.isLang) return false;
  const trigger = triggerElement(spec, el);
  return trigger?.getAttribute('aria-pressed') === 'true' || el.classList.contains('on');
}

function cloneToolIcon(doc: Document, trigger: HTMLButtonElement | null): HTMLElement {
  const wrap = doc.createElement('span');
  wrap.className = 'side-tools-icon';
  wrap.setAttribute('aria-hidden', 'true');
  const svg = trigger?.querySelector('svg');
  if (svg) {
    wrap.append(svg.cloneNode(true));
  } else {
    const glyph = trigger?.textContent?.trim();
    wrap.textContent = glyph && glyph.length <= 2 ? glyph : '•';
  }
  return wrap;
}

export function sideHeaderOverflow(
  primary: HTMLElement,
  more: HTMLButtonElement,
): SideHeaderOverflowHandle {
  const doc = primary.ownerDocument ?? document;
  const win = doc.defaultView ?? window;
  const AbortCtor = (win as typeof window & { AbortController?: typeof AbortController }).AbortController ?? AbortController;
  const listeners = new AbortCtor();
  const { signal } = listeners;

  let disposed = false;
  let fitting = false;
  let fitQueued = false;
  let menu: HTMLElement | null = null;
  let langExpanded = false;
  let foldedSpecs: { spec: CandidateSpec; el: HTMLElement }[] = [];
  let lastMenuSignature = '';

  const getCandidateEl = (id: string): HTMLElement | null => {
    const el = doc.getElementById(id);
    return el && el.parentElement === primary ? el : null;
  };

  const computeGap = (): number => {
    if (typeof win.getComputedStyle !== 'function') return 4;
    const style = win.getComputedStyle(primary);
    const parsed = parseFloat(style.columnGap || style.gap || '');
    return Number.isFinite(parsed) && parsed >= 0 ? parsed : 4;
  };

  const reservedIdentityWidth = (containerWidth: number): number => {
    const identity = primary.querySelector<HTMLElement>('.side-identity');
    if (!identity || identity.hidden) return 0;
    const who = identity.querySelector<HTMLElement>('#who');
    const conn = identity.querySelector<HTMLElement>('#conn');
    const connText = identity.querySelector<HTMLElement>('#conn-text');
    const whoNatural = who ? Math.max(who.scrollWidth || 0, measureWidth(who, win)) : 0;
    const showConn = conn && !conn.classList.contains('ok') && connText && !connText.hidden;
    const connNatural = showConn ? Math.min(72, Math.max(connText.scrollWidth || 0, measureWidth(connText, win))) : 0;
    const desired = 8 + 6 + Math.max(24, whoNatural) + (connNatural > 0 ? connNatural + 6 : 0) + 6;
    const maxReserve = Math.max(52, Math.min(112, Math.floor(containerWidth * 0.36)));
    return Math.min(desired, maxReserve);
  };

  const visibleButtons = (): HTMLButtonElement[] => {
    if (!menu) return [];
    return [...menu.querySelectorAll<HTMLButtonElement>('button')].filter(
      (btn) => !btn.hidden && !btn.closest('[hidden]'),
    );
  };

  const placeMenu = () => {
    if (!menu) return;
    const anchor = typeof more.getBoundingClientRect === 'function'
      ? more.getBoundingClientRect()
      : { left: 0, right: 200, top: 0, bottom: 32, width: 26, height: 26 };
    const box = measureBox(menu);
    const vw = win.innerWidth || 1024;
    const vh = win.innerHeight || 768;
    const pad = 8;
    const rawLeft = anchor.right - box.width;
    const left = Math.max(pad, Math.min(rawLeft, Math.max(pad, vw - box.width - pad)));
    let top = anchor.bottom + 4;
    if (top + box.height > vh - pad && anchor.top - box.height - 4 >= pad) {
      top = anchor.top - box.height - 4;
    }
    top = Math.max(pad, Math.min(top, Math.max(pad, vh - box.height - pad)));
    menu.style.left = `${Math.round(left)}px`;
    menu.style.top = `${Math.round(top)}px`;
  };

  const computeMenuSignature = (items: { spec: CandidateSpec; el: HTMLElement }[]): string =>
    items
      .map(({ spec, el }) => {
        const trigger = triggerElement(spec, el);
        const label = trigger?.getAttribute('aria-label') || trigger?.title || '';
        const active = isCandidateActive(spec, el) ? '1' : '0';
        const checkedLocale = spec.isLang
          ? el.querySelector<HTMLElement>('#lang-menu button[aria-checked="true"]')?.dataset.locale ?? ''
          : '';
        return `${spec.id}:${label}:${active}:${checkedLocale}`;
      })
      .join('|');

  const close = (refocus = false) => {
    if (!menu) return;
    const hadFocus = menu.contains(doc.activeElement);
    menu.remove();
    menu = null;
    langExpanded = false;
    lastMenuSignature = '';
    more.setAttribute('aria-expanded', 'false');
    more.removeAttribute('aria-controls');
    if (refocus || hadFocus) more.focus({ preventScroll: true });
  };

  const buildMenuItems = (panel: HTMLElement) => {
    panel.replaceChildren();
    const ordered = [...foldedSpecs].sort((a, b) => a.spec.menuOrder - b.spec.menuOrder);
    let lastGroup: 'main' | 'dev' | null = null;
    for (const { spec, el } of ordered) {
      if (lastGroup === 'main' && spec.group === 'dev') {
        const sep = doc.createElement('div');
        sep.className = 'side-tools-sep';
        sep.setAttribute('role', 'separator');
        panel.append(sep);
      }
      lastGroup = spec.group;

      const trigger = triggerElement(spec, el);
      const rawLabel = (trigger?.getAttribute('aria-label') || trigger?.title || trigger?.textContent || spec.id).trim();
      const displayLabel = trimShortcutHint(rawLabel, !!spec.kbd);

      if (spec.isLang) {
        const langBtn = doc.createElement('button');
        langBtn.type = 'button';
        langBtn.className = 'side-tools-item';
        langBtn.dataset.toolId = spec.id;
        langBtn.setAttribute('role', 'menuitem');
        langBtn.setAttribute('aria-expanded', String(langExpanded));
        langBtn.title = rawLabel;

        const labelSpan = doc.createElement('span');
        labelSpan.className = 'side-tools-label';
        labelSpan.textContent = displayLabel;

        const caret = doc.createElement('span');
        caret.className = 'side-tools-caret';
        caret.setAttribute('aria-hidden', 'true');
        caret.textContent = '▾';

        langBtn.append(cloneToolIcon(doc, trigger), labelSpan, caret);

        const langList = doc.createElement('div');
        langList.className = 'side-tools-lang-list';
        langList.setAttribute('role', 'group');
        langList.hidden = !langExpanded;

        const sourceItems = [...el.querySelectorAll<HTMLButtonElement>('#lang-menu button[data-locale]')];
        for (const srcItem of sourceItems) {
          const item = doc.createElement('button');
          item.type = 'button';
          item.className = 'side-tools-lang-item';
          item.setAttribute('role', 'menuitemradio');
          item.dataset.locale = srcItem.dataset.locale ?? '';
          if (srcItem.lang) item.lang = srcItem.lang;
          const active = srcItem.getAttribute('aria-checked') === 'true';
          item.setAttribute('aria-checked', String(active));
          const nameSpan = doc.createElement('span');
          nameSpan.textContent = srcItem.textContent ?? '';
          item.append(nameSpan);
          if (active) {
            const check = doc.createElement('span');
            check.className = 'side-tools-check';
            check.setAttribute('aria-hidden', 'true');
            check.textContent = '✓';
            item.append(check);
          }
          item.addEventListener('click', () => {
            close(false);
            srcItem.click();
          });
          langList.append(item);
        }

        langBtn.addEventListener('click', () => {
          langExpanded = !langExpanded;
          langList.hidden = !langExpanded;
          langBtn.setAttribute('aria-expanded', String(langExpanded));
          placeMenu();
        });

        panel.append(langBtn, langList);
        continue;
      }

      const item = doc.createElement('button');
      item.type = 'button';
      item.className = 'side-tools-item';
      item.dataset.toolId = spec.id;
      item.setAttribute('role', 'menuitem');
      item.title = rawLabel;
      const active = isCandidateActive(spec, el);
      if (active) item.setAttribute('aria-pressed', 'true');

      const labelSpan = doc.createElement('span');
      labelSpan.className = 'side-tools-label';
      labelSpan.textContent = displayLabel;

      item.append(cloneToolIcon(doc, trigger), labelSpan);

      if (spec.kbd) {
        const kbd = doc.createElement('kbd');
        kbd.className = 'side-tools-kbd';
        kbd.textContent = spec.kbd;
        item.append(kbd);
      }
      if (active) {
        const check = doc.createElement('span');
        check.className = 'side-tools-check';
        check.setAttribute('aria-hidden', 'true');
        check.textContent = '✓';
        item.append(check);
      }

      item.addEventListener('click', () => {
        close(false);
        trigger?.click();
      });
      panel.append(item);
    }
  };

  const open = (focusedIndex = 0) => {
    if (disposed || !foldedSpecs.length) return;
    if (!menu) {
      menu = doc.createElement('div');
      menu.id = 'side-tools-menu';
      menu.className = 'side-tools-menu';
      menu.setAttribute('role', 'menu');
      menu.setAttribute('data-shell-control', '');
      menu.addEventListener('mousedown', (event) => {
        const target = event.target as HTMLElement | null;
        if (!target?.closest?.('button')) event.preventDefault();
      });
      menu.addEventListener('keydown', (event) => {
        const buttons = visibleButtons();
        if (!buttons.length) return;
        const idx = buttons.indexOf(doc.activeElement as HTMLButtonElement);
        let next: number | undefined;
        if (event.key === 'ArrowDown') next = (idx + 1 + buttons.length) % buttons.length;
        else if (event.key === 'ArrowUp') next = (idx - 1 + buttons.length) % buttons.length;
        else if (event.key === 'Home') next = 0;
        else if (event.key === 'End') next = buttons.length - 1;
        if (next === undefined) return;
        event.preventDefault();
        event.stopPropagation();
        buttons[next]?.focus();
      });
      doc.body.append(menu);
    }
    buildMenuItems(menu);
    lastMenuSignature = computeMenuSignature(foldedSpecs);
    more.setAttribute('aria-expanded', 'true');
    more.setAttribute('aria-controls', menu.id);
    placeMenu();
    const buttons = visibleButtons();
    if (buttons.length) {
      buttons[Math.max(0, Math.min(focusedIndex, buttons.length - 1))]?.focus();
    }
  };

  const fit = () => {
    if (disposed || fitting) return;
    fitting = true;
    try {
      const collapsed = !!primary.closest('#side.collapsed');
      if (collapsed) {
        close(false);
        return;
      }

      const containerWidth = primary.clientWidth;
      const present: { spec: CandidateSpec; el: HTMLElement }[] = [];
      for (const spec of FOLD_CANDIDATES) {
        const el = getCandidateEl(spec.id);
        if (!el) continue;
        el.removeAttribute(OVERFLOW_ATTR);
        if (isCandidateEligible(spec, el)) present.push({ spec, el });
      }

      if (containerWidth <= 0 || !present.length) {
        foldedSpecs = [];
        if (!more.hidden) more.hidden = true;
        if (more.dataset.hasActive !== 'false') more.dataset.hasActive = 'false';
        close(false);
        return;
      }

      const gap = computeGap();
      const candWidths = new Map<HTMLElement, number>();
      let anyMeasured = false;
      for (const { el } of present) {
        const w = measureWidth(el, win);
        if (w > 0) anyMeasured = true;
        candWidths.set(el, w);
      }

      let pinnedWidth = reservedIdentityWidth(containerWidth);
      let pinnedCount = primary.querySelector('.side-identity:not([hidden])') ? 1 : 0;
      let toggleWidth = 26;
      for (const child of [...primary.children] as HTMLElement[]) {
        if (child === more || child.hidden || child.classList.contains('side-identity')) continue;
        if (CANDIDATE_IDS.has(child.id)) continue;
        const w = measureWidth(child, win);
        if (w > 0) anyMeasured = true;
        if (child.id === 'side-toggle' && w > 0) toggleWidth = w;
        pinnedWidth += w;
        pinnedCount++;
      }

      if (!anyMeasured) {
        foldedSpecs = [];
        if (!more.hidden) more.hidden = true;
        if (more.dataset.hasActive !== 'false') more.dataset.hasActive = 'false';
        close(false);
        return;
      }

      const allCandWidth = present.reduce((sum, { el }) => sum + (candWidths.get(el) ?? 0), 0);
      const countWithoutMore = pinnedCount + present.length;
      const totalWithoutMore = pinnedWidth + allCandWidth + gap * Math.max(0, countWithoutMore - 1);

      const folded: { spec: CandidateSpec; el: HTMLElement }[] = [];
      if (totalWithoutMore > containerWidth + 0.5) {
        const moreWidth = measureWidth(more, win) || toggleWidth || 26;
        let visibleCount = pinnedCount + 1 + present.length;
        let total = pinnedWidth + moreWidth + allCandWidth + gap * Math.max(0, visibleCount - 1);

        for (const entry of present) {
          const w = candWidths.get(entry.el) ?? 0;
          folded.push(entry);
          visibleCount--;
          total -= w + gap;
          if (total <= containerWidth + 0.5) break;
        }

        // Replacing a single icon of equal or smaller width with "..." saves no space.
        if (folded.length === 1 && (candWidths.get(folded[0].el) ?? 0) <= moreWidth + 1) {
          folded.length = 0;
        }
      }

      for (const { el } of folded) {
        el.setAttribute(OVERFLOW_ATTR, 'true');
        if (el.id === 'header-lang-picker') {
          const langMenu = el.querySelector<HTMLElement>('#lang-menu');
          const langBtn = el.querySelector<HTMLElement>('#lang-btn');
          if (langMenu && !langMenu.hidden) langMenu.hidden = true;
          if (langBtn && langBtn.getAttribute('aria-expanded') !== 'false') {
            langBtn.setAttribute('aria-expanded', 'false');
          }
        }
      }

      foldedSpecs = folded;
      const hasActive = folded.some(({ spec, el }) => isCandidateActive(spec, el));
      const nextActive = hasActive ? 'true' : 'false';
      if (more.dataset.hasActive !== nextActive) more.dataset.hasActive = nextActive;
      const nextHidden = folded.length === 0;
      if (more.hidden !== nextHidden) more.hidden = nextHidden;

      if (menu) {
        if (more.hidden) {
          close(false);
        } else {
          const sig = computeMenuSignature(folded);
          if (sig !== lastMenuSignature) {
            const focused = Math.max(0, visibleButtons().indexOf(doc.activeElement as HTMLButtonElement));
            open(focused);
          } else {
            placeMenu();
          }
        }
      }
    } finally {
      fitting = false;
    }
  };

  const scheduleFit = () => {
    if (disposed || fitting || fitQueued) return;
    fitQueued = true;
    const run = () => {
      fitQueued = false;
      fit();
    };
    if (typeof win.requestAnimationFrame === 'function') win.requestAnimationFrame(run);
    else Promise.resolve().then(run);
  };

  more.addEventListener('click', (event) => {
    event.stopPropagation();
    if (menu) close(true);
    else open(0);
  }, { signal });

  const onOutside = (event: Event) => {
    if (!menu) return;
    const target = event.target as Node | null;
    if (target && (menu.contains(target) || more.contains(target))) return;
    close(false);
  };

  doc.addEventListener('pointerdown', onOutside, { capture: true, signal });
  doc.addEventListener('focusin', onOutside, { signal });
  doc.addEventListener('keydown', (event) => {
    if (!menu || event.isComposing) return;
    if (event.key === 'Escape') {
      event.preventDefault();
      event.stopPropagation();
      close(true);
    } else if (event.key === 'Tab') {
      close(false);
    }
  }, { capture: true, signal });
  win.addEventListener('blur', () => close(false), { signal });
  win.addEventListener('resize', () => {
    fit();
    if (menu) placeMenu();
  }, { signal });

  const ResizeObs = (win as typeof window & { ResizeObserver?: typeof ResizeObserver }).ResizeObserver
    ?? (typeof ResizeObserver === 'function' ? ResizeObserver : undefined);
  const ro = ResizeObs ? new ResizeObs(() => fit()) : undefined;
  ro?.observe(primary);

  const MutationObs = (win as typeof window & { MutationObserver?: typeof MutationObserver }).MutationObserver
    ?? (typeof MutationObserver === 'function' ? MutationObserver : undefined);
  const mo = MutationObs
    ? new MutationObs((records) => {
        if (fitting) return;
        for (const rec of records) {
          if (rec.target === more) continue;
          scheduleFit();
          return;
        }
      })
    : undefined;
  mo?.observe(primary, {
    childList: true,
    subtree: true,
    attributes: true,
    attributeFilter: ['hidden', 'disabled', 'aria-pressed', 'aria-label', 'title', 'class'],
  });

  void doc.fonts?.ready?.then(() => { if (!disposed) fit(); });
  fit();

  const dispose = () => {
    if (disposed) return;
    disposed = true;
    close(false);
    listeners.abort();
    ro?.disconnect();
    mo?.disconnect();
  };

  return { fit, close, dispose };
}
