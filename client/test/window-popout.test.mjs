import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { JSDOM, VirtualConsole } from 'jsdom';
import { BRIDGE, isDragZonePayload, prepareDocument } from '../dist/browse.js';
import {
  MAX_HIDDEN_KEPT_POPOUTS,
  MAX_NATIVE_POPOUT_POOL,
  NativePopoutPool,
  POPOUT_HEADER_HEIGHT,
  WindowOutputReplayBuffer,
  buildManagedPopOutUrl,
  canPopOutWindow,
  computePopOutGeometry,
  formatPopOutFeatures,
  openPopOutWindow,
  safePopupWindowName,
} from '../dist/window-popout.js';
import { FloatingWindowManager } from '../dist/window-manager.js';
import { NativeShell } from '../dist/native-shell.js';
import { icons } from '../dist/sprites.js';
import { InGameShellController, WebGameHostAdapter } from '../dist/ingame-shell.js';
import { bindChatHistory } from '../dist/command-panel.js';
import { setLocale, text } from '../dist/shell.js';

function createMockPopupDom(opener, width = 640, height = 520) {
  const popDom = new JSDOM('<!doctype html><html><head></head><body></body></html>', {
    url: 'http://127.0.0.1:45123/about-blank',
    virtualConsole: new VirtualConsole(),
  });
  const popWin = popDom.window;
  let closed = false;
  const postedToFrame = [];

  Object.defineProperty(popWin, 'opener', { value: opener, configurable: true });
  Object.defineProperty(popWin, 'closed', { get: () => closed, configurable: true });
  Object.defineProperty(popWin, 'innerWidth', { value: width, writable: true, configurable: true });
  Object.defineProperty(popWin, 'innerHeight', { value: height, writable: true, configurable: true });
  Object.defineProperty(popWin, 'outerWidth', { value: width + 16, writable: true, configurable: true });
  Object.defineProperty(popWin, 'outerHeight', { value: height + 38, writable: true, configurable: true });
  Object.defineProperty(popWin, 'screenX', { value: 1960, writable: true, configurable: true });
  Object.defineProperty(popWin, 'screenY', { value: 120, writable: true, configurable: true });

  let focused = 0;
  popWin.focus = () => { focused++; };
  popWin.close = () => {
    if (closed) return;
    closed = true;
    popWin.dispatchEvent(new popWin.Event('beforeunload'));
    popDom.window.close();
  };

  // Capture messages sent to the popup's iframe (either directly or via relay).
  const origCreateElement = popWin.document.createElement.bind(popWin.document);
  popWin.document.createElement = (tag, opts) => {
    const el = origCreateElement(tag, opts);
    if (String(tag).toLowerCase() === 'iframe') {
      const fakeContentWindow = {
        postMessage: (msg) => postedToFrame.push({ frame: el, msg }),
        focus: () => {},
      };
      Object.defineProperty(el, 'contentWindow', {
        value: fakeContentWindow,
        configurable: true,
      });
    }
    return el;
  };

  return {
    popDom,
    popWin,
    postedToFrame,
    get focusedCount() { return focused; },
    isClosed() { return closed; },
    emitFromFrame(data) {
      const frame = popWin.document.getElementById('dmrun-popout-frame');
      const ev = new popWin.MessageEvent('message', {
        data,
        source: frame.contentWindow,
      });
      popWin.dispatchEvent(ev);
    },
    simulateUserOsClose() {
      if (closed) return;
      closed = true;
      popWin.dispatchEvent(new popWin.Event('beforeunload'));
      popDom.window.close();
    },
  };
}

function installNativeShellDom(t) {
  const html = readFileSync(new URL('../src/native-shell.html', import.meta.url), 'utf8');
  const dom = new JSDOM(html, {
    url: 'http://127.0.0.1:45123/native-shell.html?token=test',
    virtualConsole: new VirtualConsole(),
  });
  const { window } = dom;
  const { document } = window;
  globalThis.__DMRUN_NATIVE_SHELL_NO_AUTO_BOOT__ = true;
  const prevGlobals = {
    window: globalThis.window,
    document: globalThis.document,
    location: globalThis.location,
    innerWidth: globalThis.innerWidth,
    innerHeight: globalThis.innerHeight,
    AbortController: globalThis.AbortController,
    HTMLElement: globalThis.HTMLElement,
    HTMLIFrameElement: globalThis.HTMLIFrameElement,
    Element: globalThis.Element,
    Node: globalThis.Node,
    Event: globalThis.Event,
    MessageEvent: globalThis.MessageEvent,
    MutationObserver: globalThis.MutationObserver,
    ResizeObserver: globalThis.ResizeObserver,
    localStorage: globalThis.localStorage,
    requestAnimationFrame: globalThis.requestAnimationFrame,
    cancelAnimationFrame: globalThis.cancelAnimationFrame,
  };
  Object.assign(globalThis, {
    window,
    document,
    location: window.location,
    innerWidth: 1280,
    innerHeight: 720,
    AbortController: window.AbortController,
    HTMLElement: window.HTMLElement,
    HTMLIFrameElement: window.HTMLIFrameElement,
    Element: window.Element,
    Node: window.Node,
    Event: window.Event,
    MessageEvent: window.MessageEvent,
    MutationObserver: window.MutationObserver,
    ResizeObserver: class { observe() {} disconnect() {} },
    localStorage: window.localStorage,
    requestAnimationFrame: (fn) => setTimeout(fn, 0),
    cancelAnimationFrame: (id) => clearTimeout(id),
  });

  // Track messages posted to in-page iframes.
  const inPageMessages = new WeakMap();
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    const el = origCreate(tag, opts);
    if (String(tag).toLowerCase() === 'iframe') {
      const msgs = [];
      inPageMessages.set(el, msgs);
      Object.defineProperty(el, 'contentWindow', {
        value: {
          postMessage: (msg) => msgs.push(msg),
          focus: () => {},
        },
        configurable: true,
      });
    }
    return el;
  };

  const sent = [];
  const bridge = {
    connected: true,
    connect: () => {},
    send: (msg) => sent.push(msg),
    dispose: () => {},
  };

  const shell = new NativeShell({ doc: document, win: window, bridge });
  shell.handleHostMessage({ t: 'mode', mode: 'ingame' });
  shell.handleHostMessage({ t: 'status', state: 'connected', serverName: 'Test Station' });

  t.after(() => {
    shell.dispose();
    dom.window.close();
    for (const [k, v] of Object.entries(prevGlobals)) {
      if (v === undefined) delete globalThis[k];
      else globalThis[k] = v;
    }
  });

  return { dom, window, document, shell, sent, inPageMessages };
}

test('canPopOutWindow allows floating browse & TGUI windows and rejects docked/overlay/utility/tgui_say/map-only', () => {
  assert.equal(canPopOutWindow({ id: 'tgui-window-1', hasHtml: true }), true);
  assert.equal(canPopOutWindow({ id: 'SpaceHelmConsole', hasHtml: true }), true);
  assert.equal(canPopOutWindow({ id: 'variables[42]', hasHtml: true }), true);
  assert.equal(canPopOutWindow({ id: 'book_1', hasHtml: true }), true);

  assert.equal(canPopOutWindow({ id: 'statbrowser', docked: 'stat', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'browseroutput', docked: 'chat', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'title_browser', overlay: { id: 'title_browser' }, hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'escape_menu', overlay: { id: 'escape_menu' }, hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'asset_cache_browser', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'hidden_util', utility: true, hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'tooltip', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'tgui_say', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'TGUI_SAY', hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'passive_tip', disabled: true, hasHtml: true }), false);
  assert.equal(canPopOutWindow({ id: 'camera_popup', hasHtml: false }), false);
});

test('WindowOutputReplayBuffer preserves assets, latest update + post-update data, drops pings, clears on close, and stays bounded', () => {
  const buf = new WindowOutputReplayBuffer(4, 4);
  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));

  buf.record({ func: 'update', text: enc({ type: 'asset/stylesheet', payload: 'tgui.css' }) });
  buf.record({ func: 'update', text: enc({ type: 'asset/stylesheet', payload: 'tgui.css' }) }); // duplicate
  buf.record({ func: 'update', text: enc({ type: 'assets/mappings', payload: { a: 1 } }) });
  buf.record({ func: 'update', text: enc({ type: 'ping' }) });
  buf.record({ func: 'update', text: enc({ type: 'update', payload: { config: { title: 'Helm' }, data: { v: 1 } } }) });
  buf.record({ func: 'update', text: enc({ type: 'data', payload: { v: 2 } }) });
  buf.record({ func: 'update', text: enc({ type: 'data', payload: { v: 3 } }) }); // supersedes v:2

  const snap1 = buf.snapshot();
  assert.equal(buf.isTgui, true);
  assert.equal(snap1.length, 4);
  assert.match(decodeURIComponent(snap1[0].text), /asset\/stylesheet/);
  assert.match(decodeURIComponent(snap1[1].text), /assets\/mappings/);
  assert.match(decodeURIComponent(snap1[2].text), /"type":"update"/);
  assert.match(decodeURIComponent(snap1[3].text), /"v":3/);

  // New full `update` supersedes both earlier `update` and earlier `data`.
  buf.record({ func: 'update', text: enc({ type: 'update', payload: { config: { title: 'Helm 2' }, data: { v: 4 } } }) });
  const snap2 = buf.snapshot();
  assert.equal(snap2.length, 3);
  assert.match(decodeURIComponent(snap2[2].text), /"v":4/);

  // Non-TGUI / custom outputs stay bounded without evicting the pinned `update` snapshot.
  for (let i = 0; i < 10; i++) {
    buf.record({ func: 'customFn', text: `arg=${i}` });
  }
  const snap3 = buf.snapshot();
  assert.ok(snap3.some((m) => m.func === 'update' && decodeURIComponent(m.text).includes('"v":4')));
  assert.equal(snap3.length, 2 + 4); // 2 assets + maxOutputs(4)

  // `close` clears UI state while retaining loaded assets for pooled TGUI reuse.
  buf.record({ func: 'update', text: enc({ type: 'close' }) });
  const snap4 = buf.snapshot();
  assert.equal(snap4.length, 2);
  assert.match(decodeURIComponent(snap4[0].text), /asset\/stylesheet/);
  assert.match(decodeURIComponent(snap4[1].text), /assets\/mappings/);
});

test('pop-out geometry, features string, and safe window name helpers', () => {
  const geom = computePopOutGeometry(
    { screenX: 100, screenY: 50, outerWidth: 1280, outerHeight: 800, innerWidth: 1280, innerHeight: 800 },
    { width: 500, height: 400 },
  );
  assert.equal(geom.width, 500);
  assert.equal(geom.height, 400 + POPOUT_HEADER_HEIGHT);
  assert.equal(typeof geom.left, 'number');
  assert.equal(typeof geom.top, 'number');

  const clamped = computePopOutGeometry(
    { screenX: NaN, screenY: NaN, outerWidth: 0, outerHeight: 0, innerWidth: 1280, innerHeight: 720 },
    { width: 50, height: 9999 },
  );
  assert.equal(clamped.width, 340);
  assert.equal(clamped.height, 1100 + POPOUT_HEADER_HEIGHT);

  const features = formatPopOutFeatures(geom);
  assert.match(features, /popup=yes/);
  assert.match(features, /resizable=yes/);
  assert.match(features, /width=500/);

  assert.equal(safePopupWindowName('tgui-window-1'), 'dmrun_popout_tgui-window-1');
  assert.equal(safePopupWindowName('variables[0x1234]'), 'dmrun_popout_variables_0x1234_');
});

