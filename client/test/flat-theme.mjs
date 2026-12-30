import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { JSDOM } from 'jsdom';
import { AcousticHud } from '../dist/acoustic-hud.js';
import { replayHUD } from '../dist/replay-ui.js';
import { SettingsOverlay } from '../dist/settings-overlay.js';
import { openPopOutWindow } from '../dist/window-popout.js';

const read = path => readFileSync(new URL(path, import.meta.url), 'utf8');
const css = read('../src/flat-theme.css').replace(/\/\*[\s\S]*?\*\//g, '').replace(/url\("[^"]*"\)/g, '');
const flat = ':root[data-style="flat"]';

test('every rule of the flat sheet needs the flat style on the root element', () => {
  const selectors = [...css.matchAll(/([^{};]+)\{/g)].map(([, head]) => head.trim()).filter(head => !head.startsWith('@'));
  assert.ok(selectors.length > 300);
  for (const head of selectors)
    for (const selector of splitSelectors(head)) assert.ok(selector.startsWith(flat), selector);
  assert.doesNotMatch(css, /&|@scope|@import|@keyframes/);
});

test('the flat sheet comes last in all three builds', () => {
  for (const file of ['launcher-web/style.css', 'native-shell/style.css'])
    assert.ok(read('../dist/' + file).trimEnd().endsWith(read('../src/flat-theme.css').trimEnd()), file);
  assert.match(read('../src/game-styles.ts'), /inspector, flat\]/);
});

const launcher = ' body:is([data-launcher-mode="web"], [data-native-mode="launcher"])';
for (const [theme, scope] of [['dark'], ['light'], ['dark', launcher], ['light', launcher]]) {
  test(`flat ${theme}${scope ? ' launcher' : ''} keeps text and controls legible`, () => {
    const colors = palette(theme, scope);
    const dark = theme === 'dark';
    assert.equal(colors.accent, dark ? '#8fb4ff' : '#2459bd');
    assert.equal(colors.cyan, colors.accent);
    assert.equal(colors['accent-ink'], dark ? '#10192b' : '#ffffff');
    assert.equal(colors['accent-2'], dark ? '#2b67d5' : '#2459bd');
    assert.equal(colors['accent-rgb'], dark ? '43 103 213' : '36 89 189');
    assert.equal(colors['accent-hover'], dark ? '#2459bd' : '#1d4ca5');
    assert.equal(colors['accent-strong'], colors['accent-hover']);
    if (scope && !dark) assert.equal(colors.tag, colors.accent);
    const atLeast = (ratio, color, surface) => {
      const value = contrast(colors[color] ?? color, colors[surface]);
      assert.ok(value >= ratio, `${theme} ${color} on ${surface}: ${value.toFixed(2)}`);
    };
    for (const surface of ['bg', 'bg-2', 'panel'])
      for (const text of ['fg', 'ink-2', 'muted', 'faint', 'accent', 'ok', 'warn', 'bad']) atLeast(4.5, text, surface);
    for (const surface of ['hover', 'sel', 'sel-hover', 'win-bar', 'win-strip', 'win-list', 'win-selected']) atLeast(4.5, 'fg', surface);
    for (const surface of ['hover', 'sel', 'win-bar', 'win-strip', 'win-selected']) atLeast(4.5, 'muted', surface);
    for (const surface of ['accent-2', 'accent-hover']) atLeast(4.5, '#ffffff', surface);
    atLeast(dark ? 8 : 4.5, 'accent-ink', 'accent');
    atLeast(4.5, 'accent', 'win-selected');
    atLeast(4.5, 'bg-2', 'bad');
    const dangerMatch = /:root\[data-style="flat"\]\s+\.dm-btn-danger\s*\{([^}]*)\}/.exec(css);
    assert.ok(dangerMatch, 'flat sheet must style resting .dm-btn-danger');
    const dangerBg = /background:\s*var\(--([\w-]+)\)/.exec(dangerMatch[1])?.[1] ?? 'sel';
    atLeast(4.5, 'bad', dangerBg);
    for (const surface of ['bg', 'bg-2', 'panel']) for (const control of ['edge', 'accent']) atLeast(3, control, surface);
  });
}

