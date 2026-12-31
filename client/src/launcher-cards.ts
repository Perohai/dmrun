import { type LauncherHostAdapter } from './launcher-core.js';
import { type UnifiedStation } from './launcher-stations.js';
import { type CopyKey } from './launcher-copy.js';
import { ICONS } from './launcher-icons.js';

export interface CardContext {
  doc: Document;
  adapter: LauncherHostAdapter;
  t: (key: CopyKey) => string;
  formatPlayersCount: (count: number) => string;
  makePill: (text: string, variant?: string) => HTMLElement;
  setIcon: (element: HTMLElement, svg: string) => void;
  openAuthModal: (address: string) => void;
  launch: (opts: Parameters<LauncherHostAdapter['launchGame']>[0], refresh?: string) => void;
  select: (station: UnifiedStation, pin: boolean) => void;
  isLaunching?: (station: UnifiedStation) => boolean;
}

const rendered = new WeakMap<HTMLElement, string>();

// Keep buttons attached on unrelated probes. Move cards only if the
// sort order changed.
export function syncStationCards(
  parent: HTMLElement, stations: readonly UnifiedStation[], selected: string, view: CardContext,
): void {
  const existing = new Map(Array.from(parent.children, el => el as HTMLElement)
    .filter(el => el.dataset.stationKey).map(el => [el.dataset.stationKey!, el]));
  const active = view.doc.activeElement;
  let restore: HTMLElement | undefined;
  let cursor = parent.firstElementChild;
  for (const st of stations) {
    const key = st.httpBase || st.address;
    const old = existing.get(key);
    existing.delete(key);
    const signature = JSON.stringify([
      st.name, st.address, st.webUrl, st.description, st.isFavorite, st.online, st.closedEndpoint, st.closedLabel,
      st.players, st.maxPlayers, st.rttMs, st.codebase, st.language, st.signedIn, st.ssoLabel, st.pubkeyAuth, st.hasOwnAuth, st.isByondHub, st.isAdult, st.tags,
    ]);
    let card = old;
    if (!card || rendered.get(card) !== signature) {
      card = buildStationCard(view, st);
      card.dataset.stationKey = key;
      rendered.set(card, signature);
      if (old === cursor) cursor = old.nextElementSibling;
      old?.remove();
    }
    if (old && active && old.contains(active)) {
      const index = Array.from(old.querySelectorAll('button')).findIndex(button => button === active);
      restore = index < 0 ? card : card.querySelectorAll('button')[index];
    }
    const current = key === selected;
    card.classList.toggle('selected', current);
    if (current) card.setAttribute('aria-current', 'true');
    else card.removeAttribute('aria-current');
    if (view.adapter.mode === 'native') {
      const playBtn = card.querySelector<HTMLButtonElement>('[data-station-action="play-native"]');
      if (playBtn && !st.closedEndpoint) {
        const launching = view.isLaunching?.(st) ?? false;
        playBtn.textContent = view.t(launching ? 'launching' : 'play');
        playBtn.classList.toggle('is-launching', launching);
        playBtn.dataset.launching = launching ? 'true' : 'false';
        if (launching) playBtn.setAttribute('aria-busy', 'true');
        else playBtn.removeAttribute('aria-busy');
      }
    }
    if (card !== cursor) parent.insertBefore(card, cursor);
    cursor = card.nextElementSibling;
  }
  for (const removed of existing.values()) removed.remove();
  if (restore && restore !== view.doc.activeElement) restore.focus({ preventScroll: true });
}