test('TGUI window pop-out, zero-state-loss replay, live routing, locale sync, dock-back, and pooled close', (t) => {
  const { window, document, shell, sent, inPageMessages } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  setLocale('en');

  const openedPopups = [];
  window.open = (url, name, features) => {
    assert.equal(url, 'about:blank');
    assert.match(name, /^dmrun_popout_/);
    assert.match(features, /resizable=yes/);
    const mock = createMockPopupDom(window, 620, 480);
    openedPopups.push(mock);
    return mock.popWin;
  };

  // Open a pooled TGUI window and push assets + update + data.
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-1;file=tgui.html;titlebar=0;size=520x420',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'is-visible=true;title=Space Helm Console' });
  const w = shell.windows.get('tgui-window-1');
  assert.ok(w);
  assert.ok(w.popOutPill, 'selfManaged TGUI window should mount floating .win-popout-pill');
  assert.equal(w.popOutPill.hidden, false);

  // Also check contextual #frameless-popout button is wired.
  shell.floating.focus(w.id);
  const framelessPop = document.getElementById('frameless-popout');
  assert.ok(framelessPop);
  assert.equal(framelessPop.hidden, false);

  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-1:update', text: enc({ type: 'asset/stylesheet', payload: 'tgui.css' }) });
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-1:update', text: enc({ type: 'update', payload: { config: { title: 'Space Helm' }, data: { throttle: 50 } } }) });
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-1:update', text: enc({ type: 'data', payload: { throttle: 75 } }) });

  // Pop out via the floating pill button!
  w.popOutPill.click();
  assert.equal(openedPopups.length, 1);
  const pop = openedPopups[0];
  assert.ok(w.popout && !w.popout.closed);
  assert.equal(w.box.classList.contains('win-popped-out'), true);
  assert.equal(w.box.inert, true);
  assert.equal(shell.shown(w), true, 'popped-out window must remain logically visible');
  assert.equal(pop.popWin.document.title, 'Space Helm Console');
  assert.equal(pop.popWin.document.querySelector('.dmrun-popout-dock span').textContent, 'Dock back');

  // Verify the popup iframe srcdoc carries __dmrunPopout=true.
  const popFrame = pop.popWin.document.getElementById('dmrun-popout-frame');
  assert.ok(popFrame);
  assert.match(popFrame.srcdoc, /window\.__dmrunPopout=true/);

  // Simulate popup iframe finishing load (gen 2).
  pop.emitFromFrame({ dmrunDocumentLoaded: 2 });
  // TGUI <Window> mounts with Byond.winset(windowId, { 'is-visible': false }) before
  // recallWindowGeometry() calls 'is-visible': true. Must NOT close the fresh popup!
  pop.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-1&is-visible=false', generation: 2 });
  assert.equal(pop.isClosed(), false);
  assert.ok(w.popout && !w.popout.closed);
  pop.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-1&is-visible=true', generation: 2 });
  assert.equal(pop.isClosed(), false);
  const msgsAfterReady = pop.postedToFrame.map((m) => m.msg);
  assert.ok(msgsAfterReady.some((m) => m.dmrunBox && m.dmrunBox.width === 620 && m.dmrunBox.height === 480 - POPOUT_HEADER_HEIGHT));
  assert.ok(msgsAfterReady.some((m) => typeof m.dmrunMuted === 'boolean'));
  const replayedOutputs = msgsAfterReady.filter((m) => m.dmrunOutput).map((m) => decodeURIComponent(m.dmrunOutput.text));
  assert.equal(replayedOutputs.length, 3);
  assert.match(replayedOutputs[0], /asset\/stylesheet/);
  assert.match(replayedOutputs[1], /"throttle":50/);
  assert.match(replayedOutputs[2], /"throttle":75/);

  // Live updates while popped out route to popup iframe and update title/winget/locale.
  pop.postedToFrame.length = 0;
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-1:update', text: enc({ type: 'data', payload: { throttle: 95 } }) });
  assert.equal(pop.postedToFrame.length, 1);
  assert.match(decodeURIComponent(pop.postedToFrame[0].msg.dmrunOutput.text), /"throttle":95/);

  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'title=Shuttle Helm Online' });
  assert.equal(pop.popWin.document.title, 'Shuttle Helm Online');
  assert.equal(pop.popWin.document.querySelector('.dmrun-popout-title').textContent, 'Shuttle Helm Online');

  // winget returns accurate popup bounds and is-visible=true.
  const wg = shell.winget('tgui-window-1', ['pos', 'size', 'inner-size', 'outer-size', 'is-visible']);
  assert.equal(wg['is-visible'], true);
  assert.deepEqual(wg.pos, { x: 1960, y: 120 });
  assert.deepEqual(wg.size, { x: 620, y: 480 - POPOUT_HEADER_HEIGHT });
  assert.deepEqual(wg['outer-size'], { x: 636, y: 518 });

  // Popup -> host topic & storage reply work seamlessly.
  pop.postedToFrame.length = 0;
  pop.emitFromFrame({ dmrunTopic: '?tgui=1&action=burn', generation: 2 });
  assert.ok(sent.some((m) => m.t === 'topic' && m.href === '?tgui=1&action=burn' && m.window === 'tgui-window-1'));
  pop.emitFromFrame({ dmrunStorage: { id: 7, op: 'set', key: 'helm-zoom', value: '2' }, generation: 2 });
  pop.emitFromFrame({ dmrunStorage: { id: 8, op: 'get', key: 'helm-zoom' }, generation: 2 });
  assert.ok(pop.postedToFrame.some((m) => m.msg.dmrunStorageReply?.id === 8 && m.msg.dmrunStorageReply?.value === '2'));

  // Popup resize pushes updated dmrunBox & dmrunBoxCommitted.
  pop.postedToFrame.length = 0;
  pop.popWin.innerWidth = 900;
  pop.popWin.innerHeight = 700;
  pop.popWin.dispatchEvent(new pop.popWin.Event('resize'));
  assert.ok(pop.postedToFrame.some((m) => m.msg.dmrunBox?.width === 900 && m.msg.dmrunBox?.height === 700 - POPOUT_HEADER_HEIGHT));
  assert.ok(pop.postedToFrame.some((m) => m.msg.dmrunBoxCommitted?.width === 900));

  // Locale change updates dock-back button label live.
  setLocale('zh-Hans');
  assert.equal(pop.popWin.document.querySelector('.dmrun-popout-dock span').textContent, text('windowDockBack'));

  // Dock back! Clicking dock button closes popup, restores in-page .win, and replays latest throttle:95!
  pop.popWin.document.querySelector('.dmrun-popout-dock').click();
  assert.equal(pop.isClosed(), true);
  assert.equal(w.popout, undefined);
  assert.equal(w.box.classList.contains('win-popped-out'), false);
  assert.equal(w.box.inert, false);
  assert.equal(shell.shown(w), true);

  // Trigger in-page restored frame ready -> must receive replayed assets + update + throttle:95!
  const restoredMsgs = inPageMessages.get(w.frame);
  assert.ok(restoredMsgs);
  window.dispatchEvent(new window.MessageEvent('message', {
    data: { dmrunDocumentLoaded: 3 },
    source: w.frame.contentWindow,
  }));
  const dockedReplays = restoredMsgs.filter((m) => m.dmrunOutput).map((m) => decodeURIComponent(m.dmrunOutput.text));
  assert.ok(dockedReplays.some((s) => s.includes('asset/stylesheet')));
  assert.ok(dockedReplays.some((s) => s.includes('"throttle":95')));

  // Pop out a second time and simulate user closing OS popup window directly -> sends TGUI close topic & hides pooled slot!
  sent.length = 0;
  shell.popOutWindow('tgui-window-1');
  assert.equal(openedPopups.length, 2);
  openedPopups[1].simulateUserOsClose();
  assert.equal(w.popout, undefined);
  assert.equal(shell.shown(w), false);
  assert.ok(sent.some((m) => m.t === 'topic' && m.href === '?tgui=1&window_id=tgui-window-1&type=close'));
  assert.ok(shell.windows.has('tgui-window-1'), 'pooled TGUI window stays registered & warm for reuse');
});

test('framed browse() pop-out preserves .win-bar button order, closes on OS X, handles popup-blocked toast, and closes orphans on beforeunload', (t) => {
  const { window, document, shell, sent } = installNativeShellDom(t);
  setLocale('en');

  // 1) Popup blocked -> emits friendly warning toast & keeps in-page window intact!
  window.open = () => null;
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=crew_book;title=Crew Manual;size=460x360',
    html: '<html><body><h1>Manual</h1></body></html>',
  });
  const book = shell.windows.get('crew_book');
  assert.ok(book);
  const bar = book.box.querySelector('.win-bar');
  assert.ok(bar);
  // children[0] = title span, children[1] = recenter (preserved!), children[2] = popOut!
  assert.equal(bar.children[1].getAttribute('aria-label'), 'Center window');
  assert.equal(bar.children[2], book.popOutButton);

  assert.equal(shell.popOutWindow('crew_book'), false);
  assert.equal(book.popout, undefined);
  assert.equal(shell.shown(book), true);
  assert.match(document.getElementById('toast-text').textContent, /Popup blocked/i);

  // 2) Allow pop-out -> click titlebar pop-out button, then close OS window -> runs on-close & removes window!
  const popups = [];
  window.open = () => {
    const m = createMockPopupDom(window, 500, 400);
    popups.push(m);
    return m.popWin;
  };
  shell.handleHostMessage({ t: 'winset', control: 'crew_book', params: 'on-close=.closed_book' });
  book.popOutButton.click();
  assert.equal(popups.length, 1);
  assert.ok(book.popout);

  // Reload HTML via browse() while popped out updates popup iframe in place.
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=crew_book;title=Crew Manual p2;size=460x360',
    html: '<html><body><h1>Page 2</h1></body></html>',
  });
  assert.match(popups[0].popWin.document.getElementById('dmrun-popout-frame').srcdoc, /Page 2/);

  popups[0].simulateUserOsClose();
  assert.ok(sent.some((m) => m.t === 'command' && m.text === '.closed_book'));
  assert.equal(shell.windows.has('crew_book'), false);

  // 3) Main window beforeunload closes ALL open pop-out windows (no orphan OS windows!).
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=pda_notes;title=Notes;size=400x300',
    html: '<html><body>Notes</body></html>',
  });
  shell.popOutWindow('pda_notes');
  assert.equal(popups.length, 2);
  assert.equal(popups[1].isClosed(), false);

  window.dispatchEvent(new window.Event('beforeunload'));
  assert.equal(popups[1].isClosed(), true);
});

test('WebGameHostAdapter popup-blocked notice renders ephemeral localized toast cleanly', (t) => {
  const html = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  const dom = new JSDOM(html, {
    url: 'http://127.0.0.1:45123/',
    virtualConsole: new VirtualConsole(),
  });
  const { window } = dom;
  const { document } = window;
  const prevGlobals = {
    window: globalThis.window,
    document: globalThis.document,
    location: globalThis.location,
    innerWidth: globalThis.innerWidth,
    innerHeight: globalThis.innerHeight,
    AbortController: globalThis.AbortController,
    MutationObserver: globalThis.MutationObserver,
  };
  Object.assign(globalThis, {
    window,
    document,
    location: window.location,
    innerWidth: 1280,
    innerHeight: 720,
    AbortController: window.AbortController,
    MutationObserver: window.MutationObserver,
  });
  window.open = () => null;

  class TestWebShell extends InGameShellController {
    connected = true;
    fullscreen = false;
    muted = false;
    mode = 'ingame';
    fontsReady = () => {};
    appendChat = bindChatHistory(this.outEl);
    send() {}
    runCommand() {}
    focusMap() {}
    setSidebarWidth() {}
    setSidebarCollapsed() {}
    releaseFrameWalk() {}
    refreshInputMode() {}
    focusPanelControl() {}
    canSendLine() { return true; }
  }

  setLocale('zh-Hans');
  const host = new WebGameHostAdapter(document, () => {});
  const ctrl = new TestWebShell(host);
  t.after(() => {
    ctrl.listeners.abort();
    dom.window.close();
    for (const [k, v] of Object.entries(prevGlobals)) {
      if (v === undefined) delete globalThis[k];
      else globalThis[k] = v;
    }
  });

  ctrl.browse('window=notes;title=Notes;size=360x280', '<html><body>Hello</body></html>');
  assert.equal(ctrl.popOutWindow('notes'), false);
  const toast = document.querySelector('.dmrun-notice-toast');
  assert.ok(toast, 'Web shell should show .dmrun-notice-toast when browser blocks popup');
  assert.match(toast.textContent, /拦截了弹出窗口/);
});

test('isDragZonePayload accepts optional non-negative rightInset and pillTop and rejects invalid values', () => {
  assert.equal(isDragZonePayload(null), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: 0 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: 36 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: 72, pillTop: 4 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: 253, pillTop: 1 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, pillTop: 0 }), true);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: -1 }), false);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: Number.NaN }), false);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, rightInset: '36' }), false);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, pillTop: -1 }), false);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, pillTop: Number.NaN }), false);
  assert.equal(isDragZonePayload({ x: 45, y: 0, width: 200, height: 32, pillTop: '4' }), false);
});

test('dmrunDragZoneTracker measures TitleBar rightInset and pillTop dynamically at 100% DPI and 125% DPI zoomed TGUI', () => {
  const html = prepareDocument(
    `<!doctype html><html><head></head><body>
      <div class="TitleBar">
        <div class="TitleBar__dragZone"></div>
        <div class="TitleBar__statusIcon TitleBar__clickable"></div>
        <div class="TitleBar__title">Engineering</div>
        <div class="TitleBar__minimize" hidden>−</div>
        <div class="TitleBar__close TitleBar__clickable">×</div>
      </div>
    </body></html>`,
    { selfManaged: true, box: { getBoundingClientRect: () => ({ left: 0, top: 0, width: 400, height: 300 }) }, frame: { getBoundingClientRect: () => ({ width: 400, height: 300 }) } },
    51,
    '',
    { x: 100, y: 80, width: 400, height: 300, vw: 1280, vh: 720, top: 0, requestedWidth: 400, requestedHeight: 300 },
    ['tgui-window-inset'],
  );
  const dom = new JSDOM(html, {
    url: 'http://127.0.0.1:45123/',
    virtualConsole: new VirtualConsole(),
  });
  try {
    const w = dom.window;
    const d = w.document;
    const titleBar = d.querySelector('.TitleBar');
    const dragZone = d.querySelector('.TitleBar__dragZone');
    const statusIcon = d.querySelector('.TitleBar__statusIcon');
    const titleEl = d.querySelector('.TitleBar__title');
    const minimizeEl = d.querySelector('.TitleBar__minimize');
    const closeEl = d.querySelector('.TitleBar__close');

    titleBar.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 32, width: 400, height: 32 });
    dragZone.getBoundingClientRect = () => ({ left: 0, top: 0, right: 364, bottom: 32, width: 364, height: 32 });
    statusIcon.getBoundingClientRect = () => ({ left: 4, top: 4, right: 32, bottom: 28, width: 28, height: 24 });
    titleEl.getBoundingClientRect = () => ({ left: 40, top: 6, right: 356, bottom: 26, width: 316, height: 20 });
    minimizeEl.getBoundingClientRect = () => ({ left: 328, top: 0, right: 364, bottom: 32, width: 36, height: 32 });
    closeEl.getBoundingClientRect = () => ({ left: 364, top: 0, right: 400, bottom: 32, width: 36, height: 32 });
    d.elementFromPoint = () => dragZone;

    const posted = [];
    const parentBridge = { postMessage(data) { posted.push(data); } };
    const winTarget = new EventTarget();
    const sb = {
      EventTarget: class extends EventTarget {},
      URL,
      URLSearchParams,
      location: { href: 'about:srcdoc', assign() {}, replace() {} },
      document: d,
      Element: w.Element,
      HTMLElement: w.HTMLElement,
      getComputedStyle: w.getComputedStyle.bind(w),
      screen: {},
      console: { log() {}, warn() {}, error() {} },
      parent: parentBridge,
      frameElement: null,
      innerWidth: 400,
      innerHeight: 300,
      XMLHttpRequest: function () {},
      MouseEvent: w.MouseEvent,
      SubmitEvent: class extends Event {},
      HTMLFormElement: undefined,
      MutationObserver: undefined,
      setTimeout: (fn) => { fn(); return 1; },
      clearTimeout() {},
      requestAnimationFrame: (fn) => { fn(0); return 1; },
      navigation: undefined,
      addEventListener(type, fn, opts) { winTarget.addEventListener(type, fn, opts); },
      removeEventListener(type, fn, opts) { winTarget.removeEventListener(type, fn, opts); },
      dispatchWindowMessage(data) {
        const ev = new Event('message');
        ev.source = parentBridge;
        ev.data = data;
        winTarget.dispatchEvent(ev);
      },
    };
    sb.XMLHttpRequest.prototype = {
      open() {},
      send() {},
      setRequestHeader() {},
      get status() { return 200; },
      get statusText() { return 'OK'; },
      get responseText() { return ''; },
      get response() { return ''; },
    };
    sb.window = sb;
    const ctx = vm.createContext(sb);
    for (const s of d.querySelectorAll('script')) {
      if (s.textContent) vm.runInContext(s.textContent, ctx);
    }

    // 1) 100% DPI close-only TGUI TitleBar: hidden minimize + left-side statusIcon ignored -> rightInset === 36, pillTop === 4.
    const first = posted.filter((m) => m && 'dmrunDragZone' in m).pop();
    assert.deepEqual(JSON.parse(JSON.stringify(first.dmrunDragZone)), {
      x: 40,
      y: 0,
      width: 316,
      height: 32,
      rightInset: 36,
      pillTop: 4,
    });

    // 2) 100% DPI reveal minimize button -> key changes and rightInset updates to 72 (minimize 36 + close 36).
    posted.length = 0;
    minimizeEl.hidden = false;
    sb.dispatchWindowMessage({ dmrunSyncSubmaps: true, generation: 51 });
    const withMin = posted.filter((m) => m && 'dmrunDragZone' in m).pop();
    assert.deepEqual(JSON.parse(JSON.stringify(withMin.dmrunDragZone)), {
      x: 40,
      y: 0,
      width: 316,
      height: 32,
      rightInset: 72,
      pillTop: 4,
    });

    // 3) 100% DPI hide all right-side buttons -> falls back to hostRight - dRect.right (400 - 380 = 20).
    posted.length = 0;
    minimizeEl.hidden = true;
    closeEl.hidden = true;
    dragZone.getBoundingClientRect = () => ({ left: 0, top: 0, right: 380, bottom: 32, width: 380, height: 32 });
    sb.dispatchWindowMessage({ dmrunSyncSubmaps: true, generation: 51 });
    const fallback = posted.filter((m) => m && 'dmrunDragZone' in m).pop();
    assert.deepEqual(JSON.parse(JSON.stringify(fallback.dmrunDragZone)), {
      x: 40,
      y: 0,
      width: 316,
      height: 32,
      rightInset: 20,
      pillTop: 4,
    });

    // 4) 125% DPI zoomed TGUI (document.body.style.zoom = "80%" inside 1040px iframe):
    // .TitleBar spans 0..832px, .TitleBar__close starts at 787px -> rightInset = 1040 - 787 = 253, pillTop = 1.
    posted.length = 0;
    closeEl.hidden = false;
    titleBar.getBoundingClientRect = () => ({ left: 0, top: 0, right: 832, bottom: 25.6, width: 832, height: 25.6 });
    dragZone.getBoundingClientRect = () => ({ left: 0, top: 0, right: 787, bottom: 25.6, width: 787, height: 25.6 });
    statusIcon.getBoundingClientRect = () => ({ left: 3, top: 3, right: 26, bottom: 22, width: 23, height: 19 });
    titleEl.getBoundingClientRect = () => ({ left: 32, top: 5, right: 780, bottom: 21, width: 748, height: 16 });
    closeEl.getBoundingClientRect = () => ({ left: 787, top: 0, right: 832, bottom: 25.6, width: 45, height: 25.6 });
    sb.dispatchWindowMessage({
      dmrunBox: { x: 100, y: 80, width: 1040, height: 760, vw: 1920, vh: 1080, top: 0, requestedWidth: 1040, requestedHeight: 760 },
      generation: 51,
      geometrySequence: 1,
      geometryRevision: 1,
    });
    const zoomed125 = posted.filter((m) => m && 'dmrunDragZone' in m).pop();
    assert.deepEqual(JSON.parse(JSON.stringify(zoomed125.dmrunDragZone)), {
      x: 32,
      y: 0,
      width: 748,
      height: 25,
      rightInset: 253,
      pillTop: 1,
    });

    // 5) 125% DPI zoomed TGUI fallback without visible right-side controls uses hostRight - dRect.right (1040 - 800 = 240).
    posted.length = 0;
    closeEl.hidden = true;
    dragZone.getBoundingClientRect = () => ({ left: 0, top: 0, right: 800, bottom: 25.6, width: 800, height: 25.6 });
    sb.dispatchWindowMessage({ dmrunSyncSubmaps: true, generation: 51 });
    const zoomedFallback = posted.filter((m) => m && 'dmrunDragZone' in m).pop();
    assert.deepEqual(JSON.parse(JSON.stringify(zoomedFallback.dmrunDragZone)), {
      x: 32,
      y: 0,
      width: 748,
      height: 25,
      rightInset: 240,
      pillTop: 1,
    });
  } finally {
    dom.window.close();
  }
});