for (const theme of ['dark', 'light']) for (const art of ['#000000', '#ffffff']) {
  test(`flat ${theme} launcher stays legible over ${art} server art`, () => {
    const colors = palette(theme, launcher);
    const attribute = theme === 'light' ? '[data-theme="light"]' : '';
    const atLeast = (color, surface, name) => assert.ok(contrast(colors[color], surface) >= 4.5, `${color} on ${name}: ${contrast(colors[color], surface).toFixed(2)}`);
    const page = blend(colors.veil, art);
    const home = blend(css.split(`${flat}${attribute} .dm-launcher-root:has(.dm-lbody[data-tab="home"]) { --veil: `)[1].split(';')[0], art);
    for (const text of ['fg', 'ink-2', 'muted']) atLeast(text, page, 'page');
    for (const text of ['fg', 'ink-2']) atLeast(text, home, 'home');
    for (const surface of ['float', 'float-hover', 'float-selected']) {
      const card = blend(colors[surface], home);
      for (const text of ['fg', 'ink-2', 'muted', 'ok', 'bad', 'accent']) atLeast(text, card, surface);
      atLeast('tag', blend(colors['tag-bg'], card), 'tag on ' + surface);
    }
  });
}

test('all HTML entry pages statically set data-style="flat" regardless of legacy storage or query params', () => {
  const web = style => ({ 'dmrun-themeStyle': style });
  const launcher = style => ({ 'dmrun-web-launcher:themeStyle': style });
  for (const [page, stored, search] of [
    ['../index.html', web('flat'), ''],
    ['../index.html', web('default'), ''],
    ['../index.html', {}, ''],
    ['../index.html', {}, '?replay=1'],
    ['../src/launcher-web.html', launcher('"default"'), ''],
    ['../src/launcher-web.html', {}, '?style=default'],
    ['../src/launcher-web.html', {}, '?theme=light'],
    ['../src/native-shell.html', {}, ''],
  ]) {
    const { window } = new JSDOM(read(page), {
      url: 'https://game.example/' + search,
      runScripts: 'dangerously',
      beforeParse: win => { for (const [key, value] of Object.entries(stored)) win.localStorage.setItem(key, value); },
    });
    assert.equal(window.document.documentElement.dataset.style, 'flat', `${page} ${JSON.stringify(stored)} ${search}`);
    window.close();
  }
});

test('SettingsOverlay locks onto flat style with no legacy style switcher', t => {
  const { window } = new JSDOM('<!doctype html><html data-theme="dark"><body></body></html>', { url: 'https://game.example/' });
  const { document } = window;
  const overlay = new SettingsOverlay({ doc: document, mount: document.body, isNative: true, locale: 'en', callbacks: {
    onUpdateSettings() {}, onSetTelemetryStream() {}, onSaveSsoProviders() {}, onSaveDirectoryMirrors() {},
  } });
  t.after(() => { overlay.dispose(); window.close(); });
  overlay.open('general');
  assert.equal(document.getElementById('dm-opt-theme-style'), null);
  assert.equal(document.documentElement.dataset.style, 'flat');

  for (const state of [{ themeStyle: 'default' }, { theme_style: 'default' }, { themeMode: 'light' }]) {
    overlay.applySettingsState(state);
    assert.equal(document.documentElement.dataset.style, 'flat');
  }
});

