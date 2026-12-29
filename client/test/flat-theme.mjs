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
    const atLeast = (ratio, color, surface) => {
      const value = contrast(colors[color] ?? color, colors[surface]);
      assert.ok(value >= ratio, `${theme} ${color} on ${surface}: ${value.toFixed(2)}`);
    };
    for (const surface of ['bg', 'bg-2', 'panel'])
      for (const text of ['fg', 'ink-2', 'muted', 'faint', 'accent', 'ok', 'warn', 'bad']) atLeast(4.5, text, surface);
    for (const surface of ['hover', 'sel', 'sel-hover', 'win-bar', 'win-strip', 'win-list', 'win-selected']) atLeast(4.5, 'fg', surface);
    for (const surface of ['hover', 'sel', 'win-bar', 'win-strip', 'win-selected']) atLeast(4.5, 'muted', surface);
    for (const surface of ['accent-2', 'accent-hover']) atLeast(4.5, '#ffffff', surface);
    atLeast(4.5, 'accent-ink', 'accent');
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
      for (const text of ['fg', 'ink-2', 'muted', 'ok', 'bad']) atLeast(text, card, surface);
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

  // 2. Acoustic HUD uses flat accent palette with zero blur when data-style="flat"
  const stage = window.document.getElementById('stage');
  const acoustic = new AcousticHud(stage);
  acoustic.setMode('accessibility');
  acoustic.pulse({ sector: 2, intensity: 0.9, diffusion: 0.7, category: 'sfx', duration_ms: 500 });
  const arc = stage.querySelector('svg path');
  assert.ok(arc, 'acoustic HUD should render an arc path');
  assert.equal(arc.getAttribute('stroke'), '#6fa0ff');
  assert.equal(arc.style.filter, 'none');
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
  assert.match(fakePopup.document.head.querySelector('style')?.textContent ?? '', /--pop-accent:\s*#6fa0ff/);
  session.closeFromHost();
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
    .matchAll(/--([\w-]+):\s*(#[\da-f]{6}|rgb\([^)]*\));/g)].map(([, key, value]) => [key, value]));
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