test('.win-popout-pill positions dynamically from rightInset and pillTop across 100% and 125% DPI, clamps drag strip, and defaults to 42px in both shells', (t) => {
  const nativeCss = readFileSync(new URL('../src/native-shell.css', import.meta.url), 'utf8');
  const webHtml = readFileSync(new URL('../index.html', import.meta.url), 'utf8');
  assert.match(nativeCss, /\.win-popout-pill\s*\{[^}]*\bright:\s*42px;/);
  assert.match(webHtml, /\.win-popout-pill\s*\{[^}]*\bright:\s*42px;/);

  const { window, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-pill;file=tgui.html;titlebar=0;size=400x300',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-pill', params: 'is-visible=true' });
  const w = shell.windows.get('tgui-window-pill');
  assert.ok(w && w.popOutPill);
  assert.equal(w.popOutPill.style.right, '', 'before dmrunDragZone, CSS default (42px) applies');
  assert.equal(w.popOutPill.style.top, '', 'before dmrunDragZone, CSS default (4px) applies');

  const emitDragZone = (dmrunDragZone) => {
    window.dispatchEvent(new window.MessageEvent('message', {
      data: { dmrunDragZone, generation: 1 },
      source: w.frame.contentWindow,
    }));
  };

  // 1) 100% DPI close-only (rightInset: 36, pillTop: 4) -> pill right: 42px, top: 4px; drag strip clamped so right edge <= 400 - 42 - 24 - 4 = 330.
  emitDragZone({ x: 40, y: 0, width: 320, height: 32, rightInset: 36, pillTop: 4 });
  assert.equal(w.popOutPill.style.right, '42px');
  assert.equal(w.popOutPill.style.top, '4px');
  assert.ok(w.dragStrip);
  assert.equal(w.dragStrip.style.display, '');
  assert.equal(w.dragStrip.style.left, '40px');
  assert.equal(w.dragStrip.style.width, '290px', 'strip right edge (40 + 290 = 330) must clear popout pill');

  // 2) 100% DPI minimize + close (rightInset: 72, pillTop: 4) -> pill right: 78px; drag strip clamped to 400 - 78 - 24 - 4 - 40 = 254.
  emitDragZone({ x: 40, y: 0, width: 320, height: 32, rightInset: 72, pillTop: 4 });
  assert.equal(w.popOutPill.style.right, '78px');
  assert.equal(w.popOutPill.style.top, '4px');
  assert.equal(w.dragStrip.style.width, '254px', 'strip right edge (40 + 254 = 294) must clear shifted popout pill');

  // 3) 125% DPI zoomed TGUI (1040px window, tbRect.right = 832, close.left = 787 -> rightInset: 253, pillTop: 1):
  // pill right: 259px (right edge at 1040 - 259 = 781px, 6px left of close at 787px), top: 1px;
  // drag strip right edge clamped to 1040 - 259 - 24 - 4 = 753px -> width = 753 - 32 = 721px.
  shell.floating.setViewport({ width: 1280, height: 800, top: 0 });
  shell.resizeWindow(w, 1040, 760);
  emitDragZone({ x: 32, y: 0, width: 748, height: 25, rightInset: 253, pillTop: 1 });
  assert.equal(w.popOutPill.style.right, '259px');
  assert.equal(w.popOutPill.style.top, '1px');
  assert.equal(w.dragStrip.style.left, '32px');
  assert.equal(w.dragStrip.style.width, '721px', 'strip right edge (32 + 721 = 753) must clear zoomed popout pill');

  // 4) No right-side buttons (rightInset: 0, no pillTop) -> pill right clamped to minimum 8px, top cleared to CSS default.
  shell.resizeWindow(w, 400, 300);
  emitDragZone({ x: 40, y: 0, width: 200, height: 32, rightInset: 0 });
  assert.equal(w.popOutPill.style.right, '8px');
  assert.equal(w.popOutPill.style.top, '');
  assert.equal(w.dragStrip.style.width, '200px', 'unobstructed zone keeps full width');

  // 5) Very narrow window where drag zone starts past pill left edge -> strip hides, pill right still updates.
  shell.resizeWindow(w, 120, 120);
  emitDragZone({ x: 60, y: 0, width: 40, height: 32, rightInset: 72, pillTop: 2 });
  assert.equal(w.popOutPill.style.right, '78px');
  assert.equal(w.popOutPill.style.top, '2px');
  assert.equal(w.dragStrip.style.display, 'none', 'zero-width clamped drag strip must stay hidden');

  // 6) dmrunDragZone: null removes inline right & top overrides so CSS defaults take over and hides strip.
  emitDragZone(null);
  assert.equal(w.popOutPill.style.right, '');
  assert.equal(w.popOutPill.style.top, '');
  assert.equal(w.dragStrip.style.display, 'none');
});

test('fb-345: popped-out TGUI window with <ByondUi type=map> mounts submap canvas in popup document, syncs layout, draws live frames, and restores on dock-back/close', (t) => {
  const { window, document, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  setLocale('en');

  const openedPopups = [];
  window.open = () => {
    const mock = createMockPopupDom(window, 640, 520);
    openedPopups.push(mock);
    return mock.popWin;
  };

  // Seed mock icon so drawSubMaps renders live frames synchronously.
  const iconPath = 'icons/turf/fb345_monitor.dmi';
  const mockImg = { width: 32, height: 32, naturalWidth: 32, naturalHeight: 32 };
  icons.set(iconPath, {
    img: mockImg,
    meta: { w: 32, h: 32, cols: 1, states: { '': { i: 0, d: 1, f: 1, delays: [1] } } },
  });
  t.after(() => icons.delete(iconPath));

  // Open a TGUI monitor window containing a <ByondUi type="map"> submap.
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-cam;file=tgui.html;titlebar=0;size=540x440',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-cam', params: 'is-visible=true;title=Entertainment Monitor' });
  shell.handleHostMessage({
    t: 'winset',
    control: 'ent_camera_map',
    params: 'parent=tgui-window-cam;type=map;pos=12,44;size=320x320;is-visible=true',
  });

  const w = shell.windows.get('tgui-window-cam');
  const sub = shell.subMaps.get('ent_camera_map');
  assert.ok(w && sub);
  assert.equal(sub.canvas.parentElement, w.box, 'in-page submap canvas starts inside w.box');
  assert.equal(sub.canvas.ownerDocument, document);

  const draws = [];
  sub.canvas.getContext = () => ({
    fillStyle: '',
    globalAlpha: 1,
    globalCompositeOperation: 'source-over',
    imageSmoothingEnabled: false,
    clearRect: () => {},
    fillRect: () => {},
    setTransform: () => {},
    save: () => {},
    restore: () => {},
    beginPath: () => {},
    rect: () => {},
    clip: () => {},
    drawImage: (img, _sx, _sy, _sw, _sh, dx, dy) => draws.push({ img, dx, dy }),
  });

  // Pop out the monitor window -> canvas must move into popup document's stage container!
  assert.equal(shell.popOutWindow('tgui-window-cam'), true);
  assert.equal(openedPopups.length, 1);
  const pop = openedPopups[0];
  assert.ok(w.popout && !w.popout.closed);
  assert.equal(sub.canvas.parentElement, w.popout.container, 'popped-out submap canvas must mount in popup stage container');
  assert.equal(sub.canvas.ownerDocument, pop.popWin.document, 'popped-out submap canvas must belong to popup document');
  assert.equal(sub.canvas.style.left, '12px');
  assert.equal(sub.canvas.style.top, '44px');
  assert.equal(sub.canvas.style.width, '320px');
  assert.equal(sub.canvas.style.height, '320px');
  assert.equal(sub.canvas.hidden, false);

  // Popped-out iframe reports updated ByondUi placeholder bounds via dmrunSubmap (gen 2).
  pop.emitFromFrame({ dmrunDocumentLoaded: 2 });
  pop.emitFromFrame({
    dmrunSubmap: { id: 'ent_camera_map', pos: [20, 56], size: [400, 360], visible: true, clip: [8, 0, 0, 0] },
    generation: 2,
  });
  assert.equal(sub.canvas.parentElement, w.popout.container);
  assert.equal(sub.canvas.style.left, '20px');
  assert.equal(sub.canvas.style.top, '56px');
  assert.equal(sub.canvas.style.width, '400px');
  assert.equal(sub.canvas.style.height, '360px');
  assert.equal(sub.canvas.style.clipPath, 'inset(8px 0px 0px 0px)');

  // Live submap frames continue drawing to the popped-out canvas cleanly.
  draws.length = 0;
  shell.handleHostMessage({
    t: 'native_submap_ops',
    maps: {
      ent_camera_map: {
        width: 32,
        height: 32,
        iconSize: 32,
        ops: [{
          id: 900, icon: iconPath, state: '', dir: 2, plane: 0, layer: 2, sub: 0, seq: 0,
          tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, abs: [0, 0], mo: 1, screen: true,
        }],
      },
    },
  });
  shell.drawSubMaps(2000);
  assert.ok(draws.length >= 1, 'drawSubMaps must paint frames onto popped-out submap canvas');

  // Dock back -> canvas restores cleanly to w.box in main document before popup closes!
  pop.popWin.document.querySelector('.dmrun-popout-dock').click();
  assert.equal(pop.isClosed(), true);
  assert.equal(w.popout, undefined);
  assert.equal(sub.canvas.parentElement, w.box, 'docking back must restore submap canvas to w.box');
  assert.equal(sub.canvas.ownerDocument, document, 'docking back must adopt canvas back into main document');

  // Pop out a second time and close via OS [X] -> pooled TGUI window restores canvas back to w.box cleanly!
  assert.equal(shell.popOutWindow('tgui-window-cam'), true);
  assert.equal(openedPopups.length, 2);
  assert.equal(sub.canvas.parentElement, w.popout.container);
  openedPopups[1].simulateUserOsClose();
  assert.equal(w.popout, undefined);
  assert.equal(sub.canvas.parentElement, w.box, 'closing pooled pop-out window must restore submap canvas to w.box');
  assert.equal(sub.canvas.ownerDocument, document);
});

