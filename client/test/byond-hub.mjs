import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { JSDOM } from 'jsdom';
import {
  LauncherApp,
  WebLauncherAdapter,
  usableStationAddress,
} from '../dist/launcher-app.js';
import { ByondAdOverlay, BYOND_MEMBERSHIP_URL } from '../dist/byond-ad-overlay.js';
import { NativeShell } from '../dist/native-shell.js';
import { SettingsOverlay } from '../dist/settings-overlay.js';

const testDir = dirname(fileURLToPath(import.meta.url));
const clientDir = resolve(testDir, '..');
const shellHtml = readFileSync(resolve(clientDir, 'src/native-shell.html'), 'utf8');

function setupLauncherDom(t) {
  globalThis.__DMRUN_LAUNCHER_NO_AUTO_BOOT__ = true;
  const dom = new JSDOM(
    '<!doctype html><html lang="zh-Hans" data-theme="dark" data-style="flat"><body><div id="mount"></div><div id="settings"></div></body></html>',
    { url: 'https://dmrun.org/', pretendToBeVisual: true },
  );
  const { window } = dom;
  const { document } = window;
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    const el = origCreate(tag, opts);
    if (String(tag).toLowerCase() === 'canvas') {
      el.getContext = () => ({
        clearRect: () => {},
        beginPath: () => {},
        moveTo: () => {},
        lineTo: () => {},
        stroke: () => {},
        strokeStyle: '',
        lineWidth: 1,
      });
    }
    return el;
  };
  const saved = [];
  for (const [k, v] of Object.entries({
    window,
    document,
    HTMLElement: window.HTMLElement,
    Element: window.Element,
    KeyboardEvent: window.KeyboardEvent,
    MouseEvent: window.MouseEvent,
    Event: window.Event,
    AbortController: window.AbortController,
    localStorage: window.localStorage,
  })) {
    saved.push([k, Object.getOwnPropertyDescriptor(globalThis, k)]);
    Object.defineProperty(globalThis, k, { configurable: true, writable: true, value: v });
  }
  t.after(() => {
    dom.window.close();
    for (const [k, desc] of saved.reverse()) {
      if (desc) Object.defineProperty(globalThis, k, desc);
      else delete globalThis[k];
    }
  });
  return { dom, window, document };
}

function makeFakeAdapter(mode = 'native') {
  const calls = {
    launchGame: [],
    openExternal: [],
    byondHubLogin: [],
    byondHubLogout: 0,
    byondHubRefreshMember: 0,
    refreshDirectory: [],
  };
  const adapter = {
    mode,
    launchGame: (opts) => calls.launchGame.push(opts),
    probeServer: () => {},
    refreshDirectory: (mirror) => calls.refreshDirectory.push(mirror),
    saveFavorite: () => {},
    removeFavorite: () => {},
    startSso: () => {},
    cancelSso: () => {},
    logoutSso: () => {},
    submitAuth: () => {},
    byondHubLogin: (creds) => calls.byondHubLogin.push(creds),
    byondHubLogout: () => { calls.byondHubLogout += 1; },
    byondHubRefreshMember: () => { calls.byondHubRefreshMember += 1; },
    scanLocal: () => {},
    runLocalDme: () => {},
    stopLocalDme: () => {},
    openStudio: () => {},
    refreshStudio: () => {},
    openExternal: (url) => calls.openExternal.push(url),
    checkUpdate: () => {},
    installUpdate: () => {},
  };
  return { adapter, calls };
}

const SAMPLE_SERVERS = [
  {
    id: 'dmrun-1',
    name: 'TianGuan13',
    address: 'https://play.dmrun.org',
    web_url: 'https://play.dmrun.org',
    players: 42,
    online: true,
    description: 'DMRun flagship server',
  },
  {
    id: 'dmrun-adult',
    name: 'Nightclub [18+]',
    address: 'https://adult.dmrun.org',
    web_url: 'https://adult.dmrun.org',
    players: 99,
    online: true,
    description: '18+ adult RP server',
    tags: ['18+'],
  },
  {
    id: 'byond_hub:12345',
    name: '/tg/station Sybil',
    address: 'byond://BYOND.world.12345',
    web_url: null,
    players: 88,
    online: true,
    description: 'Classic BYOND Hub SS13 world',
    auth_mode: 'byond',
    source: 'byond_hub',
    world_id: '12345',
    hub_path: 'Exadv1/SpaceStation13',
  },
  {
    id: 'byond_hub:613355885',
    name: 'Ratwood Keep 2.0',
    address: 'byond://BYOND.world.613355885',
    web_url: null,
    players: 140,
    online: true,
    description: '18+ anthro-friendly medieval RP',
    auth_mode: 'byond',
    source: 'byond_hub',
    world_id: '613355885',
    hub_path: 'Exadv1/SpaceStation13',
    adult: true,
  },
];

