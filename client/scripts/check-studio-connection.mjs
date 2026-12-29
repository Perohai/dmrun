// Exercise the shipped Studio bundle without a server, token or network access.
import assert from 'node:assert/strict';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { resolve } from 'node:path';
import { mkdir } from 'node:fs/promises';
import { chromium } from 'playwright-core';

const root = fileURLToPath(new URL('../../studio/dist/', import.meta.url));
const browser = await chromium.launch({ executablePath: process.env.DMRUN_CHROMIUM || undefined });
const origin = 'https://studio.test';
const output = process.env.DMRUN_SCREENSHOTS;
if (output) await mkdir(output, { recursive: true });
const issues = [];
try {
  const page = await browser.newPage({
    locale: 'zh-CN',
    viewport: { width: 390, height: 844 },
    serviceWorkers: 'block',
  });
  page.setDefaultTimeout(5000);
  page.on('pageerror', (e) => issues.push(e.message));
  let state = 'unavailable', stale = false, warnings = 0, loads = 0;
  let recovered, savingPort;
  await page.route('**/*', (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    const path = url.pathname;
    if (path === '/') return route.fulfill({ path: resolve(root, 'index.html') });
    if (/^\/((app|desk)\.(js|css)|tools\.js|sprites\.js|assets\/[a-z-]+\.(png|svg))$/.test(path)) {
      if (path === '/tools.js') loads++;
      return route.fulfill({ path: resolve(root, path.slice(1)) });
    }
    if (savingPort && path === '/api/v1/instances/fixture' && route.request().method() === 'PUT') {
      savingPort.push(route.request().postDataJSON());
      return route.fulfill({ json: { ok: true } });
    }
    if (path.endsWith('/configs')) return route.fulfill({ json: { files: [{ path: 'config/config.txt', exists: true, writable: true }] } });
    if (path.endsWith('/logs') || path.endsWith('/logs/stream')) return route.fulfill({ status: 200, body: '' });
    if (path.endsWith('/hot-reload')) return route.fulfill({ json: { enabled: false } });
    if (path.endsWith('/incidents')) return route.fulfill({ json: [] });
    if (path.endsWith('/replays')) return route.fulfill({ json: { replays: [] } });
    if (path.endsWith('/dev/toolchain')) return route.fulfill({ json: {} });
    if (path.endsWith('/atelier/dmi/tree')) return route.fulfill({ json: { files: [] } });
    if (route.request().method() !== 'GET') issues.push('unexpected write ' + path);
    if (state === 'unavailable') return route.fulfill({ status: 503, body: 'offline' });
    if (state === 'legacy' && path.endsWith('/studio/info')) return route.fulfill({ status: 404 });
    if (state === 'locked' && path.endsWith('/instances')) return route.fulfill({ status: 401, json: {} });
    const instances = state === 'online'
      ? [{
        dme_path: 'station.dme',
        worktree_dir: '/example/station',
        bind_addr: '127.0.0.1',
        extra_args: [],
        extra_env: {},
        auth_mode: 'legacy',
        defines: [],
        server_tags: [],
        id: 'fixture',
        name: '星港一号',
        branch: 'main',
        http_port: 1234,
        webhook_secret: '',
        repo_url: 'https://example.test/station.git',
        test_merges: [],
        auto_pull_interval_mins: 15,
        runtime: {
          state: 'running',
          git_commit: '76109cb42',
          previous_commit: 'a4391fc9a',
          pending_deploy: true,
          last_pull_at_ms: Date.now() - 120000,
          deployment: {
            phase: 'waiting',
            blocked: 'players',
            candidate_commit: 'cb43da9d1',
            active_sha256: 'cd7b76b441',
            candidate_sha256: '351045c243',
            previous_sha256: '3826fef18d',
            last_success_ms: Date.now() - 1010000,
          },
          telemetry: {
            online: true,
            ready: true,
            players: 7,
            save_warnings: warnings,
            runtime_errors: 0,
            sampled_at_ms: Date.now() - (stale ? 60000 : 500),
            round: {
              first_view_ms: 1250,
              fast_init: { ticks: 123, overruns: 2, max_ms: 28.1, input_wait_ms: 3 },
              first: { ticks: 1200, overruns: 8, max_ms: 93.5, input_wait_ms: 41.8 },
              second: { ticks: 1200, overruns: 1, max_ms: 55, input_wait_ms: 16.8 },
              steady: { ticks: 95213, overruns: 0, max_ms: 24.5, input_wait_ms: 12.3 },
            },
          },
        },
      }]
      : [];
    if (instances.length && recovered) Object.assign(instances[0].runtime, recovered);
    return route.fulfill({ json: path.endsWith('/instances') ? { instances } : { mode: 'test' } });
  });
  const banner = page.locator('.demo-banner');
  const overviewRow = page.locator('button.dk-home-row');
  await page.goto(origin + '/');
  await page.getByRole('heading', { name: '连接中断' }).waitFor();
  assert.equal(await banner.isVisible(), false);
  assert.equal(await overviewRow.count(), 0);
  if (output) await page.screenshot({ path: resolve(output, 'studio-offline.png') });
  await page.getByRole('button', { name: '演示预览' }).click();
  await banner.waitFor();
  await overviewRow.first().waitFor();
  if (output) await page.screenshot({ path: resolve(output, 'studio-demo.png') });
  assert.equal(loads, 1);
  state = 'legacy';
  await banner.locator('button').click();
  await page.locator('.dk-top > button.dk-ib').last().waitFor();
  assert.equal(await banner.isVisible(), false);
  assert.equal(await overviewRow.count(), 0);
  state = 'unavailable';
  await page.goto(origin + '/?embed=1');
  await page.getByRole('heading', { name: '连接中断' }).waitFor();
  state = 'online';
  await page.getByRole('button', { name: '刷新' }).click();
  await page.locator('.view.overview').waitFor();
  assert.equal(await banner.isVisible(), false);
  await overviewRow.waitFor();
  assert.match(await page.locator('.dk-srv-line').innerText(), /7/);
  state = 'unavailable';
  await page.getByRole('heading', { name: '连接中断' }).waitFor({ timeout: 9000 });
  assert.equal(await overviewRow.count(), 0);
  assert.equal(await banner.isVisible(), false);
  state = 'online';
  await page.getByRole('button', { name: '刷新' }).click();
  await overviewRow.waitFor();
  state = 'locked';
  await page.locator('dialog[open]').waitFor({ timeout: 9000 });
  assert.equal(await banner.isVisible(), false);
  assert.equal(await overviewRow.count(), 0);
  state = 'online';
  loads = 0;
  await page.setViewportSize({ width: 1366, height: 874 });
  await page.goto(origin + '/?lang=zh-Hans#operator');
  await page.locator('.dk-srv-tables table').first().waitFor();
  assert.equal(loads, 0);
  assert.equal(await page.locator('.dk-srv-tables .dk-srv-table').nth(0).locator('tbody tr').count(), 3);
  assert.equal(await page.locator('.dk-srv-tables .dk-srv-table').nth(1).locator('tbody tr').count(), 5);
  assert.ok(await page.getByText('等待玩家离开').isVisible());
  const draft = page.locator('.dk-srv-dock input[aria-label="地址"]').first();
  const save = async (name) => {
    if (output) await page.screenshot({ path: resolve(output, name + '.png') });
  };
  await save('studio-release');
  await page.locator('.dk-power').click();
  await page.locator('.dk-menu button', { hasText: '正常停止' }).click();
  await page.getByText('此操作会断开在线玩家。确定继续吗？').waitFor();
  await page.keyboard.press('Escape');
  await draft.fill('https://example.test/edited');
  warnings = 2;
  await page.locator('.dk-srv-line').getByText('2').waitFor({ timeout: 7000 });
  assert.equal(await draft.inputValue(), 'https://example.test/edited');
  assert.equal(await draft.evaluate((e) => document.activeElement === e), true);
  await page.setViewportSize({ width: 390, height: 844 });
  await page.evaluate(() => window.scrollTo(0, 0));
  await save('studio-release-phone');
  state = 'unavailable';
  await page.locator('.dk-srv-bar button').waitFor({ timeout: 7000 });
  assert.equal(await page.locator('.dk-srv-tables').isVisible(), false);
  state = 'online';
  stale = true;
  await page.locator('.dk-srv-bar button').click();
  await page.locator('.dk-srv-line').getByText(/状态未知|已过期/).waitFor();
  assert.equal(await draft.inputValue(), 'https://example.test/edited');
  stale = false;
  warnings = 0;
  for (
    const [lang, width] of [['zh-Hans', 320], ['zh-Hant', 390], ['ja', 740], ['ko', 960], ['ru', 680], [
      'es',
      480,
    ], ['en', 1366]]
  ) {
    await page.setViewportSize({ width, height: 844 });
    await page.goto(origin + '/?theme=light&lang=' + lang + '#operator');
    await page.locator('.dk-srv-tables table').first().waitFor();
    const sizes = await page.evaluate(() => ({ innerWidth, end: document.documentElement.scrollWidth }));
    assert.ok(sizes.end <= width + 1, lang + ' overflow ' + JSON.stringify(sizes));
    if (lang === 'en') await save('studio-release-light');
  }
  await page.setViewportSize({ width: 1366, height: 874 });
  await page.goto(origin + '/?lang=zh-Hans#overview');
  await overviewRow.waitFor();
  await save('studio-overview');
  recovered = {
    state: 'orphaned',
    pending_deploy: false,
    deployment: { phase: 'interrupted', blocked: 'world_lease_held' },
  };
  await page.reload();
  await overviewRow.waitFor();
  await page.goto(origin + '/?lang=zh-Hans#operator');
  await page.locator('.dk-srv-bar').getByText(/仍可能有玩家在线/).waitFor();
  assert.deepEqual(await page.locator('.dk-srv-acts > span.dk-row button:visible').allTextContents(), ['核查后启动']);
  await save('studio-review');
  await page.getByRole('button', { name: '核查后启动' }).click();
  await page.locator('dialog').getByText(/所选版本与存档/).waitFor();
  await page.keyboard.press('Escape');
  recovered = {
    state: 'stopped',
    pending_deploy: false,
    telemetry: undefined,
    deployment: { phase: 'prepared_offline', candidate_commit: 'abc123' },
  };
  await page.reload();
  await page.locator('.dk-srv-bar').getByText(/实例仍处于停止状态/).waitFor();
  assert.deepEqual(await page.locator('.dk-srv-acts > span.dk-row button:visible').allTextContents(), [
    '启动候选版本',
  ]);
  recovered = {
    state: 'stopped',
    pending_deploy: false,
    telemetry: undefined,
    deployment: { phase: 'cancelled' },
  };
  await page.reload();
  await page.locator('.dk-srv-head').waitFor();
  const netBtn = page.locator('.dk-srv-dock button.dk-sec-head', { hasText: '网络' });
  if ((await netBtn.getAttribute('aria-expanded')) === 'false') await netBtn.click();
  const httpPort = page.locator('.dk-srv-dock input[aria-label="HTTP 端口"]');
  await httpPort.fill('8081');
  savingPort = [];
  await Promise.all([
    page.waitForResponse((r) => r.request().method() === 'PUT' && r.status() === 200),
    page.locator('.dk-srv-foot button.primary').click(),
  ]);
  assert.deepEqual(savingPort, [{ http_port: 8081 }]);
  savingPort = undefined;
  recovered = undefined;
  // Configuration files tab loads directly in Flat Desk without fetching tools.js.
  await page.locator('.dk-srv-tablist button', { hasText: '配置文件' }).click();
  await page.locator('.dk-srv-body').getByText('config.txt').first().waitFor();
  assert.equal(loads, 0);
  await page.goto(origin + '/?lang=zh-Hans#developer');
  await page.locator('.view.developer .dk-dev-parts').waitFor();
  assert.equal(loads, 0);
  await page.unrouteAll({ behavior: 'ignoreErrors' });
  await page.goto(pathToFileURL(resolve(root, 'index.html')).href + '?tool=dmi#atelier');
  await page.locator('.dk-spr').waitFor();
  await page.locator('.demo-banner').waitFor();
  await save('studio-file-workbench');
  assert.deepEqual(issues, []);
  console.log(
    'Studio Flat Desk: offline, opt-in preview, legacy API fallback, embedded retry, live disconnect, 401, and 7-locale layout verified.',
  );
} finally {
  await browser.close();
}
