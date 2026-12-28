import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { JSDOM } from 'jsdom';

function setupDom(t) {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const { window } = new JSDOM(html, { url: 'https://game.example/' });
  for (const [name, value] of [
    ['window', window],
    ['document', window.document],
    ['innerWidth', 1280],
    ['innerHeight', 800],
  ]) {
    const before = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, { configurable: true, writable: true, value });
    t.after(() => (before ? Object.defineProperty(globalThis, name, before) : delete globalThis[name]));
  }
  t.after(() => window.close());
  return { window, doc: window.document };
}

function mountFakeLangPicker(doc) {
  const primary = doc.getElementById('side-primary');
  const wrap = doc.createElement('div');
  wrap.id = 'header-lang-picker';
  wrap.className = 'dmrun-lang-picker dmrun-header-lang';
  const btn = doc.createElement('button');
  btn.type = 'button';
  btn.id = 'lang-btn';
  btn.className = 'icon-btn';
  btn.title = '语言 (简体中文)';
  btn.setAttribute('aria-label', '语言 (简体中文)');
  const menu = doc.createElement('div');
  menu.id = 'lang-menu';
  menu.hidden = true;
  const picked = [];
  for (const [code, label, checked] of [
    ['zh-Hans', '简体中文', true],
    ['en', 'English', false],
    ['ja', '日本語', false],
  ]) {
    const item = doc.createElement('button');
    item.type = 'button';
    item.dataset.locale = code;
    item.lang = code;
    item.textContent = label;
    item.setAttribute('aria-checked', String(checked));
    item.onclick = () => picked.push(code);
    menu.append(item);
  }
  wrap.append(btn, menu);
  primary.insertBefore(wrap, doc.getElementById('fullscreen'));
  return { wrap, btn, menu, picked };
}

test('side-head puts account & settings in Row 1 and keeps Row 2 strictly status + input', (t) => {
  const { doc } = setupDom(t);
  const primary = doc.getElementById('side-primary');
  const utility = doc.querySelector('#side-head .utility-row');
  for (const id of ['btn-telemetry', 'btn-inspector', 'btn-center-windows', 'help-toggle', 'fullscreen', 'quick-mute', 'auth-account', 'player-settings', 'side-tools-more', 'side-toggle']) {
    assert.equal(doc.getElementById(id)?.parentElement, primary, `#${id} must be a direct child of #side-primary`);
  }
  assert.deepEqual(
    [...utility.children].map((el) => el.id),
    ['player-metrics', 'player-rtt', 'input-mode', 'walk-toggle'],
  );
});