test('BYOND-style default standalone owned windows: auto-open frameless TGUI, hide popout pill, reuse warm pool, native drag/resize, framed HTML bar, and live toggle', (t) => {
  const { window, document, shell, sent } = installNativeShellDom(t);
  setLocale('zh-Hans');

  const opened = [];
  window.open = (url, name, features) => {
    const mock = createMockPopupDom(window, 560, 460);
    opened.push({ url, name, features, mock });
    return mock.popWin;
  };

  // 1) Default standaloneGameWindows=true: opening a visible TGUI window opens an authenticated
  //    managed OS slot automatically (`about:blank?dmrun_slot=...&token=test...`) with no popout pill!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-0;file=tgui.html;titlebar=0;display=0;size=560x460',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  assert.equal(opened.length, 0, 'hidden display=0 TGUI pool preload must not spawn OS windows yet');

  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-0', params: 'is-visible=true;title=Chem Dispenser' });
  assert.equal(opened.length, 1, 'showing TGUI window must auto-acquire managed standalone OS slot');
  assert.match(opened[0].url, /^about:blank\?dmrun_slot=slot_1&token=test&hidden=1/);
  const tguiWin = shell.windows.get('tgui-window-0');
  assert.ok(tguiWin && tguiWin.popout && tguiWin.popout.isNativeManaged);
  assert.equal(tguiWin.popout.visible, true);
  assert.equal(tguiWin.popout.slotId, 'slot_1');
  assert.equal(tguiWin.popOutPill, undefined, 'standalone mode hides redundant floating popout pill');
  assert.equal(opened[0].mock.popWin.document.documentElement.dataset.frameless, '1', 'TGUI opens frameless (no double titlebar)');
  assert.match(opened[0].mock.popWin.document.getElementById('dmrun-popout-frame').srcdoc, /window\.__dmrunNativePopout=true/);
  assert.ok(
    sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_show' && m.payload.slotId === 'slot_1' && m.payload.title === 'Chem Dispenser'),
    'must send popout_window_show to native host',
  );

  // 2) TGUI iframe drag & resize handoff forward to native popout_window_drag / popout_window_resize!
  opened[0].mock.emitFromFrame({ dmrunDocumentLoaded: 2 });
  sent.length = 0;
  opened[0].mock.emitFromFrame({ dmrunNativePopoutDrag: true, generation: 2 });
  assert.ok(sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_drag' && m.payload.slotId === 'slot_1'));
  opened[0].mock.emitFromFrame({ dmrunNativePopoutResize: 'se', generation: 2 });
  assert.ok(sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_resize' && m.payload.slotId === 'slot_1' && m.payload.dir === 'se'));

  // 3) Hiding pooled TGUI (is-visible=false) hides the OS slot WITHOUT tearing down or reloading TGUI!
  sent.length = 0;
  const liveFrameBeforeHide = tguiWin.popout.frame;
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-0', params: 'is-visible=false' });
  assert.equal(tguiWin.popout.visible, false);
  assert.equal(shell.shown(tguiWin), false);
  assert.equal(opened[0].mock.isClosed(), false, 'hiding pooled TGUI keeps OS slot alive');
  assert.ok(sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_hide' && m.payload.slotId === 'slot_1'));

  // Reopening reuses the exact same slot & iframe in place with ZERO new window.open()!
  sent.length = 0;
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-0', params: 'size=640x520;is-visible=true;title=Autolathe' });
  assert.equal(opened.length, 1, 'reopening warm TGUI must not call window.open() again');
  assert.equal(tguiWin.popout.frame, liveFrameBeforeHide, 'reopening warm TGUI preserves live loaded iframe');
  assert.equal(tguiWin.popout.visible, true);
  assert.ok(sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_show' && m.payload.slotId === 'slot_1' && m.payload.width === 640));

  // 4) Native OS close (`native_popout_close_requested`) notifies server TGUI close & keeps slot warm!
  sent.length = 0;
  shell.handleHostMessage({ t: 'native_popout_close_requested', slotId: 'slot_1' });
  assert.equal(tguiWin.popout.visible, false);
  assert.ok(sent.some((m) => m.t === 'topic' && m.href === '?tgui=1&window_id=tgui-window-0&type=close'));
  assert.equal(opened[0].mock.isClosed(), false);

  // 5) One-shot framed browse() windows open with single slim bar (`data-frameless="0"`), and closing
  //    returns the slot to NativePopoutPool.idle so the next browse() reuses it with zero window.open()!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=paper_1;title=Crew Note;size=420x320',
    html: '<html><body><p>Hello station</p></body></html>',
  });
  assert.equal(opened.length, 2);
  const paper1 = shell.windows.get('paper_1');
  assert.ok(paper1 && paper1.popout && paper1.popout.slotId === 'slot_2');
  assert.equal(opened[1].mock.popWin.document.documentElement.dataset.frameless, '0', 'framed HTML shows slim titlebar');
  shell.handleHostMessage({ t: 'browse', options: 'window=paper_1', html: '' });
  assert.equal(shell.windows.has('paper_1'), false);
  assert.equal(opened[1].mock.isClosed(), false, 'closed browse() slot stays warm in idle pool');

  shell.handleHostMessage({
    t: 'browse',
    options: 'window=paper_2;title=Note 2;size=400x300',
    html: '<html><body><p>Second note</p></body></html>',
  });
  assert.equal(opened.length, 2, 'second browse() reuses idle slot_2 with ZERO window.open()');
  const paper2 = shell.windows.get('paper_2');
  assert.ok(paper2 && paper2.popout && paper2.popout.slotId === 'slot_2');

  // 6) tgui_say and tooltip stay in-page even in standalone mode!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui_say;file=tgui.html;titlebar=0;size=240x40',
    html: '<html><body>say</body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui_say', params: 'is-visible=true' });
  assert.equal(shell.windows.get('tgui_say').popout, undefined, 'tgui_say must remain in-page');

  // 7) Live toggle standaloneGameWindows=false docks visible standalone windows back in-page and restores popout controls!
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  assert.equal(paper2.popout, undefined, 'toggling off docks standalone windows back in-page');
  assert.equal(shell.shown(paper2), true);
  assert.equal(paper2.popOutButton.hidden, false, 'manual popout button reappears in embedded mode');

  // Toggling back ON pops visible windows right back out!
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });
  assert.ok(paper2.popout && paper2.popout.isNativeManaged && paper2.popout.visible);
  assert.equal(paper2.popOutButton.hidden, true);
  assert.ok(document.body);
});

test('P0 #1 & #2: popped-out browserBox uses OS screen availWidth/availHeight (never crushes vw/vh to popup size) and isMapOnlyWindow returns false', (t) => {
  const { window, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });

  const opened = [];
  window.open = () => {
    const mock = createMockPopupDom(window, 420, 320);
    Object.defineProperty(mock.popWin, 'screen', {
      value: { availWidth: 2560, availHeight: 1440 },
      configurable: true,
    });
    opened.push(mock);
    return mock.popWin;
  };

  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-big;file=tgui.html;titlebar=0;size=420x320',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-big', params: 'is-visible=true;title=Large Panel' });

  const w = shell.windows.get('tgui-window-big');
  assert.ok(w && w.popout && !w.popout.closed);

  // P0 #2: Even though w.frame is a blank placeholder without srcdoc/src, isMapOnlyWindow must be false!
  assert.equal(w.frame.hasAttribute('srcdoc'), false);
  assert.equal(shell.isMapOnlyWindow(w), false);
  assert.equal(shell.canPopOut(w), true);

  // P0 #1: browserBox reports popup screen's 2560x1440 as vw/vh, NOT 420x320!
  const box1 = shell.browserBox(w);
  assert.equal(box1.width, 420);
  assert.equal(box1.height, 320);
  assert.equal(box1.vw, 2560);
  assert.equal(box1.vh, 1440);

  // Fallback to host window.screen when popup screen reports 0x0.
  Object.defineProperty(opened[0].popWin, 'screen', { value: { availWidth: 0, availHeight: 0 }, configurable: true });
  Object.defineProperty(window, 'screen', { value: { availWidth: 3440, availHeight: 1400 }, configurable: true });
  const box2 = shell.browserBox(w);
  assert.equal(box2.vw, 3440);
  assert.equal(box2.vh, 1400);

  // Fallback to 1920x1080 when both screens report 0x0, and clamp >= b.width / b.height!
  Object.defineProperty(window, 'screen', { value: { availWidth: 0, availHeight: 0 }, configurable: true });
  const box3 = shell.browserBox(w);
  assert.equal(box3.vw, 1920);
  assert.equal(box3.vh, 1080);

  opened[0].popWin.innerWidth = 2200;
  opened[0].popWin.innerHeight = 1200;
  const box4 = shell.browserBox(w);
  assert.equal(box4.vw, 2200);
  assert.equal(box4.vh, 1200);
});

test('P0 #3: canPopOutWindow strips dot prefixes for protected panels and upgradeWindowToOverlay reloads popped-out content cleanly', (t) => {
  // Dot-prefixed and bare protected windows must never pop out.
  for (const blocked of [
    'tgui_say', 'mainwindow.tgui_say', 'mapwindow.TGUI_SAY',
    'tooltip', 'mapwindow.tooltip',
    'asset_cache_browser', 'mainwindow.asset_cache_browser',
    'escape_menu', 'mapwindow.escape_menu',
    'title_browser', 'mapwindow.title_browser',
    'nova_title_browser', 'mapwindow.nova_title_browser',
    'commandbar_spy', 'mainwindow.commandbar_spy',
  ]) {
    assert.equal(canPopOutWindow({ id: blocked, hasHtml: true }), false, `${blocked} must be rejected`);
  }
  assert.equal(canPopOutWindow({ id: 'custom.tgui-window-1', hasHtml: true }), true);

  // upgradeWindowToOverlay on an actively popped-out window closes popup, removes win-popped-out,
  // reloads w.frame from cache with replay queue, and restores submap canvas!
  const { window, document, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });
  const opened = [];
  window.open = () => {
    const mock = createMockPopupDom(window, 600, 480);
    opened.push(mock);
    return mock.popWin;
  };

  shell.handleHostMessage({
    t: 'browse',
    options: 'window=custom_overlay_panel;title=Title Screen;size=600x480',
    html: '<html><body><h1>Welcome Aboard</h1></body></html>',
  });
  shell.handleHostMessage({
    t: 'winset',
    control: 'overlay_cam',
    params: 'parent=custom_overlay_panel;type=map;pos=10,10;size=200x200;is-visible=true',
  });
  const w = shell.windows.get('custom_overlay_panel');
  const sub = shell.subMaps.get('overlay_cam');
  assert.ok(w && w.popout && !w.popout.closed);
  assert.equal(sub.canvas.parentElement, w.popout.container);

  // Skin arrives classifying custom_overlay_panel as a map overlay -> upgradeWindowToOverlay!
  shell.upgradeWindowToOverlay(w, {
    id: 'custom_overlay_panel',
    pos: [0, 0],
    size: [1280, 720],
    anchor1: [0, 0],
    anchor2: [100, 100],
    design: [1280, 720],
    visible: true,
    transparent: false,
  });

  assert.equal(w.popout, undefined);
  assert.equal(w.box.classList.contains('win-popped-out'), false);
  assert.equal(w.box.classList.contains('overlay'), true);
  assert.equal(w.box.parentElement, document.getElementById('overlays'));
  assert.match(w.frame.srcdoc, /Welcome Aboard/, 'upgraded overlay must reload cached HTML into in-page frame');
  assert.equal(sub.canvas.parentElement, w.box, 'submap canvas must be restored to overlay box');
  assert.equal(sub.canvas.ownerDocument, document);
});

test('P0 (Perf): hidden kept standalone TGUI windows are LRU-capped at MAX_HIDDEN_KEPT_POPOUTS=2, generic frameless browse() releases immediately, and MAX_NATIVE_POPOUT_POOL=2', (t) => {
  assert.equal(MAX_HIDDEN_KEPT_POPOUTS, 2);
  assert.equal(MAX_NATIVE_POPOUT_POOL, 2);

  const { window, shell, sent } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });

  const opened = [];
  window.open = (url) => {
    const mock = createMockPopupDom(window, 500, 400);
    opened.push({ url, mock });
    return mock.popWin;
  };

  // Open 3 TGUI windows in standalone mode.
  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));
  for (const idx of [1, 2, 3]) {
    const id = `tgui-window-${idx}`;
    shell.handleHostMessage({
      t: 'browse',
      options: `window=${id};file=tgui.html;titlebar=0;display=0;size=500x400`,
      html: `<html><body>TGUI ${idx}</body></html>`,
    });
    shell.handleHostMessage({ t: 'output', control: `${id}:update`, text: enc({ type: 'asset/stylesheet', payload: `tgui-${idx}.css` }) });
    shell.handleHostMessage({ t: 'winset', control: id, params: `is-visible=true;title=Panel ${idx}` });
  }
  assert.equal(opened.length, 3);
  const w1 = shell.windows.get('tgui-window-1');
  const w2 = shell.windows.get('tgui-window-2');
  const w3 = shell.windows.get('tgui-window-3');

  // Hide w1, then w2 -> both kept warm (<= 2).
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'is-visible=false' });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-2', params: 'is-visible=false' });
  assert.ok(w1.popout && !w1.popout.visible);
  assert.ok(w2.popout && !w2.popout.visible);
  assert.ok(typeof w1.popoutHiddenAt === 'number' && typeof w2.popoutHiddenAt === 'number');
  assert.ok(w2.popoutHiddenAt > w1.popoutHiddenAt);

  // Hide w3 -> exceeds MAX_HIDDEN_KEPT_POPOUTS (2) -> oldest hidden w1 is evicted!
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-3', params: 'is-visible=false' });
  assert.equal(w1.popout, undefined, 'oldest hidden TGUI popout must be LRU-evicted');
  assert.equal(w1.popoutHiddenAt, undefined);
  assert.equal(w1.box.classList.contains('win-popped-out'), false);
  assert.equal(w1.box.classList.contains('win-hidden'), true);
  assert.ok(w1.lastHtml && w1.replayBuffer, 'evicted window retains lastHtml & replayBuffer for clean reopen');
  assert.ok(w2.popout && !w2.popout.visible, 'w2 remains warm');
  assert.ok(w3.popout && !w3.popout.visible, 'w3 remains warm');

  // Reopen evicted w1 -> reuses idle pool slot with ZERO new window.open() and replays cached assets!
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-1:update', text: enc({ type: 'update', payload: { data: { revived: true } } }) });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'is-visible=true;title=Panel 1 Revived' });
  assert.equal(opened.length, 3, 'reopening evicted TGUI must reuse idle slot from pool');
  assert.ok(w1.popout && w1.popout.visible);
  const w1Mock = opened.find((o) => o.mock.popWin === w1.popout.popup).mock;
  const w1State = shell.frameOutput.get(w1.popout.frame);
  w1Mock.postedToFrame.length = 0;
  w1Mock.emitFromFrame({ dmrunDocumentLoaded: w1State.gen });
  const replayed = w1Mock.postedToFrame.filter((m) => m.msg.dmrunOutput).map((m) => decodeURIComponent(m.msg.dmrunOutput.text));
  assert.ok(replayed.some((s) => s.includes('tgui-1.css')));
  assert.ok(replayed.some((s) => s.includes('"revived":true')));

  // Generic frameless browse() window (NOT selfManaged) must NOT keep warm OS slot on hide or user close!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=frameless_note;titlebar=0;size=400x300',
    html: '<html><body>Frameless note</body></html>',
  });
  const note = shell.windows.get('frameless_note');
  assert.ok(note && note.popout && !note.selfManaged);
  shell.handleHostMessage({ t: 'winset', control: 'frameless_note', params: 'is-visible=false' });
  assert.equal(note.popout, undefined, 'hiding generic frameless browse() must release its OS slot immediately');

  // Reopen frameless_note and close via native OS close -> also releases OS slot immediately.
  shell.handleHostMessage({ t: 'winset', control: 'frameless_note', params: 'is-visible=true' });
  assert.ok(note.popout);
  const noteSlotId = note.popout.slotId;
  shell.handleHostMessage({ t: 'native_popout_close_requested', slotId: noteSlotId });
  assert.equal(note.popout, undefined, 'closing generic frameless browse() must release its OS slot immediately');

  // Verify warm TGUI user close updates controlVisible and sends winset_sync is-visible=false,
  // and after warm reopen a subsequent TGUI winset(is-visible=false) actually hides the window!
  sent.length = 0;
  const w1SlotId = w1.popout.slotId;
  shell.handleHostMessage({ t: 'native_popout_close_requested', slotId: w1SlotId });
  assert.equal(w1.popout.visible, false);
  assert.equal(shell.controlVisible.get('tgui-window-1'), false);
  assert.ok(sent.some((m) => m.t === 'winset_sync' && m.control === 'tgui-window-1' && m.params === 'is-visible=false'));

  // Warm reopen sets popoutVisibleSeen=true -> TGUI calling is-visible=false hides cleanly!
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'is-visible=true' });
  assert.equal(w1.popout.visible, true);
  w1Mock.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-1&is-visible=false', generation: w1State.gen });
  assert.equal(w1.popout.visible, false, 'post-reopen TGUI is-visible=false must hide the warm popout');
});