test('usableStationAddress accepts byond://host:port and byond://BYOND.world.<id> and rejects invalid targets', () => {
  assert.equal(usableStationAddress('byond://BYOND.world.12345'), true);
  assert.equal(usableStationAddress('byond://game.example.com:6666'), true);
  assert.equal(usableStationAddress('byond://BYOND.world.notanumber'), false);
  assert.equal(usableStationAddress('javascript:alert(1)'), false);
});

test('LauncherApp BYOND Hub tab filters stations, shows BYOND Hub badge, and distinguishes native direct play vs web deep-link', (t) => {
  const { document } = setupLauncherDom(t);
  const { adapter, calls } = makeFakeAdapter('native');
  const app = new LauncherApp({
    doc: document,
    mount: document.getElementById('mount'),
    adapter,
    locale: 'zh-Hans',
    heroRotateIntervalMs: 0,
    heroBannerRotateIntervalMs: 0,
  });
  t.after(() => app.dispose());
  app.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
    byondAccount: { loggedIn: false, key: null, ckey: null, isMember: false },
  });
  app.selectTab('sites');

  // Default "all" view hides BOTH BYOND Hub servers and 18+ servers — AND Hero Stage/Carousel excludes them too!
  let cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 1);
  assert.match(cards[0].textContent, /TianGuan13/);
  const heroHeadline = document.querySelector('#dm-home-hero .dm-hero-headline');
  assert.ok(heroHeadline);
  assert.match(heroHeadline.textContent, /TianGuan13/, 'Hero Stage must exclude higher-pop 18+ and BYOND Hub servers');
  assert.equal(document.querySelectorAll('#dm-home-hero .dm-hero-dot').length, 0, 'Hero carousel must not rotate into 18+ or BYOND Hub servers');

  // Directory filter also excludes BYOND Hub & 18+ servers by default.
  document.getElementById('dm-sites-filter-directory').click();
  cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 1);
  assert.match(cards[0].textContent, /TianGuan13/);

  // Toggling Show 18+ ON reveals 18+ DMRun server with 18+ badge (while STILL hiding BYOND Hub and keeping Hero Carousel clean).
  const adultToggle = document.getElementById('dm-sites-show-adult');
  assert.equal(adultToggle.getAttribute('aria-pressed'), 'false');
  adultToggle.click();
  assert.equal(adultToggle.getAttribute('aria-pressed'), 'true');
  cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 2);
  assert.ok(cards.some((c) => /Nightclub/.test(c.textContent) && c.querySelector('.dm-pill.adult')));
  assert.equal(document.querySelectorAll('#dm-home-hero .dm-hero-dot').length, 0, 'Hero carousel must never rotate into 18+ servers');

  // Turn Show 18+ back OFF before testing BYOND Hub tab.
  adultToggle.click();
  assert.equal(adultToggle.getAttribute('aria-pressed'), 'false');

  // BYOND Hub filter shows ONLY non-18+ BYOND Hub servers by default + BYOND Hub badge + account bar.
  document.getElementById('dm-sites-filter-byond').click();
  cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 1);
  assert.match(cards[0].textContent, /Sybil/);
  assert.ok(cards[0].querySelector('.dm-pill.byond'), 'expected BYOND Hub pill badge');
  assert.ok(document.getElementById('dm-byond-account-bar'), 'expected BYOND account bar in BYOND Hub view');

  // Toggling Show 18+ ON while in BYOND Hub tab reveals 18+ BYOND Hub servers with both badges.
  document.getElementById('dm-sites-show-adult').click();
  cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 2);
  assert.ok(cards.some((c) => /Ratwood/.test(c.textContent) && c.querySelector('.dm-pill.adult') && c.querySelector('.dm-pill.byond')));
  document.getElementById('dm-sites-show-adult').click();
  cards = [...document.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cards.length, 1);

  // Native mode clicking Join launches byond:// directly via adapter.launchGame.
  const joinBtn = cards[0].querySelector('.dm-btn-primary');
  assert.ok(joinBtn);
  joinBtn.click();
  assert.equal(calls.launchGame.length, 1);
  assert.equal(calls.launchGame[0].address, 'byond://BYOND.world.12345');

  // Web mode renders desktop-client-required note and launches viaProtocol=true on click.
  const { adapter: webAdapter, calls: webCalls } = makeFakeAdapter('web');
  const webMount = document.createElement('div');
  document.body.append(webMount);
  const webApp = new LauncherApp({
    doc: document,
    mount: webMount,
    adapter: webAdapter,
    locale: 'zh-Hans',
    heroRotateIntervalMs: 0,
    heroBannerRotateIntervalMs: 0,
  });
  t.after(() => webApp.dispose());
  webApp.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
  });
  webApp.selectTab('sites');
  webMount.querySelector('#dm-sites-filter-byond').click();
  const webCard = webMount.querySelector('#dm-sites-grid-host .dm-station-card');
  assert.ok(webCard.querySelector('.dm-byond-desktop-note'), 'expected desktop-required note on web BYOND Hub card');
  assert.match(webCard.textContent, /桌面客户端/);
  webCard.querySelector('.dm-btn-primary').click();
  assert.equal(webCalls.launchGame.length, 1);
  assert.equal(webCalls.launchGame[0].address, 'byond://BYOND.world.12345');
  assert.equal(webCalls.launchGame[0].viaProtocol, true);
  assert.equal(webMount.querySelector('#dm-byond-login-open'), null, 'web mode must not show native BYOND login button');

  // China mirror (adultServersBlocked=true) completely hides the Show 18+ toggle and blocks 18+ servers.
  webApp.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
    adultServersBlocked: true,
  });
  assert.equal(webMount.querySelector('#dm-sites-show-adult'), null, 'China mirror must hide Show 18+ toggle completely');
  const cnCards = [...webMount.querySelectorAll('#dm-sites-grid-host .dm-station-card')];
  assert.equal(cnCards.length, 1);
  assert.match(cnCards[0].textContent, /Sybil/);
});