test('sideHeaderOverflow folds secondary tools cleanly on narrow sidebars while keeping primary actions inline', async (t) => {
  const { window, doc } = setupDom(t);
  const primary = doc.getElementById('side-primary');
  const more = doc.getElementById('side-tools-more');
  const { picked } = mountFakeLangPicker(doc);

  const who = doc.getElementById('who');
  who.textContent = 'Sernseek';
  Object.defineProperty(who, 'scrollWidth', { configurable: true, get: () => 64 });
  doc.getElementById('conn').className = 'dot ok';

  const btnTel = doc.getElementById('btn-telemetry');
  const btnInsp = doc.getElementById('btn-inspector');
  const btnCenter = doc.getElementById('btn-center-windows');
  const btnHelp = doc.getElementById('help-toggle');
  const btnFs = doc.getElementById('fullscreen');
  const btnMute = doc.getElementById('quick-mute');
  const authBtn = doc.getElementById('auth-account');
  const settings = doc.getElementById('player-settings');
  const sideToggle = doc.getElementById('side-toggle');

  btnTel.hidden = false;
  btnTel.title = '性能监视器（F3 或 Alt+F3）';
  btnTel.setAttribute('aria-label', btnTel.title);
  btnTel.setAttribute('aria-pressed', 'true');
  btnInsp.hidden = false;
  btnInsp.title = '实时检视器（F4 或 Shift+F4）';
  btnInsp.setAttribute('aria-label', btnInsp.title);
  btnHelp.title = '操作速查';
  btnHelp.setAttribute('aria-label', '操作速查');
  btnFs.title = '全屏';
  btnFs.setAttribute('aria-label', '全屏');
  btnMute.title = '静音';
  btnMute.setAttribute('aria-label', '静音');
  btnCenter.title = '窗口居中';
  btnCenter.setAttribute('aria-label', '窗口居中');
  btnCenter.disabled = true;
  authBtn.hidden = false;
  authBtn.textContent = '账号';

  const widths = new Map([
    [btnTel, 26],
    [btnInsp, 26],
    [btnCenter, 26],
    [btnHelp, 26],
    [doc.getElementById('header-lang-picker'), 26],
    [btnFs, 26],
    [btnMute, 26],
    [authBtn, 40],
    [settings, 40],
    [more, 26],
    [sideToggle, 26],
  ]);
  for (const [el, width] of widths) {
    el.getBoundingClientRect = () => ({ left: 0, top: 0, right: width, bottom: 26, width, height: 26 });
  }

  let containerWidth = 440;
  Object.defineProperty(primary, 'clientWidth', { configurable: true, get: () => containerWidth });

  const clicked = [];
  btnTel.onclick = () => clicked.push('telemetry');
  btnFs.onclick = () => clicked.push('fullscreen');
  btnCenter.onclick = () => clicked.push('center');

  const { sideHeaderOverflow } = await import('../dist/side-header-overflow.js');
  const ctl = sideHeaderOverflow(primary, more);
  t.after(() => ctl.dispose());

  // 1. Wide sidebar (440px): all tools fit inline, "..." hidden.
  assert.equal(more.hidden, true);
  assert.equal(more.dataset.hasActive, 'false');
  for (const id of ['btn-telemetry', 'btn-inspector', 'help-toggle', 'header-lang-picker', 'fullscreen', 'quick-mute']) {
    assert.equal(doc.getElementById(id).getAttribute('data-side-overflow'), null, `${id} should be inline at 440px`);
  }

  // 2. Narrow sidebar (265px, matching screenshot width): secondary tools fold, mute stays inline, active dot shows.
  containerWidth = 265;
  ctl.fit();
  assert.equal(more.hidden, false);
  assert.equal(more.dataset.hasActive, 'true', 'active telemetry inside overflow menu must light up indicator dot');
  assert.equal(btnMute.getAttribute('data-side-overflow'), null, 'quick-mute should remain inline at 265px');
  assert.equal(btnTel.getAttribute('data-side-overflow'), 'true');
  assert.equal(btnInsp.getAttribute('data-side-overflow'), 'true');
  assert.equal(btnHelp.getAttribute('data-side-overflow'), 'true');
  assert.equal(doc.getElementById('header-lang-picker').getAttribute('data-side-overflow'), 'true');
  assert.equal(btnFs.getAttribute('data-side-overflow'), 'true');
  // Real DOM nodes stay direct children of #side-primary (required by player-shell tests).
  assert.equal(btnCenter.parentElement.id, 'side-primary');

  // 3. Opening "..." popover shows logical order with dev separator and skips disabled center-windows.
  more.click();
  assert.equal(more.getAttribute('aria-expanded'), 'true');
  const menu = doc.getElementById('side-tools-menu');
  assert.ok(menu);
  assert.deepEqual(
    [...menu.querySelectorAll('.side-tools-item')].map((el) => el.dataset.toolId),
    ['fullscreen', 'header-lang-picker', 'help-toggle', 'btn-telemetry', 'btn-inspector'],
  );
  assert.equal(menu.querySelectorAll('.side-tools-sep').length, 1);
  assert.equal(menu.querySelector('[data-tool-id="btn-telemetry"] .side-tools-label').textContent, '性能监视器');
  assert.equal(menu.querySelector('[data-tool-id="btn-telemetry"] .side-tools-kbd').textContent, 'F3');
  assert.equal(menu.querySelector('[data-tool-id="btn-telemetry"]').getAttribute('aria-pressed'), 'true');

  // Keyboard navigation & Escape returns focus to #side-tools-more.
  const press = (key) => {
    const ev = new window.KeyboardEvent('keydown', { key, bubbles: true, cancelable: true });
    doc.activeElement.dispatchEvent(ev);
    return ev.defaultPrevented;
  };
  assert.equal(doc.activeElement, menu.querySelector('[data-tool-id="fullscreen"]'));
  assert.equal(press('ArrowDown'), true);
  assert.equal(doc.activeElement, menu.querySelector('[data-tool-id="header-lang-picker"]'));
  assert.equal(press('End'), true);
  assert.equal(doc.activeElement, menu.querySelector('[data-tool-id="btn-inspector"]'));
  assert.equal(press('Escape'), true);
  assert.equal(doc.getElementById('side-tools-menu'), null);
  assert.equal(doc.activeElement, more);

  // 4. Enabling btn-center-windows adds it to the menu and clicking invokes real button.
  btnCenter.disabled = false;
  ctl.fit();
  more.click();
  const centerItem = doc.querySelector('#side-tools-menu [data-tool-id="btn-center-windows"]');
  assert.ok(centerItem);
  centerItem.click();
  assert.deepEqual(clicked, ['center']);
  assert.equal(doc.getElementById('side-tools-menu'), null);

  // 5. Language item expands inline locale picker and delegates click to real #lang-menu item.
  more.click();
  const langToggle = doc.querySelector('#side-tools-menu [data-tool-id="header-lang-picker"]');
  const langList = doc.querySelector('#side-tools-menu .side-tools-lang-list');
  assert.equal(langList.hidden, true);
  langToggle.click();
  assert.equal(langList.hidden, false);
  const enItem = langList.querySelector('[data-locale="en"]');
  assert.ok(enItem);
  enItem.click();
  assert.deepEqual(picked, ['en']);
  assert.equal(doc.getElementById('side-tools-menu'), null);

  // 6. Ultra-narrow sidebar (165px) folds quick-mute too so Row 1 stays zero-overflow.
  containerWidth = 165;
  ctl.fit();
  assert.equal(btnMute.getAttribute('data-side-overflow'), 'true');
  more.click();
  assert.equal(doc.querySelector('#side-tools-menu .side-tools-item').dataset.toolId, 'quick-mute');

  // 7. Widening back to 440px restores inline layout and auto-closes open menu.
  containerWidth = 440;
  ctl.fit();
  assert.equal(more.hidden, true);
  assert.equal(doc.getElementById('side-tools-menu'), null);
  assert.equal(btnMute.getAttribute('data-side-overflow'), null);

  // 8. Zero layout width (unmounted/JSDOM default) leaves all items inline and hides "...".
  containerWidth = 0;
  ctl.fit();
  assert.equal(more.hidden, true);
  assert.equal(btnTel.getAttribute('data-side-overflow'), null);
});