test('P0 (Perf): NativeShell lazily instantiates LauncherApp only in launcher mode, skips JS prewarm on Windows, and does not hijack Alt+F4 from popouts', (t) => {
  const { window, document, shell, sent } = installNativeShellDom(t);
  const launcherRoot = document.getElementById('launcher-root');

  // 1) In default ingame mode, LauncherApp is NOT instantiated and #launcher-root stays empty!
  assert.equal(shell.launcher, null, 'ingame NativeShell must not eagerly instantiate LauncherApp');
  assert.equal(launcherRoot.children.length, 0, '#launcher-root must stay empty in ingame mode');

  // Host messages arriving in ingame mode are safely cached without throwing or creating LauncherApp.
  shell.handleHostMessage({ t: 'window_state', maximized: true, fullscreen: false, frameless: true, platform: 'windows' });
  shell.handleHostMessage({ t: 'native_settings_state', themeMode: 'light', developerMode: true, standaloneGameWindows: true });
  shell.handleHostMessage({
    t: 'updater_state',
    status: 'available',
    currentVersion: '0.9.0',
    latestVersion: '0.9.2',
    assetName: 'DMRun.exe',
    totalBytes: 1024,
  });
  shell.handleHostMessage({
    t: 'launcher_state',
    version: '0.9.0',
    initialTab: 'studio',
    favorites: [{ name: 'Lazy Station', address: 'https://lazy.example', description: 'Cached', featured: true }],
    recentAddresses: [],
    directory: { loading: false, activeMirror: 'https://dmrun.org/api/v1/servers', error: null, servers: [], discoveredMirrors: [] },
    probes: {},
    sessions: {},
    local: { dir: '', entries: [], error: null, runningDme: null },
    studio: {
      workspace: '',
      remoteUrl: '',
      remoteTokenSet: false,
      detectedWorkspaces: [],
      assetCounts: null,
      engineAvailable: true,
      enginePath: '/usr/bin/dmrun',
      studioDistAvailable: true,
      vscodeExtPath: null,
      fleet: { remote: false, loading: false, error: null, instances: [] },
    },
  });
  assert.equal(shell.launcher, null, 'receiving launcher/settings/window state in ingame mode must keep LauncherApp lazy');

  // 2) On Windows, scheduleStandalonePopoutPrewarm & popOutAllVisibleStandalone must NOT call window.open() to prewarm!
  let openCalls = 0;
  window.open = () => {
    openCalls++;
    return createMockPopupDom(window, 600, 480).popWin;
  };
  shell.handleHostMessage({ t: 'native_session_connected' });
  shell.handleHostMessage({ t: 'native_mode', mode: 'ingame' });
  shell.popOutAllVisibleStandalone();
  assert.equal(openCalls, 0, 'Windows must skip JS popout prewarm because Rust already prewarms WebView2');

  // On Linux, popOutAllVisibleStandalone DOES prewarm 1 hidden idle slot!
  shell.handleHostMessage({ t: 'window_state', maximized: true, fullscreen: false, frameless: true, platform: 'linux' });
  shell.popOutAllVisibleStandalone();
  assert.equal(openCalls, 1, 'Linux should prewarm 1 hidden slot via JS');
  shell.handleHostMessage({ t: 'window_state', maximized: true, fullscreen: false, frameless: true, platform: 'windows' });

  // 3) Alt+F4 forwarded from a popout must NOT hijack into Developer Inspector or emit map_key,
  //    while Shift+F4 from a popout (and Alt+F4 from an in-page frame) still toggle Inspector!
  Object.defineProperty(document, 'hidden', { value: false, configurable: true });
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=dev_panel;title=Dev Panel;size=400x300',
    html: '<html><body>Dev</body></html>',
  });
  const devWin = shell.windows.get('dev_panel');
  assert.ok(devWin && devWin.popout);
  const devMock = (() => {
    const frame = devWin.popout.frame;
    return {
      emit(data) {
        devWin.popout.popup.dispatchEvent(new devWin.popout.popup.MessageEvent('message', {
          data,
          source: frame.contentWindow,
        }));
      },
    };
  })();
  const devState = shell.frameOutput.get(devWin.popout.frame);
  devMock.emit({ dmrunDocumentLoaded: devState.gen });
  let inspectorToggles = 0;
  const origToggleInspector = shell.toggleInspector.bind(shell);
  shell.toggleInspector = () => { inspectorToggles++; origToggleInspector(); };
  sent.length = 0;
  devMock.emit({
    dmrunHotkey: { kind: 'down', code: 'F4', key: 'F4', alt: true, ctrl: false, shift: false, repeat: false },
    generation: devState.gen,
  });
  assert.equal(inspectorToggles, 0, 'Alt+F4 from popout must NOT hijack Developer Inspector');
  assert.equal(sent.some((m) => m.t === 'map_key'), false, 'Alt+F4 from popout must NOT forward as map_key');

  // Shift+F4 from popout in developerMode still toggles Inspector.
  devMock.emit({
    dmrunHotkey: { kind: 'down', code: 'F4', key: 'F4', alt: false, ctrl: false, shift: true, repeat: false },
    generation: devState.gen,
  });
  assert.equal(inspectorToggles, 1);

  // Alt+F4 from an in-page frame (tgui_say stays in-page) still toggles Inspector!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui_say;file=tgui.html;titlebar=0;size=240x40',
    html: '<html><body>Say</body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui_say', params: 'is-visible=true' });
  const sayWin = shell.windows.get('tgui_say');
  const sayState = shell.frameOutput.get(sayWin.frame);
  window.dispatchEvent(new window.MessageEvent('message', {
    data: { dmrunDocumentLoaded: sayState.gen },
    source: sayWin.frame.contentWindow,
  }));
  window.dispatchEvent(new window.MessageEvent('message', {
    data: {
      dmrunHotkey: { kind: 'down', code: 'F4', key: 'F4', alt: true, ctrl: false, shift: false, repeat: false },
      generation: sayState.gen,
    },
    source: sayWin.frame.contentWindow,
  }));
  assert.equal(inspectorToggles, 2, 'Alt+F4 from in-page frame keeps existing Inspector shortcut');

  // 4) Switching to launcher mode lazily creates LauncherApp and replays all cached state!
  shell.handleHostMessage({ t: 'native_mode', mode: 'launcher' });
  assert.ok(shell.launcher !== null, 'switching to launcher mode must lazily instantiate LauncherApp');
  assert.equal(shell.launcher.getTab(), 'studio', 'cached launcher_state must replay on lazy creation');
  assert.equal(document.getElementById('dm-update-banner').hidden, false, 'cached updater_state must replay on lazy creation');
});

test('P0 (Flat Style) & P1: popout CSS/chrome, pointer capture, focus forwarding, reload key shield, window flags, submap cleanup, placement cascadeIndex, direct browse popout, dockBack hidden ghost prevention, and Alt+drag mousedown suppression', (t) => {
  const { window, document, shell, sent } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });

  // 1) Verify flat style CSS tokens, 34px header, valid font declarations, compact 4x4 ne grip, and no double native border.
  assert.equal(POPOUT_HEADER_HEIGHT, 34);
  const opened = [];
  window.open = (url) => {
    const mock = createMockPopupDom(window, 500, 420);
    opened.push({ url, mock });
    return mock.popWin;
  };

  // Direct browse() in standalone mode must NOT double-load srcdoc into hidden in-page w.frame!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=direct_book;title=Direct Book;size=480x360',
    html: '<html><body><p>Direct load</p></body></html>',
  });
  const book = shell.windows.get('direct_book');
  assert.ok(book && book.popout && book.popout.isNativeManaged);
  assert.equal(book.frame.hasAttribute('srcdoc'), false, 'direct standalone browse() must not double-load srcdoc into in-page frame');

  const popDoc = opened[0].mock.popWin.document;
  const styleText = popDoc.querySelector('style').textContent;
  assert.doesNotMatch(styleText, /font:\s*[^;]*\binherit\b/, 'must not contain invalid CSS `font: ... inherit` shorthand');
  assert.match(styleText, /--pop-bar:\s*#cbcbcb;/);
  assert.match(styleText, /--pop-btn:\s*#f1f1f1;/);
  assert.match(styleText, /--pop-btn-hover:\s*#e4e4e4;/);
  assert.match(styleText, /--pop-bg:\s*#dedede;/);
  assert.match(styleText, /--pop-line:\s*#b5b5b5;/);
  assert.match(styleText, /height:\s*34px;/);
  assert.match(styleText, /border-bottom:\s*0;/);
  assert.match(styleText, /\.dmrun-popout-close\s*\{[^}]*width:\s*30px;[^}]*height:\s*26px;/);
  assert.match(styleText, /\.dmrun-popout-close:focus-visible\s*\{/);
  assert.doesNotMatch(styleText, /:root\[data-native-owned="1"\]\s*body\s*\{[^}]*border:/);
  assert.match(styleText, /\.dmrun-popout-resize\[data-dir="ne"\]\s*\{[^}]*width:\s*4px;\s*height:\s*4px;/);

  // 2) Titlebar pointer capture on drag + release on drag start.
  const bar = popDoc.querySelector('.dmrun-popout-bar');
  const captured = [];
  const released = [];
  bar.setPointerCapture = (pid) => captured.push(pid);
  bar.releasePointerCapture = (pid) => released.push(pid);
  sent.length = 0;
  const downEv = new opened[0].mock.popWin.MouseEvent('pointerdown', { button: 0, clientX: 20, clientY: 10, bubbles: true });
  Object.defineProperty(downEv, 'pointerId', { value: 7 });
  bar.dispatchEvent(downEv);
  assert.deepEqual(captured, [7]);
  const moveEv = new opened[0].mock.popWin.MouseEvent('pointermove', { buttons: 1, clientX: 20, clientY: 30, bubbles: true });
  Object.defineProperty(moveEv, 'pointerId', { value: 7 });
  bar.dispatchEvent(moveEv);
  assert.deepEqual(released, [7]);
  assert.ok(sent.some((m) => m.t === 'native_action' && m.action === 'popout_window_drag'));

  // 3) Popup focus forwards into iframe contentWindow (except when bar button is focused),
  //    and bubble-phase keydown blocks F5 / Ctrl+R / Ctrl+W!
  let frameFocusCount = 0;
  book.popout.frame.contentWindow.focus = () => { frameFocusCount++; };
  opened[0].mock.popWin.dispatchEvent(new opened[0].mock.popWin.Event('focus'));
  assert.equal(frameFocusCount, 1);
  const closeBtn = popDoc.querySelector('.dmrun-popout-close');
  closeBtn.focus();
  opened[0].mock.popWin.dispatchEvent(new opened[0].mock.popWin.Event('focus'));
  assert.equal(frameFocusCount, 1, 'must not steal focus from focused bar button');

  for (const init of [
    { code: 'F5', key: 'F5' },
    { code: 'KeyR', key: 'r', ctrlKey: true },
    { code: 'KeyW', key: 'w', ctrlKey: true },
  ]) {
    const kev = new opened[0].mock.popWin.KeyboardEvent('keydown', { ...init, bubbles: true, cancelable: true });
    opened[0].mock.popWin.dispatchEvent(kev);
    assert.equal(kev.defaultPrevented, true, `${init.code} must be blocked in popout`);
  }

  // 4) winset can-close=0 & can-resize=0 toggle close button & resize grips via setWindowFlags!
  shell.handleHostMessage({ t: 'winset', control: 'direct_book', params: 'can-close=0;can-resize=0' });
  assert.equal(closeBtn.hidden, true);
  const grips = Array.from(popDoc.querySelectorAll('.dmrun-popout-resize'));
  assert.equal(grips.length, 8);
  assert.ok(grips.every((g) => g.hidden === true));
  shell.handleHostMessage({ t: 'winset', control: 'direct_book', params: 'can-close=1;can-resize=1' });
  assert.equal(closeBtn.hidden, false);
  assert.ok(grips.every((g) => g.hidden === false));

  // 5) setWindowHtml while popped out clears old subMaps owned by w.id, and releaseSlot cleans leftover .submap!
  shell.handleHostMessage({
    t: 'winset',
    control: 'book_submap',
    params: 'parent=direct_book;type=map;pos=0,0;size=100x100;is-visible=true',
  });
  assert.ok(shell.subMaps.has('book_submap'));
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=direct_book;title=Direct Book v2;size=480x360',
    html: '<html><body><p>Reloaded</p></body></html>',
  });
  assert.equal(shell.subMaps.has('book_submap'), false, 'setWindowHtml on popped-out window must clear old subMaps');

  // Inject stray .submap element into stage and verify releaseSlot removes it on close!
  const stray = popDoc.createElement('canvas');
  stray.className = 'submap';
  popDoc.querySelector('.dmrun-popout-stage').append(stray);
  shell.handleHostMessage({ t: 'browse', options: 'window=direct_book', html: '' });
  assert.equal(popDoc.querySelector('.dmrun-popout-stage .submap'), null, 'releaseSlot must clean leftover .submap elements');

  // 6) dockBackAllPopOuts must keep hidden warm TGUI windows hidden (win-hidden + inert), never ghost boxes!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-ghost;file=tgui.html;titlebar=0;display=0;size=420x320',
    html: '<html><body>Ghost check</body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-ghost', params: 'is-visible=true' });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-ghost', params: 'is-visible=false' });
  const ghostWin = shell.windows.get('tgui-window-ghost');
  assert.ok(ghostWin.popout && !ghostWin.popout.visible);
  shell.dockBackAllPopOuts();
  assert.equal(ghostWin.popout, undefined);
  assert.equal(ghostWin.box.classList.contains('win-hidden'), true, 'dockBackAllPopOuts must add win-hidden on hidden warm popouts');
  assert.equal(shell.shown(ghostWin), false);

  // 7) syncSubMaps hides submap canvas when in-page window is hidden OR minimized!
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=inpage_cam;title=Inpage Cam;size=320x240',
    html: '<html><body>Cam</body></html>',
  });
  shell.handleHostMessage({
    t: 'winset',
    control: 'inpage_cam_map',
    params: 'parent=inpage_cam;type=map;pos=0,0;size=200x200;is-visible=true',
  });
  const camWin = shell.windows.get('inpage_cam');
  const camSub = shell.subMaps.get('inpage_cam_map');
  assert.equal(camSub.canvas.hidden, false);
  shell.floating.minimize('inpage_cam');
  assert.equal(camSub.canvas.hidden, true, 'minimized in-page window must hide submap canvas to stop 60Hz draws');
  shell.floating.restore('inpage_cam');
  assert.equal(camSub.canvas.hidden, false);
  shell.show(camWin, false);
  assert.equal(camSub.canvas.hidden, true, 'hidden in-page window must hide submap canvas');

  // 8) NativePopoutPool placement: passes cascadeIndex and omits x/y on Windows or screenX=0,screenY=0,
  //    preserves x/y when preferredPosition is explicitly supplied!
  const poolActions = [];
  const pool = new NativePopoutPool();
  const fakeBridge = { token: 'tok', sendAction: (action, payload) => poolActions.push({ action, payload }) };
  Object.defineProperty(window, 'screenX', { value: 200, writable: true, configurable: true });
  Object.defineProperty(window, 'screenY', { value: 150, writable: true, configurable: true });
  document.body.dataset.windowPlatform = 'windows';
  const sWin = pool.acquire({
    hostWin: window,
    id: 'w_win',
    title: 'Win',
    bridge: fakeBridge,
    frameless: true,
    cascadeIndex: 2,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  const showWin = poolActions.find((a) => a.action === 'popout_window_show');
  assert.equal(showWin.payload.cascadeIndex, 2);
  assert.equal(showWin.payload.x, undefined, 'Windows auto-placement must omit x');
  assert.equal(showWin.payload.y, undefined, 'Windows auto-placement must omit y');
  sWin.closeFromHost();

  poolActions.length = 0;
  const sExplicit = pool.acquire({
    hostWin: window,
    id: 'w_exp',
    title: 'Explicit',
    bridge: fakeBridge,
    frameless: true,
    preferredPosition: { x: 320, y: 180 },
    cascadeIndex: 3,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  const showExp = poolActions.find((a) => a.action === 'popout_window_show');
  assert.equal(showExp.payload.x, 320);
  assert.equal(showExp.payload.y, 180);
  assert.equal(showExp.payload.cascadeIndex, undefined);
  sExplicit.closeFromHost();

  poolActions.length = 0;
  document.body.dataset.windowPlatform = 'linux';
  const sLinux = pool.acquire({
    hostWin: window,
    id: 'w_lin',
    title: 'Linux',
    bridge: fakeBridge,
    frameless: true,
    cascadeIndex: 1,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  const showLin = poolActions.find((a) => a.action === 'popout_window_show');
  assert.equal(showLin.payload.cascadeIndex, 1);
  assert.equal(typeof showLin.payload.x, 'number');
  assert.equal(typeof showLin.payload.y, 'number');
  sLinux.closeFromHost();

  // Linux Wayland (screenX === 0 && screenY === 0) also omits x/y while passing cascadeIndex.
  poolActions.length = 0;
  Object.defineProperty(window, 'screenX', { value: 0, writable: true, configurable: true });
  Object.defineProperty(window, 'screenY', { value: 0, writable: true, configurable: true });
  const sWayland = pool.acquire({
    hostWin: window,
    id: 'w_wayland',
    title: 'Wayland',
    bridge: fakeBridge,
    frameless: true,
    cascadeIndex: 4,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  const showWayland = poolActions.find((a) => a.action === 'popout_window_show');
  assert.equal(showWayland.payload.cascadeIndex, 4);
  assert.equal(showWayland.payload.x, undefined);
  assert.equal(showWayland.payload.y, undefined);

  // Pool caps idle slots at MAX_NATIVE_POPOUT_POOL (2) when 3 concurrent sessions close!
  const sExtra1 = pool.acquire({
    hostWin: window,
    id: 'w_e1',
    title: 'E1',
    bridge: fakeBridge,
    frameless: true,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  const sExtra2 = pool.acquire({
    hostWin: window,
    id: 'w_e2',
    title: 'E2',
    bridge: fakeBridge,
    frameless: true,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });
  sWayland.closeFromHost();
  sExtra1.closeFromHost();
  sExtra2.closeFromHost();
  assert.equal(pool.idleCount, MAX_NATIVE_POPOUT_POOL, 'NativePopoutPool must cap idle slots at MAX_NATIVE_POPOUT_POOL (2)');
  pool.destroyAll(fakeBridge);

  // 9) browse.ts mousedown capture suppressor blocks Alt+mousedown inside .Window__content when __dmrunNativePopout=true!
  const tguiHtml = prepareDocument(
    '<!doctype html><html><head></head><body><div class="Window__content"><div id="body-inner">Hello</div></div></body></html>',
    { selfManaged: true, box: { getBoundingClientRect: () => ({ left: 0, top: 0, width: 400, height: 300 }) }, frame: { getBoundingClientRect: () => ({ width: 400, height: 300 }) } },
    7,
    '',
    { x: 0, y: 0, width: 400, height: 300, vw: 1920, vh: 1080, top: 0, requestedWidth: 400, requestedHeight: 300 },
    ['tgui-window-alt'],
    undefined,
    true,
    true,
  );
  const bDom = new JSDOM(tguiHtml, { url: 'http://127.0.0.1:45123/', virtualConsole: new VirtualConsole() });
  try {
    const bw = bDom.window;
    const bd = bw.document;
    const sb = {
      EventTarget: class extends EventTarget {},
      URL,
      URLSearchParams,
      location: { href: 'about:srcdoc', assign() {}, replace() {} },
      document: bd,
      Element: bw.Element,
      HTMLElement: bw.HTMLElement,
      getComputedStyle: bw.getComputedStyle.bind(bw),
      screen: {},
      console: { log() {}, warn() {}, error() {} },
      parent: { postMessage() {} },
      frameElement: null,
      innerWidth: 400,
      innerHeight: 300,
      XMLHttpRequest: function () {},
      MouseEvent: bw.MouseEvent,
      SubmitEvent: class extends Event {},
      HTMLFormElement: undefined,
      MutationObserver: undefined,
      setTimeout: () => 1,
      clearTimeout() {},
      requestAnimationFrame: () => 1,
      navigation: undefined,
      addEventListener() {},
      removeEventListener() {},
    };
    sb.XMLHttpRequest.prototype = {
      open() {},
      send() {},
      setRequestHeader() {},
      get status() { return 200; },
      get statusText() { return 'OK'; },
      get responseText() { return ''; },
      get response() { return ''; },
    };
    sb.window = sb;
    const ctx = vm.createContext(sb);
    for (const s of bd.querySelectorAll('script')) {
      if (s.textContent) vm.runInContext(s.textContent, ctx);
    }
    let tguiReceived = 0;
    const inner = bd.getElementById('body-inner');
    inner.addEventListener('mousedown', () => { tguiReceived++; });

    // Alt+mousedown inside .Window__content must be suppressed in capture phase before reaching TGUI!
    inner.dispatchEvent(new bw.MouseEvent('mousedown', { button: 0, altKey: true, bubbles: true, cancelable: true }));
    assert.equal(tguiReceived, 0, 'Alt+mousedown inside .Window__content must be suppressed in native popout mode');

    // Normal non-Alt mousedown inside .Window__content must pass through to TGUI!
    inner.dispatchEvent(new bw.MouseEvent('mousedown', { button: 0, altKey: false, bubbles: true, cancelable: true }));
    assert.equal(tguiReceived, 1, 'non-Alt mousedown inside .Window__content must reach TGUI');
  } finally {
    bDom.window.close();
  }
});

test('P0 regression: Web TGUI pop-out stays popped out across multiple pre-visible is-visible=false calls and closes cleanly after is-visible=true or type=close', (t) => {
  const { window, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  setLocale('en');

  const opened = [];
  window.open = () => {
    const mock = createMockPopupDom(window, 620, 480);
    opened.push(mock);
    return mock.popWin;
  };

  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-bounce;file=tgui.html;titlebar=0;size=520x420',
    html: '<html><head></head><body><div id="tgui-root"></div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-bounce', params: 'is-visible=true;title=Airlock Console' });
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-bounce:update', text: enc({ type: 'asset/stylesheet', payload: 'tgui.css' }) });
  shell.handleHostMessage({ t: 'output', control: 'tgui-window-bounce:update', text: enc({ type: 'update', payload: { data: { open: 1 } } }) });

  const w = shell.windows.get('tgui-window-bounce');
  assert.ok(w);
  assert.equal(shell.popOutWindow('tgui-window-bounce'), true);
  const pop1 = opened[0];
  const st1 = shell.frameOutput.get(w.popout.frame);
  pop1.emitFromFrame({ dmrunDocumentLoaded: st1.gen });

  // Multiple pre-layout is-visible=false emissions (e.g. backend init + Window mount + Suspense remount)
  // must NEVER close the Web popup or bounce TGUI back into the main page!
  pop1.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st1.gen });
  pop1.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st1.gen });
  pop1.emitFromFrame({ dmrunCall: 'byond://winset?id=&tgui-window-bounce.is-visible=false', generation: st1.gen });
  assert.equal(pop1.isClosed(), false, 'repeated pre-visible hides must NOT close Web popup');
  assert.ok(w.popout && !w.popout.closed, 'window must stay popped out');
  assert.equal(w.box.classList.contains('win-popped-out'), true);

  // Once TGUI finishes layout and sends is-visible=true, subsequent user-triggered is-visible=false closes cleanly.
  pop1.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=true', generation: st1.gen });
  assert.equal(pop1.isClosed(), false);
  pop1.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st1.gen });
  assert.equal(pop1.isClosed(), true, 'post-visible is-visible=false must close Web popup cleanly');
  assert.equal(w.popout, undefined);

  // Even if is-visible=true was never sent, clicking TGUI close (type=close topic) arms popoutVisibleSeen so is-visible=false closes cleanly!
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-bounce', params: 'is-visible=true' });
  assert.equal(shell.popOutWindow('tgui-window-bounce'), true);
  const pop2 = opened[1];
  const st2 = shell.frameOutput.get(w.popout.frame);
  pop2.emitFromFrame({ dmrunDocumentLoaded: st2.gen });
  pop2.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st2.gen });
  assert.equal(pop2.isClosed(), false, 'pre-close hide stays popped out');
  pop2.emitFromFrame({ dmrunTopic: '?tgui=1&window_id=tgui-window-bounce&type=close', generation: st2.gen });
  pop2.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st2.gen });
  assert.equal(pop2.isClosed(), true, 'explicit TGUI type=close must allow is-visible=false to close Web popup');
  assert.equal(w.popout, undefined);

  // Also test byond://?tgui=1&...&type=close via dmrunCall (cef_to_byond path).
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-bounce', params: 'is-visible=true' });
  assert.equal(shell.popOutWindow('tgui-window-bounce'), true);
  const pop3 = opened[2];
  const st3 = shell.frameOutput.get(w.popout.frame);
  pop3.emitFromFrame({ dmrunDocumentLoaded: st3.gen });
  pop3.emitFromFrame({ dmrunCall: 'byond://?tgui=1&window_id=tgui-window-bounce&type=close', generation: st3.gen });
  pop3.emitFromFrame({ dmrunCall: 'byond://winset?id=tgui-window-bounce&is-visible=false', generation: st3.gen });
  assert.equal(pop3.isClosed(), true, 'dmrunCall type=close must allow is-visible=false to close Web popup');
});