test('LauncherApp BYOND account bar & login modal cover guest, non-member, member, error feedback, and logout', (t) => {
  const { document, window } = setupLauncherDom(t);
  const { adapter, calls } = makeFakeAdapter('native');
  const app = new LauncherApp({
    doc: document,
    mount: document.getElementById('mount'),
    adapter,
    locale: 'en',
    heroRotateIntervalMs: 0,
    heroBannerRotateIntervalMs: 0,
  });
  t.after(() => app.dispose());
  app.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
    byondAccount: { loggedIn: false, key: null, ckey: null, isMember: false },
  });
  app.selectTab('sites');
  document.getElementById('dm-sites-filter-byond').click();

  // Guest state + login modal validation + submission.
  assert.match(document.getElementById('dm-byond-account-status').textContent, /Guest/i);
  document.getElementById('dm-byond-login-open').click();
  assert.ok(document.getElementById('dm-byond-login-modal'));

  // Empty submit shows inline validation error without calling adapter.
  document.querySelector('#dm-byond-login-modal form').dispatchEvent(
    new window.Event('submit', { bubbles: true, cancelable: true }),
  );
  assert.ok(document.getElementById('dm-byond-login-error'));
  assert.equal(calls.byondHubLogin.length, 0);

  // Fill key & password and submit.
  const keyIn = document.getElementById('dm-byond-login-key');
  const pwIn = document.getElementById('dm-byond-login-password');
  keyIn.value = 'SpaceCadet';
  keyIn.dispatchEvent(new window.Event('input', { bubbles: true }));
  pwIn.value = 'super-secret';
  document.querySelector('#dm-byond-login-modal form').dispatchEvent(
    new window.Event('submit', { bubbles: true, cancelable: true }),
  );
  assert.deepEqual(calls.byondHubLogin, [{ key: 'SpaceCadet', password: 'super-secret' }]);

  // Backend error feedback shows error in modal.
  app.applyAuthFeedback({ address: 'byond://hub', message: 'Invalid BYOND credentials', isError: true });
  assert.match(document.getElementById('dm-byond-login-error').textContent, /Invalid BYOND credentials/);

  // Logged-in Non-Member state closes modal and shows Become a Member + Refresh + Sign Out.
  app.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
    byondAccount: { loggedIn: true, key: 'SpaceCadet', ckey: 'spacecadet', isMember: false },
  });
  assert.equal(document.getElementById('dm-byond-login-modal'), null);
  assert.match(document.getElementById('dm-byond-account-status').textContent, /SpaceCadet/);
  document.getElementById('dm-byond-become-member').click();
  assert.deepEqual(calls.openExternal, [BYOND_MEMBERSHIP_URL]);
  document.getElementById('dm-byond-refresh-member').click();
  assert.equal(calls.byondHubRefreshMember, 1);
  document.getElementById('dm-byond-logout').click();
  assert.equal(calls.byondHubLogout, 1);

  // Logged-in BYOND Member state shows Member badge and omits Become a Member CTA.
  app.applyLauncherState({
    directory: { loading: false, servers: SAMPLE_SERVERS, discoveredMirrors: [] },
    byondAccount: { loggedIn: true, key: 'SpaceCadet', ckey: 'spacecadet', isMember: true },
  });
  assert.equal(document.getElementById('dm-byond-become-member'), null);
  assert.match(document.getElementById('dm-byond-account-bar').textContent, /Member/);
});