test('flat theme covers replay HUD, pop-out OS windows, pop-out pill, and acoustic HUD', t => {
  assert.match(css, /:root\[data-style="flat"\]\s+\.win-popout-pill\b/);

  const { window } = new JSDOM('<!doctype html><html data-theme="dark" data-style="flat"><body><div id="stage"></div></body></html>', {
    pretendToBeVisual: true,
    url: 'https://game.example/',
  });
  const savedAbort = Object.getOwnPropertyDescriptor(globalThis, 'AbortController');
  Object.defineProperty(globalThis, 'AbortController', { configurable: true, writable: true, value: window.AbortController });
  t.after(() => {
    if (savedAbort) Object.defineProperty(globalThis, 'AbortController', savedAbort);
    else delete globalThis.AbortController;
    window.close();
  });

  // 1. Replay HUD injects flat-mode rules for both dark and light themes
  const hud = replayHUD(window.document, () => {}, 'en');
  t.after(() => hud.dispose());
  const replayStyle = window.document.querySelector('#replay-hud style')?.textContent ?? '';
  assert.match(replayStyle, /:root\[data-style="flat"\]\s+#replay-hud\{/);
  assert.match(replayStyle, /:root\[data-style="flat"\]\[data-theme="light"\]\s+#replay-hud/);
  assert.match(replayStyle, /var\(--accent,#8fb4ff\)/);
  assert.match(replayStyle, /var\(--accent-hover,#2459bd\)/);

  // 2. Acoustic HUD uses flat accent palette with zero blur when data-style="flat"
  const stage = window.document.getElementById('stage');
  const acoustic = new AcousticHud(stage);
  acoustic.setMode('accessibility');
  acoustic.pulse({ sector: 2, intensity: 0.9, diffusion: 0.7, category: 'sfx', duration_ms: 500 });
  const arc = stage.querySelector('svg path');
  assert.ok(arc, 'acoustic HUD should render an arc path');
  assert.equal(arc.getAttribute('stroke'), '#8fb4ff');
  assert.equal(arc.style.filter, 'none');
  acoustic.clear();
  window.document.documentElement.dataset.theme = 'light';
  acoustic.pulse({ sector: 2, intensity: 0.9, diffusion: 0.7, category: 'sfx', duration_ms: 500 });
  assert.equal(stage.querySelector('svg path').getAttribute('stroke'), '#2459bd');
  acoustic.clear();

  // 3. Pop-out OS window is unconditionally styled flat on open
  const popupDom = new JSDOM('<!doctype html><html><head></head><body></body></html>', { url: 'about:blank' });
  t.after(() => popupDom.window.close());
  const fakePopup = popupDom.window;
  fakePopup.focus = () => {};
  fakePopup.close = () => { fakePopup._closed = true; };
  Object.defineProperty(fakePopup, 'closed', { get: () => !!fakePopup._closed });
  window.open = () => fakePopup;

  const session = openPopOutWindow({
    hostWin: window,
    id: 'test-pop',
    title: 'Test Window',
    theme: 'dark',
    labels: { dockBack: 'Dock Back', contentLabel: name => name },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  assert.ok(session, 'pop-out session should open');
  assert.equal(fakePopup.document.documentElement.dataset.style, 'flat');
  assert.match(fakePopup.document.head.querySelector('style')?.textContent ?? '', /--pop-accent:\s*#8fb4ff/);
  session.setTheme('light');
  const popupStyle = fakePopup.getComputedStyle(fakePopup.document.documentElement);
  assert.equal(popupStyle.getPropertyValue('--pop-accent').trim(), '#2459bd');
  session.closeFromHost();

  // 4. Docked replay chat in flat mode uses neutral theme-safe pills and restores hover styles
  assert.match(replayStyle, /:root\[data-style="flat"\]\s+\.replay-dock-chat\s+\.log-item\s+\.log-cat\[data-cat\]\{[^}]*background:var\(--panel-2/);
  assert.match(replayStyle, /:root\[data-style="flat"\]\s+\.replay-dock-stat\s+\.stat-tabs\s+button:hover/);
  assert.match(replayStyle, /:root\[data-style="flat"\]\s+\.replay-dock-chat\s+\.chat-filters\s+button:hover/);
  assert.match(replayStyle, /:root\[data-style="flat"\]\s+\.replay-dock-chat\s+\.log-item:hover\{[^}]*background:var\(--hover/);
});

test('flat theme light launcher topbar, dossier overlay contrast, glassmorphism removal, toast accents, and chrome polish', t => {
  // P0 #3: Light Launcher topbar must NOT be overridden by in-game #dedede/#f1f1f1 bar tokens
  const inGameBarRule = /:root\[data-style="flat"\]\[data-theme="light"\]\s+#game-titlebar,\s*:root\[data-style="flat"\]\[data-theme="light"\]\s+:is\(([^)]+)\)\s*\{([^}]*)\}/.exec(css);
  assert.ok(inGameBarRule, 'in-game light titlebar token override must exist');
  assert.doesNotMatch(inGameBarRule[1], /\.dm-lbar\b/, '.dm-lbar must not be overridden with #cbcbcb in-game bar tokens');
  assert.match(inGameBarRule[2], /--hover:\s*#dedede;/);
  assert.match(inGameBarRule[2], /--sel:\s*#f1f1f1;/);
  const launcherBarRule = /:root\[data-style="flat"\]\[data-theme="light"\]\s+body:is\(\[data-launcher-mode="web"\],\s*\[data-native-mode="launcher"\]\)\s+:is\([^)]*\.dm-lbar[^)]*\)\s*\{([^}]*)\}/.exec(css);
  assert.ok(launcherBarRule, 'Light Launcher bars must restore high-contrast light-slate hover/sel');
  assert.match(launcherBarRule[1], /--hover:\s*#edf1f8;/);
  assert.match(launcherBarRule[1], /--sel:\s*#d8dfeb;/);

  // P0 #4: Station dossier banner overlay remaps light-ink tokens with >= 4.5:1 contrast over dark scrim
  const dossierMatch = /:root\[data-style="flat"\]\s+\.dm-dossier-banner-overlay\s*\{([^}]*)\}/.exec(css);
  assert.ok(dossierMatch, 'flat dossier banner overlay rule must exist');
  const dossierVars = Object.fromEntries([...dossierMatch[1].matchAll(/--([\w-]+):\s*(#[\da-f]{6});/g)].map(([, k, v]) => [k, v]));
  const dossierBg = /background:\s*(rgb\([^)]*\))/.exec(dossierMatch[1])?.[1];
  assert.ok(dossierBg, 'dossier overlay must declare scrim background');
  for (const photo of ['#000000', '#ffffff']) {
    const surface = blend(dossierBg, photo);
    for (const token of ['fg', 'muted', 'ok', 'warn', 'bad']) {
      assert.ok(dossierVars[token], `dossier overlay must define --${token}`);
      const ratio = contrast(dossierVars[token], surface);
      assert.ok(ratio >= 4.5, `dossier --${token} on ${photo} photo scrim: ${ratio.toFixed(2)}`);
    }
  }

  // P1 #5: Zero glassmorphism in flat mode (.dm-hero-banner-dots, .overlay.overlay-blur) & Linux blur kill-list
  assert.match(css, /:root\[data-style="flat"\]\s+\.dm-hero-banner-dots\s*\{[^}]*backdrop-filter:\s*none;/);
  assert.match(css, /:root\[data-style="flat"\]\s+\.overlay\.overlay-blur\s*\{[^}]*backdrop-filter:\s*none;/);
  const nativeCss = read('../src/native-shell.css');
  assert.match(nativeCss, /body\[data-window-platform="linux"\]\s+:is\([^)]*\.dm-hero-banner-dots[^)]*\)/);

  // P1 #7: Toast 3px severity accents & danger button hover affordance
  for (const sel of ['\\.dm-settings-toast', '\\.dm-ltoast']) {
    assert.match(css, new RegExp(`:root\\[data-style="flat"\\]\\s+${sel}\\s*\\{[^}]*border-left:\\s*3px solid var\\(--accent\\);`));
    assert.match(css, new RegExp(`:root\\[data-style="flat"\\]\\s+${sel}\\[data-severity="success"\\]\\s*\\{[^}]*border-left-color:\\s*var\\(--ok\\);`));
    assert.match(css, new RegExp(`:root\\[data-style="flat"\\]\\s+${sel}\\[data-severity="warning"\\]\\s*\\{[^}]*border-left-color:\\s*var\\(--warn\\);`));
    assert.match(css, new RegExp(`:root\\[data-style="flat"\\]\\s+${sel}\\[data-severity="error"\\]\\s*\\{[^}]*border-left-color:\\s*var\\(--bad\\);`));
  }
  assert.match(css, /:root\[data-style="flat"\]\s+\.dm-setting-btn\.danger\s*\{[^}]*color:\s*var\(--bad\);/);
  assert.match(css, /:root\[data-style="flat"\]\s+\.dm-setting-btn\.danger:hover:not\(:disabled,\s*\[aria-disabled="true"\]\)\s*\{[^}]*background:\s*var\(--bad\);/);

  // P1 #8: Floating settings drawer flat chrome outside media query + balanced header title spacer
  const beforeMedia641 = css.split('@media (min-width: 641px)')[0];
  assert.match(beforeMedia641, /:root\[data-style="flat"\]\s+\.dm-settings-floating\s+\.dm-settings-drawer\s*\{[^}]*border-radius:\s*8px;/);
  assert.match(css, /:root\[data-style="flat"\]\s+\.dm-settings-head::before\s*\{[^}]*content:\s*""/);

  // P2: Chrome polish (34px .win-bar, var(--bg-2) skin-window-body, .insp-edge divider, replay mode badge, narrow titlebar & studio bar)
  const indexHtml = read('../index.html');
  assert.match(indexHtml, /\.skin-window-body\s*\{[^}]*background:\s*var\(--bg-2\);/);
  assert.match(indexHtml, /\.win-bar\s*\{\s*height:\s*34px;/);
  assert.match(css, /:root\[data-style="flat"\]\s+\.win-bar\s*\{[^}]*height:\s*34px;/);
  assert.match(css, /:root\[data-style="flat"\]\s+\.insp-edge\s*\{[^}]*border-bottom-color:\s*var\(--edge\);/);
  const launcherCss = read('../src/launcher-app.css');
  assert.match(launcherCss, /\.dm-studio-embed-bar\s*\{[^}]*overflow-x:\s*auto;/);
  assert.match(launcherCss, /\.dm-replay-mode\s*\{[^}]*background:\s*var\(--panel-2\);/);
  assert.doesNotMatch(launcherCss, /\.dm-replay-mode\s*\{[^}]*148 163 184/);
  assert.match(nativeCss, /#game-titlebar:not\(:has\(#gtb-locale-menu:not\(\[hidden\]\)\)\)\s*\{\s*overflow:\s*hidden;\s*\}/);

  // P1 #6: SettingsOverlay sparkline reads computed --accent / --warn with flat blue/amber fallbacks (no legacy #ffc58a / #87440d)
  const { window } = new JSDOM('<!doctype html><html data-theme="dark" data-style="flat"><body></body></html>', { url: 'https://game.example/' });
  t.after(() => window.close());
  const strokes = [];
  const origCreate = window.document.createElement.bind(window.document);
  window.document.createElement = (tag, opts) => {
    const el = origCreate(tag, opts);
    if (String(tag).toLowerCase() === 'canvas') {
      el.getContext = () => ({
        clearRect() {},
        beginPath() {},
        moveTo() {},
        lineTo() {},
        stroke() { strokes.push(this.strokeStyle); },
        strokeStyle: '',
        lineWidth: 1,
        globalAlpha: 1,
      });
    }
    return el;
  };
  const overlay = new SettingsOverlay({ doc: window.document, mount: window.document.body, isNative: true, locale: 'en', callbacks: {
    onUpdateSettings() {}, onSetTelemetryStream() {}, onSaveSsoProviders() {}, onSaveDirectoryMirrors() {},
  } });
  t.after(() => overlay.dispose());
  overlay.applySettingsState({ developerMode: true });
  overlay.open('telemetry');
  strokes.length = 0;
  overlay.drawSparkline([8, 12, 16, 14]);
  assert.deepEqual(strokes, ['#d97706', '#4b83f0']);
  window.document.documentElement.dataset.theme = 'light';
  strokes.length = 0;
  overlay.drawSparkline([8, 12, 16, 14]);
  assert.deepEqual(strokes, ['#d97706', '#2459bd']);
  window.document.documentElement.style.setProperty('--accent', '#6fa0ff');
  window.document.documentElement.style.setProperty('--warn', '#f0b24a');
  strokes.length = 0;
  overlay.drawSparkline([8, 12, 16, 14]);
  assert.deepEqual(strokes, ['#f0b24a', '#6fa0ff']);

  // P1 #6: No pre-flat hardcoded neon/amber/navy inline styles in shell.ts, main.ts, launcher-adapters.ts
  const shellSrc = read('../src/shell.ts');
  assert.doesNotMatch(shellSrc, /#70ddff70|#091923ed/);
  assert.match(shellSrc, /border-left:3px solid var\(--accent\)/);
  const mainSrc = read('../src/main.ts');
  assert.doesNotMatch(mainSrc, /#17202c|#eab77852/);
  assert.match(mainSrc, /border-left:3px solid var\(--bad,#d13438\)/);
  const adaptersSrc = read('../src/launcher-adapters.ts');
  assert.doesNotMatch(adaptersSrc, /background:#101219/);
  assert.match(adaptersSrc, /background:var\(--bg, #181818\)/);

  // P2-3: Remove document-wide :root:has(#client-load-error...) and add CSS containment on #out and #stat-body
  assert.doesNotMatch(indexHtml, /:has\(#client-load-error/, 'index.html must not use document-wide :root:has(#client-load-error)');
  assert.match(indexHtml, /:root\[data-style="flat"\]:not\(\[data-dm-cselect-css\],\s*\[data-load-error="1"\]\)\s*#login/);
  assert.match(indexHtml, /document\.documentElement\.dataset\.loadError\s*=\s*'1'/);
  assert.match(css, /:root\[data-style="flat"\]\s+#stat-body\s*\{[^}]*contain:\s*layout style;/);
  assert.match(css, /:root\[data-style="flat"\]\s+#out\s*\{[^}]*contain:\s*layout style;/);
});

function splitSelectors(head) {
  const parts = [''];
  let depth = 0;
  for (const char of head) {
    if (char === '(') depth++;
    if (char === ')') depth--;
    if (char === ',' && !depth) parts.push('');
    else parts[parts.length - 1] += char;
  }
  return parts.map(part => part.trim());
}

function palette(theme, scope = '') {
  const values = selector => Object.fromEntries([...css.split(selector + ' {')[1].split('}')[0]
    .matchAll(/--([\w-]+):\s*(#[\da-f]{6}|rgb\([^)]*\)|\d+ \d+ \d+);/g)].map(([, key, value]) => [key, value]));
  const light = flat + '[data-theme="light"]';
  return Object.assign({}, ...[flat, theme === 'light' && light, scope && flat + scope, theme === 'light' && scope && light + scope].filter(Boolean).map(values));
}

function blend(over, under) {
  const [r, g, b, alpha] = over.match(/[\d.]+/g).map(Number);
  return '#' + under.slice(1).match(/../g).map((hex, i) => Math.round([r, g, b][i] * alpha + parseInt(hex, 16) * (1 - alpha)).toString(16).padStart(2, '0')).join('');
}

function contrast(a, b) {
  const [low, high] = [luminance(a), luminance(b)].sort((x, y) => x - y);
  return (high + .05) / (low + .05);
}

function luminance(color) {
  const [r, g, b] = color.slice(1).match(/../g).map(hex => {
    const value = parseInt(hex, 16) / 255;
    return value <= .04045 ? value / 12.92 : ((value + .055) / 1.055) ** 2.4;
  });
  return r * .2126 + g * .7152 + b * .0722;
}