test('P0-F1: output() skips replayBuffer on non-popout windows and WindowOutputReplayBuffer extracts type in O(1) without JSON.parse on fast path', (t) => {
  const { shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });
  shell.installSkin({
    windows: {
      mapwindow: {
        elems: [
          { id: 'mapwindow', type: 'MAIN', size: '640x480', 'is-default': 'true' },
          { id: 'map', type: 'MAP', pos: '0,0', size: '640x480', anchor1: '0,0', anchor2: '100,100', 'is-default': 'true' },
          { id: 'escape_menu', type: 'BROWSER', pos: '0,0', size: '640x480', anchor1: '0,0', anchor2: '100,100', 'is-visible': 'false' },
        ],
      },
      infowindow: { elems: [{ id: 'infowindow', type: 'MAIN' }, { id: 'statbrowser', type: 'BROWSER', 'is-visible': 'true' }] },
      outputwindow: { elems: [{ id: 'outputwindow', type: 'MAIN' }, { id: 'browseroutput', type: 'BROWSER', 'is-visible': 'true' }] },
    },
  });

  shell.handleHostMessage({ t: 'browse', options: 'window=browseroutput;file=chat.html', html: '<html><body>Chat</body></html>' });
  shell.handleHostMessage({ t: 'browse', options: 'window=statbrowser;file=stat.html', html: '<html><body>Stat</body></html>' });
  shell.handleHostMessage({ t: 'browse', options: 'window=tgui_say;file=tgui.html', html: '<html><body>Say</body></html>' });
  shell.handleHostMessage({ t: 'browse', options: 'window=tooltip;size=1x1', html: '<html><body>Tip</body></html>' });
  shell.handleHostMessage({ t: 'browse', options: 'window=escape_menu;size=640x480', html: '<html><body>Esc</body></html>' });

  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));
  const payload = enc({ type: 'chat/message', payload: 'hello station' });
  for (const id of ['browseroutput', 'statbrowser', 'tgui_say', 'tooltip', 'escape_menu']) {
    const winObj = shell.findWindow(id);
    assert.ok(winObj, `${id} window should exist`);
    shell.handleHostMessage({ t: 'output', control: `${id}:update`, text: payload });
    assert.equal(winObj.replayBuffer, undefined, `${id} must not allocate replayBuffer`);
  }

  // Fast-path WindowOutputReplayBuffer avoids JSON.parse on standard large TGUI JSON payloads (including UTF-8 near slice boundary).
  const buf = new WindowOutputReplayBuffer();
  const origParse = JSON.parse;
  let parseCalls = 0;
  JSON.parse = (...args) => { parseCalls++; return origParse(...args); };
  t.after(() => { JSON.parse = origParse; });

  const bigUtf8 = enc({ type: 'update', payload: { text: '空间站'.repeat(8000), num: 42 } });
  buf.record({ func: 'update', text: bigUtf8 });
  buf.record({ func: 'update', text: enc({ type: 'ping' }) });
  buf.record({ func: 'update', text: enc({ type: 'asset/stylesheet', payload: 'a.css' }) });
  buf.record({ func: 'customFn', text: 'plain=1&other=2' });
  assert.equal(parseCalls, 0, 'fast path must extract TGUI type and skip non-JSON without calling JSON.parse');
  assert.equal(buf.isTgui, true);
  assert.equal(buf.snapshot().length, 3);

  // Fallback still parses when "type" is not the first key or contains escape chars.
  buf.record({ func: 'update', text: enc({ payload: { ok: 1 }, type: 'data' }) });
  buf.record({ func: 'update', text: encodeURIComponent('{"type":"asset\\/mappings","payload":{}}') });
  assert.equal(parseCalls, 2, 'non-first-key or escaped type falls back cleanly to JSON.parse');
  assert.equal(buf.snapshot().length, 5);
});