test('WebLauncherAdapter fetches /api/v1/byond-hub, merges BYOND Hub entries, and launches via dmrun:// deep-link', async (t) => {
  setupLauncherDom(t);
  const requestedUrls = [];
  const openedUrls = [];
  const fetchImpl = async (url) => {
    const s = String(url);
    requestedUrls.push(s);
    if (s.includes('/api/v1/byond-hub')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          hub: 'Exadv1/SpaceStation13',
          fetched_at_ms: 1700000000000,
          stale: false,
          count: 1,
          servers: [
            {
              id: 'byond_hub:991122',
              world_id: '991122',
              name: 'Paradise Station',
              description: 'Medium RP SS13',
              address: 'byond://BYOND.world.991122',
              players: 73,
              guests: 2,
              status: 'Live',
              hub_path: 'Exadv1/SpaceStation13',
              source: 'byond_hub',
            },
          ],
        }),
      };
    }
    if (s.includes('/api/v1/servers')) {
      return {
        ok: true,
        status: 200,
        json: async () => ({
          servers: [
            { id: 's1', name: 'DMRun Main', address: 'https://play.dmrun.org', players: 12, online: true },
          ],
        }),
      };
    }
    return { ok: false, status: 404, json: async () => ({}) };
  };

  const adapter = new WebLauncherAdapter({
    fetchImpl,
    openUrl: (u) => openedUrls.push(u),
    defaultMirrors: ['https://hub.dmrun.org'],
    hubOrigin: 'https://hub.dmrun.org',
  });
  let latestState = null;
  const origApply = LauncherApp.prototype.applyLauncherState;
  const app = new LauncherApp({
    doc: document,
    mount: document.getElementById('mount'),
    adapter,
    locale: 'en',
    heroRotateIntervalMs: 0,
    heroBannerRotateIntervalMs: 0,
  });
  app.applyLauncherState = (st) => {
    latestState = st;
    origApply.call(app, st);
  };
  await adapter.initialize(app);
  t.after(() => {
    app.dispose();
    adapter.dispose();
  });

  // Wait briefly for the parallel non-fatal /api/v1/byond-hub fetch to settle.
  for (let i = 0; i < 20; i++) {
    if (latestState?.directory?.servers?.some((s) => s.source === 'byond_hub')) break;
    await new Promise((r) => setTimeout(r, 10));
  }

  assert.ok(requestedUrls.some((u) => u.includes('/api/v1/byond-hub')));
  const byondEntry = latestState.directory.servers.find((s) => s.source === 'byond_hub');
  assert.ok(byondEntry, 'expected merged BYOND Hub entry');
  assert.equal(byondEntry.address, 'byond://BYOND.world.991122');
  assert.equal(byondEntry.authMode, 'byond');
  assert.equal(byondEntry.webUrl, null);
  assert.equal(byondEntry.players, 73);

  // Launching a BYOND Hub server in Web mode emits a dmrun://connect?url=byond://... deep-link.
  adapter.launchGame({ address: 'byond://BYOND.world.991122', title: 'Paradise Station', viaProtocol: true });
  assert.equal(openedUrls.length, 1);
  assert.match(openedUrls[0], /^dmrun:\/\/connect\?url=byond%3A%2F%2FBYOND\.world\.991122/i);
});