export function buildStationCard(view: CardContext, st: UnifiedStation): HTMLElement {
  const card = view.doc.createElement('article');
  card.className = 'dm-station-card';
  card.addEventListener('click', (e) => {
    const target = e.target as Element | null;
    if (target?.closest('button, a, input, select, textarea')) return;
    const sel = view.doc.defaultView?.getSelection?.();
    if (sel && !sel.isCollapsed) return;
    view.select(st, true);
  });

  const head = view.doc.createElement('div');
  head.className = 'dm-station-head';
  const titleWrap = view.doc.createElement('div');
  titleWrap.className = 'dm-station-title-wrap';
  const nameRow = view.doc.createElement('div');
  nameRow.className = 'dm-station-name';
  const dot = view.doc.createElement('span');
  dot.className = `dm-status-dot ${st.online === true ? 'online' : st.online === false ? 'offline' : ''}`;
  const nameTxt = view.doc.createElement('span');
  nameTxt.textContent = st.name;
  nameRow.append(dot, nameTxt);
  dot.setAttribute('role', 'img');
  dot.setAttribute('aria-label', view.t(st.closedLabel ?? (st.online === true ? 'online' : st.online === false ? 'offline' : 'unknownStatus')));
  const addrTxt = view.doc.createElement('div');
  addrTxt.className = 'dm-station-addr';
  addrTxt.textContent = st.address;
  titleWrap.append(nameRow, addrTxt);

  const favBtn = view.doc.createElement('button');
  favBtn.type = 'button';
  favBtn.className = 'icon-btn';
  const favTip = view.t(st.isFavorite ? 'favoriteRemove' : 'favoriteAdd');
  favBtn.title = favTip;
  favBtn.setAttribute('aria-pressed', String(st.isFavorite));
  favBtn.setAttribute('aria-label', favTip);
  view.setIcon(favBtn, st.isFavorite ? ICONS.starFill : ICONS.star);
  favBtn.addEventListener('click', () => {
    if (st.isFavorite) view.adapter.removeFavorite(st.address);
    else view.adapter.saveFavorite({ name: st.name, address: st.address, description: st.description });
  });
  head.append(titleWrap, favBtn);

  const desc = view.doc.createElement('p');
  desc.className = 'dm-station-desc';
  desc.textContent = st.description || '—';

  const tags = view.doc.createElement('div');
  tags.className = 'dm-station-tags';
  if (st.isByondHub) tags.append(view.makePill(view.t('byondHubBadge'), 'byond'));
  if (st.isAdult) tags.append(view.makePill(view.t('adultBadge'), 'adult'));
  if (st.codebase) tags.append(view.makePill(st.codebase));
  if (st.language) tags.append(view.makePill(st.language));
  if (st.signedIn) tags.append(view.makePill(view.t('signedIn'), 'ok'));
  else if (st.ssoLabel) tags.append(view.makePill(`SSO · ${st.ssoLabel}`, 'accent'));
  else if (st.pubkeyAuth) tags.append(view.makePill('Ed25519', 'accent'));
  for (const tag of st.tags.slice(0, 3)) {
    tags.append(view.makePill(tag));
  }

  const foot = view.doc.createElement('div');
  foot.className = 'dm-station-foot';
  const stats = view.doc.createElement('div');
  stats.className = 'dm-station-stats';
  const statBits: string[] = st.closedLabel ? [view.t(st.closedLabel)] : [];
  if (st.players !== null) statBits.push(st.maxPlayers ? `${st.players} / ${st.maxPlayers}` : view.formatPlayersCount(st.players));
  if (st.rttMs !== null) statBits.push(`${Math.round(st.rttMs)} ms`);
  stats.textContent = statBits.join(' · ') || view.t(st.online === true ? 'online' : st.online === false ? 'offline' : 'unknownStatus');

  const btns = view.doc.createElement('div');
  btns.className = 'dm-station-btns';
  if (view.adapter.mode === 'native') {
    if (st.hasOwnAuth) {
      const authB = view.doc.createElement('button');
      authB.type = 'button';
      authB.className = 'dm-btn dm-btn-sm';
      authB.textContent = view.t('auth');
      authB.addEventListener('click', () => view.openAuthModal(st.httpBase));
      btns.append(authB);
    }
    const playB = view.doc.createElement('button');
    playB.type = 'button';
    playB.dataset.stationAction = 'play-native';
    playB.dataset.stationAddress = st.httpBase || st.address;
    playB.dataset.closedEndpoint = st.closedEndpoint ? 'true' : 'false';
    playB.className = 'dm-btn dm-btn-primary dm-btn-sm';
    const launching = !st.closedEndpoint && (view.isLaunching?.(st) ?? false);
    playB.textContent = view.t(st.closedEndpoint ? 'refresh' : launching ? 'launching' : 'play');
    playB.classList.toggle('is-launching', launching);
    playB.dataset.launching = launching ? 'true' : 'false';
    if (launching) playB.setAttribute('aria-busy', 'true');
    playB.addEventListener('click', () => {
      view.select(st, false);
      view.launch({ address: st.address, title: st.name }, st.closedEndpoint);
    });
    btns.append(playB);
  } else if (st.isByondHub && !st.webUrl) {
    const note = view.doc.createElement('span');
    note.className = 'dm-byond-desktop-note';
    note.textContent = view.t('byondDesktopRequired');

    const nativeB = view.doc.createElement('button');
    nativeB.type = 'button';
    nativeB.dataset.stationAction = 'launch-native';
    nativeB.className = 'dm-btn dm-btn-primary dm-btn-sm';
    nativeB.textContent = view.t('launchNative');
    nativeB.title = view.t('byondDesktopRequired');
    nativeB.addEventListener('click', () => {
      view.select(st, false);
      view.launch({ address: st.address, title: st.name, viaProtocol: true });
    });
    btns.append(note, nativeB);
  } else {
    const webB = view.doc.createElement('button');
    webB.type = 'button';
    webB.dataset.stationAction = 'play-web';
    webB.className = 'dm-btn dm-btn-primary dm-btn-sm';
    webB.textContent = view.t(st.closedEndpoint ? 'refresh' : 'playBrowser');
    if (!st.webUrl && !st.closedEndpoint) {
      webB.disabled = true;
      webB.title = view.t('playBrowserDisabled');
    }
    webB.addEventListener('click', () => {
      if (!st.webUrl && !st.closedEndpoint) return;
      view.select(st, false);
      view.launch({ address: st.address, webUrl: st.webUrl, title: st.name }, st.closedEndpoint);
    });

    const nativeB = view.doc.createElement('button');
    nativeB.type = 'button';
    nativeB.dataset.stationAction = 'launch-native';
    nativeB.className = 'dm-btn dm-btn-sm';
    nativeB.textContent = view.t('launchNative');
    nativeB.disabled = !!st.closedEndpoint;
    nativeB.title = view.t(st.closedLabel ?? 'launchNativeTip');
    nativeB.addEventListener('click', () => {
      view.select(st, false);
      view.launch({ address: st.address, title: st.name, viaProtocol: true }, st.closedEndpoint);
    });
    btns.append(webB, nativeB);
  }
  foot.append(stats, btns);

  card.append(head, desc, tags, foot);
  return card;
}