test('P0-F2: submap loop skips empty/hidden ops, uses setTimeout for discrete DMI animations, targets popout rAF for gliding popouts, and pools group scratch canvas', (t) => {
  const { window, document, shell } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });

  let mainRafCalls = 0;
  const origRaf = globalThis.requestAnimationFrame;
  globalThis.requestAnimationFrame = (fn) => {
    mainRafCalls++;
    return origRaf(fn);
  };
  t.after(() => { globalThis.requestAnimationFrame = origRaf; });

  // 1) handleSubmapOps with 0 submaps must NOT schedule rAF!
  shell.handleSubmapOps({ cam: { width: 32, height: 32, iconSize: 32, ops: [] } });
  assert.equal(mainRafCalls, 0, 'handleSubmapOps with 0 submaps must not schedule rAF');

  // 2) Discrete multi-frame DMI animation computes minDelayMs and uses setTimeout instead of main rAF!
  const animPath = 'icons/obj/p0f2_anim.dmi';
  icons.set(animPath, {
    img: { width: 64, height: 32, naturalWidth: 64, naturalHeight: 32 },
    meta: { w: 32, h: 32, cols: 2, states: { '': { o: 0, d: 1, f: 2, delays: [2, 2] } } },
  });
  t.after(() => icons.delete(animPath));

  shell.handleHostMessage({
    t: 'browse',
    options: 'window=anim_win;title=Anim;size=240x240',
    html: '<html><body>Anim</body></html>',
  });
  shell.handleHostMessage({
    t: 'winset',
    control: 'anim_map',
    params: 'parent=anim_win;type=map;pos=0,0;size=128x128;is-visible=true',
  });
  const animSub = shell.subMaps.get('anim_map');
  const noopCtx = () => ({
    fillStyle: '',
    globalAlpha: 1,
    globalCompositeOperation: 'source-over',
    imageSmoothingEnabled: false,
    clearRect() {},
    fillRect() {},
    setTransform() {},
    save() {},
    restore() {},
    beginPath() {},
    rect() {},
    clip() {},
    drawImage() {},
    getImageData: (_x, _y, w, h) => ({ data: new Uint8ClampedArray(w * h * 4) }),
    putImageData() {},
  });
  animSub.canvas.getContext = noopCtx;
  shell.subBatches.set('anim_map', {
    width: 32,
    height: 32,
    iconSize: 32,
    ops: [{
      id: 1, icon: animPath, state: '', dir: 2, plane: 0, layer: 2, sub: 0, seq: 0,
      tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, abs: [0, 0], mo: 1, screen: true,
    }],
  });
  const keepAnim = shell.drawSubMaps(1000);
  assert.equal(keepAnim, true);
  assert.equal(shell.lastSubmapSchedule.needsRaf, false, 'discrete DMI animation must not require 60-144Hz rAF');
  assert.ok(shell.lastSubmapSchedule.minDelayMs >= 190 && shell.lastSubmapSchedule.minDelayMs <= 200);

  // When hidden, handleSubmapOps does not schedule rAF!
  shell.show(shell.windows.get('anim_win'), false);
  assert.equal(animSub.canvas.hidden, true);
  mainRafCalls = 0;
  shell.handleSubmapOps({ anim_map: shell.subBatches.get('anim_map') });
  assert.equal(mainRafCalls, 0, 'handleSubmapOps with only hidden submaps must not schedule rAF');

  // 3) Popped-out gliding submap routes rAF to popWin.requestAnimationFrame instead of main window rAF!
  shell.show(shell.windows.get('anim_win'), true);
  let popRafCalls = 0;
  window.open = () => {
    const mock = createMockPopupDom(window, 400, 320);
    mock.popWin.requestAnimationFrame = () => { popRafCalls++; return 99; };
    mock.popWin.cancelAnimationFrame = () => {};
    return mock.popWin;
  };
  assert.equal(shell.popOutWindow('anim_win'), true);
  shell.subMaps.get('anim_map').canvas.getContext = noopCtx;
  shell.cancelSubmapSchedule();
  mainRafCalls = 0;
  popRafCalls = 0;
  shell.handleSubmapOps({
    anim_map: {
      width: 64,
      height: 64,
      iconSize: 32,
      ops: [
        { id: 10, hitId: 10, turfId: 10, glideAnchor: [0, 0], icon: animPath, state: '', dir: 2, plane: 0, layer: 2, sub: 0, seq: 0, tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, abs: [0, 0], mo: 1, screen: true },
        { id: 20, hitId: 20, glide: 8, glideAnchor: [0, 0], icon: animPath, state: '', dir: 2, plane: 0, layer: 4, sub: 0, seq: 1, tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, abs: [0, 0], mo: 1, screen: true },
      ],
    },
  });
  assert.equal(popRafCalls, 1, 'popped-out submap must schedule on popup rAF');
  assert.equal(mainRafCalls, 0, 'popped-out submap must NOT wake main overlay rAF');

  // 4) drawSubmapGroup pools a single scratch <canvas> across repeated group draws!
  let canvasCreates = 0;
  const origCreate = document.createElement.bind(document);
  document.createElement = (tag, opts) => {
    const el = origCreate(tag, opts);
    if (String(tag).toLowerCase() === 'canvas') {
      canvasCreates++;
      el.getContext = noopCtx;
    }
    return el;
  };
  const anchor = {
    id: 1, icon: animPath, state: '', dir: 2, plane: 0, layer: 4, sub: 0, seq: 0,
    tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, mo: 1, screen: true, group: 1, groupAnchor: true,
  };
  const member = {
    id: 2, icon: animPath, state: '', dir: 2, plane: 0, layer: 4, sub: 0, seq: 1,
    tx: 0, ty: 0, px: 0, py: 0, alpha: 1, colors: [], blend: 0, mo: 1, screen: true, group: 1,
  };
  const frameOf = new Map([[member, { op: member, ic: icons.get(animPath), sx: 0, sy: 0, x: 0, y: 0 }]]);
  const targetCtx = noopCtx();
  shell.drawSubmapGroup(targetCtx, anchor, [member], frameOf, 0, 32, 32);
  const afterFirst = canvasCreates;
  assert.ok(afterFirst >= 1, 'initial group draw allocates pooled scratch canvas');
  shell.drawSubmapGroup(targetCtx, anchor, [member], frameOf, 0, 32, 32);
  shell.drawSubmapGroup(targetCtx, anchor, [member], frameOf, 0, 32, 32);
  shell.drawSubmapGroup(targetCtx, anchor, [member], frameOf, 0, 32, 32);
  assert.equal(canvasCreates, afterFirst, 'subsequent drawSubmapGroup calls must reuse pooled scratch canvas with zero allocations');
});

test('P1-4 / P1-F4: reflow elimination on syncSubMaps, applyWindowBounds, FloatingWindowManager rAF, popout resize rAF, titlebarTopInset cache, and handleWindowState diff', (t) => {
  const { window, document, shell, sent } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: false });

  // 1) syncSubMaps early-returns without reading w.frame.offsetLeft/offsetTop when no submaps exist!
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=drag_win;title=Drag;size=320x240',
    html: '<html><body>Drag</body></html>',
  });
  const w = shell.windows.get('drag_win');
  let offsetReads = 0;
  Object.defineProperty(w.frame, 'offsetLeft', { get: () => { offsetReads++; return 0; }, configurable: true });
  Object.defineProperty(w.frame, 'offsetTop', { get: () => { offsetReads++; return 34; }, configurable: true });
  shell.syncSubMaps(w);
  assert.equal(offsetReads, 0, 'syncSubMaps must not read offsetLeft/offsetTop when no submap belongs to w');

  // 2) applyWindowBounds does not rewrite w.frame.style.width/height during pure drags!
  let widthWrites = 0;
  let heightWrites = 0;
  const origWidthDesc = Object.getOwnPropertyDescriptor(window.CSSStyleDeclaration.prototype, 'width');
  const origHeightDesc = Object.getOwnPropertyDescriptor(window.CSSStyleDeclaration.prototype, 'height');
  const styleProxy = w.frame.style;
  let curW = styleProxy.width;
  let curH = styleProxy.height;
  Object.defineProperty(styleProxy, 'width', {
    get: () => curW,
    set: (v) => { widthWrites++; curW = v; },
    configurable: true,
  });
  Object.defineProperty(styleProxy, 'height', {
    get: () => curH,
    set: (v) => { heightWrites++; curH = v; },
    configurable: true,
  });
  const curBounds = shell.floating.getBounds('drag_win');
  shell.applyWindowBounds(w, { ...curBounds, x: curBounds.x + 20, y: curBounds.y + 15 });
  shell.applyWindowBounds(w, { ...curBounds, x: curBounds.x + 40, y: curBounds.y + 30 });
  assert.equal(widthWrites, 0, 'pure drag must not write frame.style.width');
  assert.equal(heightWrites, 0, 'pure drag must not write frame.style.height');
  if (origWidthDesc) delete styleProxy.width;
  if (origHeightDesc) delete styleProxy.height;

  // 3) handleWindowState skips redundant stage_rect/layout when geometry/mode fields did not change!
  shell.handleHostMessage({ t: 'window_state', maximized: false, fullscreen: false, frameless: true, platform: 'linux' });
  sent.length = 0;
  shell.handleHostMessage({ t: 'window_state', maximized: false, fullscreen: false, frameless: true, platform: 'linux' });
  assert.equal(sent.some((m) => m.t === 'stage_rect'), false, 'unchanged window_state must not force reportStageRect');

  // 4) handleStorage reuses cached titlebarTopInset without calling getBoundingClientRect() on every call!
  const titlebar = document.getElementById('game-titlebar');
  let rectCalls = 0;
  titlebar.getBoundingClientRect = () => { rectCalls++; return { height: 34, width: 1280, top: 0, left: 0, right: 1280, bottom: 34 }; };
  shell.handleHostMessage({ t: 'window_state', maximized: true, fullscreen: false, frameless: true, platform: 'linux' });
  rectCalls = 0;
  shell.handleStorage({ op: 'get', key: 'k1' });
  shell.handleStorage({ op: 'get', key: 'k2' });
  shell.handleStorage({ op: 'set', key: 'k3', value: '{"pos":[10,40]}' });
  assert.equal(rectCalls, 0, 'handleStorage must use cached titlebar height instead of forcing reflow');

  // 5) FloatingWindowManager coalesces pointermove via rAF and flushes final coordinates on pointerup!
  const rafQueue = [];
  const fakeHost = Object.assign(new window.EventTarget(), {
    requestAnimationFrame: (fn) => { rafQueue.push(fn); return rafQueue.length; },
    cancelAnimationFrame: (id) => { rafQueue[id - 1] = null; },
  });
  const fakeDoc = {
    defaultView: fakeHost,
    body: { classList: { add() {}, remove() {} } },
    createElement: () => makeFakeEl(),
  };
  function makeFakeEl() {
    const el = Object.assign(new window.EventTarget(), {
      ownerDocument: fakeDoc,
      children: [],
      style: {},
      dataset: {},
      append(c) { this.children.push(c); },
      remove() {},
      setAttribute() {},
      contains: () => false,
      setPointerCapture() {},
      hasPointerCapture: () => false,
      releasePointerCapture() {},
      closest: () => null,
    });
    return el;
  }
  const box = makeFakeEl();
  const bar = makeFakeEl();
  box.append(bar);
  let applyCount = 0;
  const fwm = new FloatingWindowManager({ width: 1000, height: 800 });
  fwm.register('coalesce', { x: 100, y: 100, width: 300, height: 200 }, {
    box,
    titlebar: bar,
    applyBounds: () => { applyCount++; },
  });
  applyCount = 0;
  const firePtr = (el, name, x, y) => el.dispatchEvent(Object.assign(new window.Event(name, { cancelable: true }), {
    button: 0, pointerId: 1, clientX: x, clientY: y,
  }));
  firePtr(bar, 'pointerdown', 100, 100);
  firePtr(bar, 'pointermove', 120, 110);
  firePtr(bar, 'pointermove', 140, 120);
  firePtr(bar, 'pointermove', 160, 130);
  assert.equal(applyCount, 0, 'pointermove burst must coalesce behind 1 rAF');
  assert.equal(rafQueue.length, 1);
  rafQueue[0](16);
  assert.equal(applyCount, 1);
  assert.deepEqual(fwm.getBounds('coalesce'), { x: 160, y: 130, width: 300, height: 200 });
  firePtr(bar, 'pointermove', 180, 145);
  firePtr(bar, 'pointerup', 185, 150);
  assert.deepEqual(fwm.getBounds('coalesce'), { x: 185, y: 150, width: 300, height: 200 }, 'pointerup must flush final coordinates');

  // 6) openPopOutWindow coalesces popup resize via popup.requestAnimationFrame when available!
  const popRafs = [];
  let resizeEvents = 0;
  const mockPop = createMockPopupDom(window, 500, 400);
  mockPop.popWin.requestAnimationFrame = (fn) => { popRafs.push(fn); return popRafs.length; };
  mockPop.popWin.cancelAnimationFrame = (id) => { popRafs[id - 1] = null; };
  window.open = () => mockPop.popWin;
  const popSess = openPopOutWindow({
    hostWin: window,
    id: 'resize_coalesce',
    title: 'Resize',
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize: () => { resizeEvents++; },
    onDockBack() {},
    onUserClosed() {},
  });
  assert.ok(popSess);
  mockPop.popWin.dispatchEvent(new mockPop.popWin.Event('resize'));
  mockPop.popWin.dispatchEvent(new mockPop.popWin.Event('resize'));
  mockPop.popWin.dispatchEvent(new mockPop.popWin.Event('resize'));
  assert.equal(resizeEvents, 0, 'popup resize burst must coalesce via popup rAF');
  assert.equal(popRafs.length, 1);
  popRafs[0](16);
  assert.equal(resizeEvents, 1);
  popSess.closeFromHost();
});

test('P1-F3: browse.ts avoids MutationObserver storms in __dmrunDockedChat, dmrunSubMapTracker, and dmrunDragZoneTracker', () => {
  // 1) dmrunSubMapTracker must NOT observe characterData: true on document.body!
  assert.doesNotMatch(BRIDGE, /characterData\s*:\s*true/, 'dmrunSubMapTracker must not observe characterData: true');

  // 2) dmrunDragZoneTracker skips tgui_say and gates elementFromPoint behind .Modal / .Dropdown__menu!
  const html = prepareDocument(
    `<!doctype html><html><head></head><body>
      <div class="TitleBar"><div class="TitleBar__dragZone"></div><div class="TitleBar__title">Monitor</div></div>
    </body></html>`,
    { selfManaged: true, box: { getBoundingClientRect: () => ({ left: 0, top: 0, width: 400, height: 300 }) }, frame: { getBoundingClientRect: () => ({ width: 400, height: 300 }) } },
    91,
    '',
    { x: 0, y: 0, width: 400, height: 300, vw: 1280, vh: 720, top: 0, requestedWidth: 400, requestedHeight: 300 },
    ['tgui-window-perf'],
  );
  const dom = new JSDOM(html, { url: 'http://127.0.0.1:45123/', virtualConsole: new VirtualConsole() });
  try {
    const bw = dom.window;
    const bd = bw.document;
    const dragZone = bd.querySelector('.TitleBar__dragZone');
    const titleEl = bd.querySelector('.TitleBar__title');
    dragZone.getBoundingClientRect = () => ({ left: 0, top: 0, right: 400, bottom: 32, width: 400, height: 32 });
    titleEl.getBoundingClientRect = () => ({ left: 40, top: 6, right: 320, bottom: 26, width: 280, height: 20 });
    let hitTestCalls = 0;
    bd.elementFromPoint = () => { hitTestCalls++; return dragZone; };

    const sb = {
      EventTarget: class extends EventTarget {},
      URL,
      URLSearchParams,
      location: { href: 'about:srcdoc', assign() {}, replace() {} },
      document: bd,
      Element: bw.Element,
      HTMLElement: bw.HTMLElement,
      getComputedStyle: bw.getComputedStyle.bind(bw),
      screen: {},
      console: { log() {}, warn() {}, error() {} },
      parent: { postMessage() {} },
      frameElement: null,
      innerWidth: 400,
      innerHeight: 300,
      XMLHttpRequest: function () {},
      MouseEvent: bw.MouseEvent,
      SubmitEvent: class extends Event {},
      HTMLFormElement: undefined,
      MutationObserver: undefined,
      setTimeout: (fn) => { fn(); return 1; },
      clearTimeout() {},
      requestAnimationFrame: (fn) => { fn(0); return 1; },
      navigation: undefined,
      addEventListener() {},
      removeEventListener() {},
    };
    sb.XMLHttpRequest.prototype = { open() {}, send() {}, setRequestHeader() {}, status: 200, statusText: 'OK', responseText: '', response: '' };
    sb.window = sb;
    const ctx = vm.createContext(sb);
    for (const s of bd.querySelectorAll('script')) {
      if (s.textContent) vm.runInContext(s.textContent, ctx);
    }
    assert.equal(hitTestCalls, 0, 'dmrunDragZoneTracker must skip elementFromPoint when no .Modal or .Dropdown__menu exists');
  } finally {
    dom.window.close();
  }

  // 3) tgui_say does not attach MutationObserver for dmrunDragZoneTracker!
  const sayHtml = prepareDocument(
    '<!doctype html><html><head></head><body><div class="window">Say</div></body></html>',
    { selfManaged: true, box: { getBoundingClientRect: () => ({ left: 0, top: 0, width: 240, height: 40 }) }, frame: { getBoundingClientRect: () => ({ width: 240, height: 40 }) } },
    92,
    '',
    { x: 0, y: 0, width: 240, height: 40, vw: 1280, vh: 720, top: 0, requestedWidth: 240, requestedHeight: 40 },
    ['tgui_say'],
  );
  const sayDom = new JSDOM(sayHtml, { url: 'http://127.0.0.1:45123/', virtualConsole: new VirtualConsole() });
  try {
    const bw = sayDom.window;
    const bd = bw.document;
    let moCount = 0;
    class CountingMO {
      constructor() { moCount++; }
      observe() {}
      disconnect() {}
    }
    const sb = {
      EventTarget: class extends EventTarget {},
      URL,
      URLSearchParams,
      location: { href: 'about:srcdoc', assign() {}, replace() {} },
      document: bd,
      Element: bw.Element,
      HTMLElement: bw.HTMLElement,
      getComputedStyle: bw.getComputedStyle.bind(bw),
      screen: {},
      console: { log() {}, warn() {}, error() {} },
      parent: { postMessage() {} },
      frameElement: null,
      innerWidth: 240,
      innerHeight: 40,
      XMLHttpRequest: function () {},
      MouseEvent: bw.MouseEvent,
      SubmitEvent: class extends Event {},
      HTMLFormElement: undefined,
      MutationObserver: CountingMO,
      setTimeout: () => 1,
      clearTimeout() {},
      requestAnimationFrame: () => 1,
      navigation: undefined,
      addEventListener() {},
      removeEventListener() {},
    };
    sb.XMLHttpRequest.prototype = { open() {}, send() {}, setRequestHeader() {}, status: 200, statusText: 'OK', responseText: '', response: '' };
    sb.window = sb;
    const ctx = vm.createContext(sb);
    for (const s of bd.querySelectorAll('script')) {
      if (s.textContent) vm.runInContext(s.textContent, ctx);
    }
    assert.equal(moCount, 0, 'tgui_say must not attach root MutationObserver in dmrunDragZoneTracker');
  } finally {
    sayDom.window.close();
  }
});