test('ByondAdOverlay enforces strict sandbox without allow-same-origin, ticks progress, emits byond_ad_done once, and cleans up on hide', (t) => {
  const { document } = setupLauncherDom(t);
  let adDoneCount = 0;
  const externalOpened = [];
  const overlay = new ByondAdOverlay({
    doc: document,
    getLocale: () => 'en',
    onAdDone: () => { adDoneCount += 1; },
    onOpenExternal: (u) => externalOpened.push(u),
  });
  t.after(() => overlay.dispose());

  // Non-HTTPS URL must NEVER be loaded into iframe.src.
  overlay.handleEvent({
    t: 'byond_ad',
    action: 'show',
    url: 'javascript:alert(1)',
    duration_secs: 15,
    remaining_secs: 15,
    loaded: 0,
    total: 10,
  });
  const modal = document.getElementById('byond-ad-modal');
  assert.ok(modal && !modal.hidden);
  const iframe = modal.querySelector('iframe[name="dmrun-byond-ad"]');
  assert.ok(iframe);
  const sandbox = iframe.getAttribute('sandbox') || '';
  assert.ok(sandbox.includes('allow-scripts'));
  assert.ok(sandbox.includes('allow-popups'));
  assert.ok(sandbox.includes('allow-popups-to-escape-sandbox'));
  assert.ok(!sandbox.includes('allow-same-origin'), 'ad iframe MUST NOT grant allow-same-origin');
  assert.equal(iframe.getAttribute('referrerpolicy'), 'no-referrer');
  assert.equal(iframe.src, 'about:blank');

  // Valid HTTPS URL loads cleanly and progress updates countdown + preload bar.
  overlay.handleEvent({
    type: 'byond_ad',
    action: 'show',
    url: 'https://www.byond.com/rsc/gamesplash.html',
    duration_secs: 15,
    remaining_secs: 5,
    loaded: 2,
    total: 10,
  });
  assert.equal(iframe.src, 'https://www.byond.com/rsc/gamesplash.html');
  assert.match(modal.querySelector('.byond-ad-progress-label').textContent, /2 \/ 10/);

  overlay.handleEvent({
    t: 'byond_ad',
    action: 'progress',
    remaining_secs: 0,
    loaded: 10,
    total: 10,
    resources_done: true,
  });
  assert.equal(adDoneCount, 1);

  // Subsequent 0s progress must NOT emit duplicate byond_ad_done.
  overlay.handleEvent({ t: 'byond_ad', action: 'progress', remaining_secs: 0, loaded: 10, total: 10 });
  assert.equal(adDoneCount, 1);

  // Membership link calls onOpenExternal.
  modal.querySelector('.byond-ad-member-link').click();
  assert.deepEqual(externalOpened, [BYOND_MEMBERSHIP_URL]);

  // Hide resets iframe.src to about:blank and removes modal.
  overlay.handleEvent({ t: 'byond_ad', action: 'hide' });
  assert.equal(overlay.isVisible, false);
  assert.equal(iframe.src, 'about:blank');
  assert.equal(document.getElementById('byond-ad-modal'), null);
});

test('NativeShell routes byond_ad show/progress/hide, sends byond_ad_done, and dismisses modal on disconnect', (t) => {
  globalThis.__DMRUN_NATIVE_SHELL_NO_AUTO_BOOT__ = true;
  globalThis.__DMRUN_LAUNCHER_NO_AUTO_BOOT__ = true;
  const cleanHtml = shellHtml
    .replace(/<link\b[^>]*rel="stylesheet"[^>]*>/gi, '')
    .replace(/<script\b[^>]*src="[^"]*"[^>]*><\/script>/gi, '');
  const dom = new JSDOM(cleanHtml, {
    url: 'http://127.0.0.1:43123/native-shell.html?token=testtok123',
    pretendToBeVisual: true,
  });
  const { window } = dom;
  const { document } = window;
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    const el = origCreate(tag, opts);
    if (String(tag).toLowerCase() === 'canvas') {
      el.getContext = () => ({
        canvas: el,
        clearRect: () => {},
        save: () => {},
        restore: () => {},
        translate: () => {},
        transform: () => {},
        setTransform: () => {},
        beginPath: () => {},
        moveTo: () => {},
        lineTo: () => {},
        stroke: () => {},
        rect: () => {},
        clip: () => {},
        drawImage: () => {},
        getImageData: (_x, _y, w, h) => ({ data: new Uint8ClampedArray(Math.max(1, w * h * 4)) }),
        putImageData: () => {},
      });
      el.toDataURL = () => 'data:image/png;base64,iVBORw0KGgo=';
    }
    return el;
  };
  class MockResizeObserver {
    observe() {}
    disconnect() {}
  }
  const saved = [];
  for (const [k, v] of Object.entries({
    window,
    document,
    Element: window.Element,
    HTMLElement: window.HTMLElement,
    HTMLInputElement: window.HTMLInputElement,
    HTMLButtonElement: window.HTMLButtonElement,
    HTMLIFrameElement: window.HTMLIFrameElement,
    HTMLCanvasElement: window.HTMLCanvasElement,
    HTMLMediaElement: window.HTMLMediaElement,
    Node: window.Node,
    Event: window.Event,
    CustomEvent: window.CustomEvent,
    AbortController: window.AbortController,
    AbortSignal: window.AbortSignal,
    KeyboardEvent: window.KeyboardEvent,
    MouseEvent: window.MouseEvent,
    MessageEvent: window.MessageEvent,
    localStorage: window.localStorage,
    sessionStorage: window.sessionStorage,
    location: window.location,
    ResizeObserver: MockResizeObserver,
    requestAnimationFrame: (fn) => setTimeout(() => fn(performance.now()), 0),
    cancelAnimationFrame: (id) => clearTimeout(id),
    getComputedStyle: window.getComputedStyle.bind(window),
  })) {
    saved.push([k, Object.getOwnPropertyDescriptor(globalThis, k)]);
    Object.defineProperty(globalThis, k, { configurable: true, writable: true, value: v });
  }
  const sent = [];
  const shell = new NativeShell({ doc: document, send: (msg) => sent.push(msg), autoConnect: false });
  t.after(() => {
    shell.dispose();
    dom.window.close();
    for (const [k, desc] of saved.reverse()) {
      if (desc) Object.defineProperty(globalThis, k, desc);
      else delete globalThis[k];
    }
  });

  // Receive byond_ad show -> opens #byond-ad-modal.
  shell.handleHostMessage({
    t: 'byond_ad',
    action: 'show',
    url: 'https://www.byond.com/rsc/gamesplash.html',
    duration_secs: 15,
    remaining_secs: 3,
    loaded: 1,
    total: 5,
  });
  assert.ok(document.getElementById('byond-ad-modal'));

  // Progress hitting 0 emits { t: 'byond_ad_done' } to Rust host.
  shell.handleHostMessage({
    t: 'byond_ad',
    action: 'progress',
    remaining_secs: 0,
    loaded: 5,
    total: 5,
    resources_done: true,
  });
  assert.ok(sent.some((m) => m.t === 'byond_ad_done'), 'expected byond_ad_done packet sent to host');

  // Disconnect / session reset MUST dismiss #byond-ad-modal so it never gets stuck.
  shell.handleHostMessage({ t: 'native_disconnected', reason: 'Server closed' });
  assert.equal(document.getElementById('byond-ad-modal'), null);

  // Returning to launcher mode also dismisses #byond-ad-modal.
  shell.handleHostMessage({
    t: 'byond_ad',
    action: 'show',
    url: 'https://www.byond.com/rsc/gamesplash.html',
    duration_secs: 15,
    remaining_secs: 10,
  });
  assert.ok(document.getElementById('byond-ad-modal'));
  shell.handleHostMessage({ t: 'native_mode', mode: 'launcher' });
  assert.equal(document.getElementById('byond-ad-modal'), null);
});