test('multi-popout prewarm vs live acquire URLs, concurrent standalone windows, and browse() single-attempt fallback', (t) => {
  // 1) buildManagedPopOutUrl emits `prewarm=1` ONLY when opts.prewarm === true, keeping `hidden=1`.
  const liveUrl = buildManagedPopOutUrl('slot_1', 'tok_abc', { hidden: true, width: 640, height: 520 });
  assert.match(liveUrl, /^about:blank\?/);
  const liveParams = new URLSearchParams(liveUrl.slice('about:blank?'.length));
  assert.equal(liveParams.get('dmrun_slot'), 'slot_1');
  assert.equal(liveParams.get('token'), 'tok_abc');
  assert.equal(liveParams.get('hidden'), '1');
  assert.equal(liveParams.get('prewarm'), null, 'live acquire URL must omit prewarm param');

  const liveFalseUrl = buildManagedPopOutUrl('slot_2', 'tok_abc', { hidden: true, prewarm: false });
  const liveFalseParams = new URLSearchParams(liveFalseUrl.slice('about:blank?'.length));
  assert.equal(liveFalseParams.get('hidden'), '1');
  assert.equal(liveFalseParams.get('prewarm'), null, 'prewarm: false must omit prewarm param');

  const prewarmUrl = buildManagedPopOutUrl('slot_3', 'tok_abc', { hidden: true, prewarm: true, width: 640, height: 520 });
  const prewarmParams = new URLSearchParams(prewarmUrl.slice('about:blank?'.length));
  assert.equal(prewarmParams.get('hidden'), '1');
  assert.equal(prewarmParams.get('prewarm'), '1', 'prewarm: true must emit prewarm=1');

  // 2) NativePopoutPool: prewarm() emits hidden=1&prewarm=1; 1st acquire() reuses it;
  //    2nd & 3rd concurrent acquire() spawn live slots with hidden=1 and NO prewarm=1!
  const { window, shell } = installNativeShellDom(t);
  const openedUrls = [];
  window.open = (url) => {
    openedUrls.push(String(url));
    return createMockPopupDom(window, 600, 480).popWin;
  };

  const pool = new NativePopoutPool();
  const actions = [];
  const bridge = { token: 'tok_multi', sendAction: (action, payload) => actions.push({ action, payload }) };
  assert.equal(pool.prewarm(window, bridge), true);
  assert.equal(openedUrls.length, 1);
  const warmQuery = new URLSearchParams(openedUrls[0].slice('about:blank?'.length));
  assert.equal(warmQuery.get('hidden'), '1');
  assert.equal(warmQuery.get('prewarm'), '1');

  const acquireOpts = (id, cascadeIndex) => ({
    hostWin: window,
    id,
    title: id,
    bridge,
    frameless: true,
    cascadeIndex,
    labels: { dockBack: 'Dock', contentLabel: (x) => x },
    onFrameMessage() {},
    onResize() {},
    onDockBack() {},
    onUserClosed() {},
  });

  const s1 = pool.acquire(acquireOpts('tgui-1', 0));
  assert.ok(s1 && s1.visible);
  assert.equal(openedUrls.length, 1, '1st acquire reuses prewarmed idle slot without window.open()');

  const s2 = pool.acquire(acquireOpts('tgui-2', 1));
  const s3 = pool.acquire(acquireOpts('tgui-3', 2));
  assert.ok(s2 && s2.visible && s3 && s3.visible);
  assert.equal(pool.activeCount, 3, 'all 3 concurrent standalone windows must remain active');
  assert.equal(openedUrls.length, 3, '2nd and 3rd concurrent acquires each open a fresh managed slot');
  for (const idx of [1, 2]) {
    const q = new URLSearchParams(openedUrls[idx].slice('about:blank?'.length));
    assert.equal(q.get('hidden'), '1', `live acquire #${idx + 1} keeps hidden=1 to prevent white flash`);
    assert.equal(q.get('prewarm'), null, `live acquire #${idx + 1} must NOT set prewarm=1 so Windows replenishes hot spare`);
  }
  pool.destroyAll(bridge);

  // 3) Full NativeShell concurrent multi-TGUI standalone flow (Linux prewarm + 3 simultaneous TGUI popouts).
  openedUrls.length = 0;
  shell.handleHostMessage({ t: 'window_state', maximized: false, fullscreen: false, frameless: true, platform: 'linux' });
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });
  shell.popOutAllVisibleStandalone();
  assert.equal(openedUrls.length, 1);
  assert.match(openedUrls[0], /hidden=1&prewarm=1/);

  for (const idx of [1, 2, 3]) {
    const id = `tgui-multi-${idx}`;
    shell.handleHostMessage({
      t: 'browse',
      options: `window=${id};file=tgui.html;titlebar=0;display=0;size=520x420`,
      html: `<html><body>Concurrent TGUI ${idx}</body></html>`,
    });
    shell.handleHostMessage({ t: 'winset', control: id, params: `is-visible=true;title=Panel ${idx}` });
  }
  assert.equal(openedUrls.length, 3);
  assert.doesNotMatch(openedUrls[1], /\bprewarm=/);
  assert.doesNotMatch(openedUrls[2], /\bprewarm=/);
  for (const idx of [1, 2, 3]) {
    const w = shell.windows.get(`tgui-multi-${idx}`);
    assert.ok(w && w.popout && w.popout.isNativeManaged && w.popout.visible, `tgui-multi-${idx} must float concurrently`);
  }

  // 4) When browse() standalone popOutWindow fails (window.open returns null), it must NOT retry
  //    window.open() a second time inside this.show(w, visible)!
  let failedOpenAttempts = 0;
  window.open = () => {
    failedOpenAttempts++;
    return null;
  };
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=blocked_standalone;title=Blocked Book;size=440x320',
    html: '<html><body><p>Fallback in-page</p></body></html>',
  });
  assert.equal(failedOpenAttempts, 1, 'browse() must attempt window.open() only once on standalone popout failure');
  const blockedWin = shell.windows.get('blocked_standalone');
  assert.ok(blockedWin);
  assert.equal(blockedWin.popout, undefined);
  assert.equal(shell.shown(blockedWin), true, 'failed standalone browse() falls back cleanly to visible in-page window');
  assert.match(blockedWin.frame.srcdoc, /Fallback in-page/);
});

test('WindowOutputReplayBuffer preserves static_data + i18n across periodic partial TGUI updates (Techweb BSOD regression)', () => {
  const buf = new WindowOutputReplayBuffer();
  const enc = (obj) => encodeURIComponent(JSON.stringify(obj));

  // Initial send_full_update() with static_data (id_cache) + static i18n overlay.
  buf.record({
    func: 'update',
    text: enc({
      type: 'update',
      payload: {
        config: { interface: { name: 'Techweb' }, status: 2 },
        data: { stored_research: true, points: { General: 100 } },
        static_data: { id_cache: ['design_a', 'node_1'], node_cache: {}, design_cache: {} },
        i18n: { 'Basic Tech': '基础科技' },
      },
    }),
  });
  // Periodic 1 Hz send_update() omits static_data and only carries dynamic data.
  buf.record({
    func: 'update',
    text: enc({
      type: 'update',
      payload: {
        config: { interface: { name: 'Techweb' }, status: 2 },
        data: { stored_research: true, points: { General: 250 } },
        i18n: { 'Research Console': '科研控制台' },
      },
    }),
  });
  // Second 1 Hz partial update replaces the first partial update, still preserving static_data!
  buf.record({
    func: 'update',
    text: enc({
      type: 'update',
      payload: {
        config: { interface: { name: 'Techweb' }, status: 2 },
        data: { stored_research: true, points: { General: 400 } },
      },
    }),
  });
  // Status-only update (e.g. UI_DISABLED with no data/static_data) preserves both earlier updates!
  buf.record({
    func: 'update',
    text: enc({
      type: 'update',
      payload: {
        config: { interface: { name: 'Techweb' }, status: 0 },
      },
    }),
  });

  const snap = buf.snapshot().map((m) => JSON.parse(decodeURIComponent(m.text)));
  assert.equal(snap.length, 3, 'replay snapshot must retain full static_data update + latest data update + latest config-only update');
  assert.deepEqual(snap[0].payload.static_data.id_cache, ['design_a', 'node_1']);
  assert.equal(snap[0].payload.i18n['Basic Tech'], '基础科技');
  assert.equal(snap[1].payload.data.points.General, 400);
  assert.equal(snap[2].payload.config.status, 0);

  // A new full update (e.g. switching modular computer app) supersedes previous static + partial + config updates.
  buf.record({
    func: 'update',
    text: enc({
      type: 'update',
      payload: {
        config: { interface: { name: 'NtosMain' }, status: 2 },
        data: { programs: [] },
        static_data: { show_imprint: true },
      },
    }),
  });
  const snapAfterSwitch = buf.snapshot().map((m) => JSON.parse(decodeURIComponent(m.text)));
  assert.equal(snapAfterSwitch.length, 1);
  assert.equal(snapAfterSwitch[0].payload.config.interface.name, 'NtosMain');
  assert.equal(snapAfterSwitch[0].payload.static_data.show_imprint, true);
});

test('standalone TGUI BSOD winset(titlebar=true) reveals popout titlebar + close button and closing tears down BSOD cleanly', (t) => {
  const { window, shell, sent } = installNativeShellDom(t);
  shell.handleHostMessage({ t: 'window_state', maximized: false, fullscreen: false, frameless: true, platform: 'windows' });
  shell.handleHostMessage({ t: 'native_settings_state', standaloneGameWindows: true });

  const popups = [];
  window.open = () => {
    const mock = createMockPopupDom(window, 640, 735);
    popups.push(mock);
    return mock.popWin;
  };

  // 1. Open pooled TGUI window frameless in standalone native popout mode.
  shell.handleHostMessage({
    t: 'browse',
    options: 'window=tgui-window-1;file=tgui-window-1.html;can_minimize=0;auto_format=0;titlebar=0;can_resize=0;size=640x735',
    html: '<html><body><div id="FatalError">BSOD</div></body></html>',
  });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'on-close="uiclose tgui-window-1"' });
  shell.handleHostMessage({ t: 'winset', control: 'tgui-window-1', params: 'is-visible=true' });

  const w = shell.windows.get('tgui-window-1');
  assert.ok(w && w.popout && w.popout.isNativeManaged);
  assert.equal(popups.length, 1);
  const pop = popups[0];
  assert.equal(pop.popWin.document.documentElement.dataset.frameless, '1', 'normal TGUI starts frameless');

  // 2. Simulate TGUI fatal error BSOD: sends fatal log topic + 1000ms winset({ titlebar: true, is-visible: true, can-resize: true }).
  const boundsActionsBefore = sent.filter((m) => m.t === 'native_action' && m.action === 'popout_window_bounds').length;
  pop.emitFromFrame({
    dmrunCall: 'byond://?type=log&fatal=1&message=TypeError&tgui=1&window_id=tgui-window-1',
    generation: 2,
  });
  assert.equal(w.fatallyErrored, true);
  pop.emitFromFrame({
    dmrunCall: 'byond://winset?id=tgui-window-1&titlebar=true&is-visible=true&can-resize=true',
    generation: 2,
  });

  // Standalone popout MUST exit frameless mode so the draggable header bar & [×] close button appear!
  assert.equal(pop.popWin.document.documentElement.dataset.frameless, '0', 'BSOD titlebar=true must reveal standalone popout titlebar');
  const closeBtn = pop.popWin.document.querySelector('.dmrun-popout-close');
  assert.ok(closeBtn && !closeBtn.hidden, 'BSOD popout [×] close button must be visible');
  const boundsAfterFirst = sent.filter((m) => m.t === 'native_action' && m.action === 'popout_window_bounds');
  assert.equal(boundsAfterFirst.length, boundsActionsBefore + 1, 'exiting frameless adjusts OS height for header bar');

  // Subsequent 1000ms setFatalErrorGeometry ticks must be idempotent (not spam popout_window_bounds).
  pop.emitFromFrame({
    dmrunCall: 'byond://winset?id=tgui-window-1&titlebar=true&is-visible=true&can-resize=true',
    generation: 2,
  });
  assert.equal(
    sent.filter((m) => m.t === 'native_action' && m.action === 'popout_window_bounds').length,
    boundsAfterFirst.length,
    'repeated titlebar=true ticks must not repeatedly resize window',
  );

  // 3. Click the revealed [×] close button on the BSOD popout!
  sent.length = 0;
  const oldFrame = pop.popWin.document.getElementById('dmrun-popout-frame');
  closeBtn.click();

  // Must tear down the BSOD iframe (replacing it with blank frame so 1000ms setInterval stops),
  // send close topic + uiclose command, and remove the fatally errored window from shell.windows!
  const replacedFrame = pop.popWin.document.getElementById('dmrun-popout-frame');
  assert.notEqual(replacedFrame, oldFrame, 'closing BSOD popout must tear down the crashed iframe immediately');
  assert.equal(replacedFrame.hasAttribute('srcdoc'), false, 'replacement slot frame must be blank');
  assert.equal(shell.windows.has('tgui-window-1'), false, 'fatally errored BSOD window must be destroyed rather than kept hidden');
  assert.ok(sent.some((m) => m.t === 'command' && m.text === 'uiclose tgui-window-1'));
  assert.ok(sent.some((m) => m.t === 'topic' && m.href === '?tgui=1&window_id=tgui-window-1&type=close'));
});