test('Mirror portal locks to its own origin, hides mirror switcher & Settings mirrors card, and ignores stale localStorage mirrors', async (t) => {
  const { document, window } = setupLauncherDom(t);
  window.localStorage.setItem(
    'dmrun-web-launcher:mirrors',
    JSON.stringify(['https://dmrun.org/api/v1/servers']),
  );

  const fetchedUrls = [];
  const adapter = new WebLauncherAdapter({
    hubOrigin: 'https://mirror.example.cn',
    storage: window.localStorage,
    fetchImpl: async (url) => {
      const s = String(url);
      fetchedUrls.push(s);
      if (s === '/launcher-presets.json') {
        return new Response(
          JSON.stringify({
            schema_version: 1,
            preset_id: 'regional-mirror',
            directoryMirrors: ['https://mirror.example.cn/api/v1/servers'],
            lock_directory_mirror: true,
            hide_adult_servers: true,
          }),
          {
            status: 200,
            headers: {
              'Content-Type': 'application/json',
              'X-DMRun-Mirror': 'cn',
            },
          },
        );
      }
      if (s === 'https://mirror.example.cn/api/v1/servers') {
        return new Response(
          JSON.stringify({
            schema_version: 1,
            adult_filtered: true,
            servers: [
              { id: 'cn-1', name: 'Safe Station', address: 'https://safe.example.cn', players: 12, online: true },
            ],
            mirrors: [
              { url: 'https://dmrun.org/api/v1/servers', region: 'global' },
            ],
          }),
          {
            status: 200,
            headers: {
              'Content-Type': 'application/json',
              'X-DMRun-Mirror': 'cn',
              'X-DMRun-Adult-Filtered': '1',
            },
          },
        );
      }
      if (s === '/api/v1/releases' || s === 'https://mirror.example.cn/api/v1/releases') {
        return new Response(
          JSON.stringify({
            schema_version: 1,
            latest: '0.1.73',
            mirrors: { cn: { label: 'CN', labelEn: 'CN', baseUrl: 'https://mirror.example.cn' } },
            artifacts: { cn: [] },
            history: [],
          }),
          { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
      }
      if (s === 'https://mirror.example.cn/api/v1/byond-hub') {
        return new Response(
          JSON.stringify({
            schema_version: 1,
            source: 'byond_hub',
            adult_filtered: true,
            servers: [
              { id: 'byond-1', name: 'Classic SS13', connect_url: 'byond://BYOND.world.1', players: 30, adult: false },
            ],
          }),
          {
            status: 200,
            headers: {
              'Content-Type': 'application/json',
              'X-DMRun-Adult-Filtered': '1',
            },
          },
        );
      }
      return new Response(JSON.stringify({ error: 'unexpected' }), { status: 404 });
    },
    openUrl: () => {},
  });

  const settings = new SettingsOverlay({
    doc: document,
    mount: document.getElementById('settings'),
    isNative: false,
    locale: 'zh-Hans',
    callbacks: {
      onUpdateSettings: () => {},
      onSetTelemetryStream: () => {},
      onSaveSsoProviders: () => {},
      onSaveDirectoryMirrors: (mirrors, restoreDefaults) => adapter.saveDirectoryMirrors(mirrors, restoreDefaults),
    },
  });
  const app = new LauncherApp({
    doc: document,
    mount: document.getElementById('mount'),
    adapter,
    settingsOverlay: settings,
    locale: 'zh-Hans',
    heroRotateIntervalMs: 0,
    heroBannerRotateIntervalMs: 0,
  });
  t.after(() => app.dispose());

  const flush = () => new Promise((r) => setTimeout(r, 25));
  await flush();
  app.selectTab('sites');
  await flush();

  // Mirror portal hides both the mirror dropdown and the 18+ toggle.
  assert.equal(document.getElementById('dm-mirror-select'), null, 'mirror site must not render mirror switcher');
  assert.equal(document.getElementById('dm-sites-show-adult'), null, 'mirror site must not render 18+ toggle');

  // Settings panel must also hide the Directory Mirrors editor when locked.
  settings.open('network');
  assert.equal(document.getElementById('dm-mirror-input'), null, 'mirror site must hide Directory Mirrors settings card');

  // Explicit attempts to switch or save dmrun.org are ignored and stay on self-origin.
  adapter.saveDirectoryMirrors(['https://dmrun.org/api/v1/servers'], false);
  adapter.refreshDirectory('https://dmrun.org/api/v1/servers');
  await flush();

  assert.ok(
    fetchedUrls.every((u) => !u.includes('dmrun.org')),
    `locked mirror must never query dmrun.org, saw: ${JSON.stringify(fetchedUrls)}`,
  );
  assert.ok(
    fetchedUrls.some((u) => u === 'https://mirror.example.cn/api/v1/servers'),
    'expected self-origin directory fetch',
  );
  assert.ok(
    fetchedUrls.some((u) => u === 'https://mirror.example.cn/api/v1/byond-hub'),
    'expected self-origin BYOND Hub fetch',
  );
});
