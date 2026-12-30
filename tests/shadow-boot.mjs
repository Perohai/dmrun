#!/usr/bin/env node
// End-to-end verification of `dmrun shadow-boot`:
// 1. Healthy world with savefile + text2file writes passes (exit 0) with ZERO live disk mutations.
// 2. World with a startup DM runtime error fails fast (exit 1) and reports runtime_errors=1.
// 3. World hitting a read-only sandbox boundary (world.Export) with 0 errors exits 2 (SKIPPED).
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';

const bin = resolve(process.argv[2] ?? 'target/dev-fast/dmrun');
const dir = mkdtempSync(join(tmpdir(), 'dmrun-shadow-boot-'));

function runShadow(name, dmeBody, env = {}) {
  const work = join(dir, name);
  mkdirSync(work, { recursive: true });
  const dme = join(work, 'world.dme');
  writeFileSync(dme, dmeBody);
  const res = spawnSync(
    bin,
    ['shadow-boot', dme, '--timeout', '30', '--ticks', '2', '--max-runtime-errors', '0'],
    {
      cwd: work,
      encoding: 'utf8',
      env: { ...process.env, DMRUN_CACHE: '0', ...env },
      timeout: 35000,
    },
  );
  return { work, status: res.status, stdout: res.stdout || '', stderr: res.stderr || '' };
}

try {
  // 1. Healthy world performing savefile & text2file writes must pass with zero live disk side effects.
  const ok = runShadow(
    'healthy',
    `/var/fixture_ready = 1
/world
    maxx = 9
    maxy = 9
    maxz = 1
/world/New()
    text2file("must-stay-in-overlay", "live_untouched.txt")
    var/savefile/F = new("changed.sav")
    F["k"] << "v"
    F.Flush()
`,
    { DMRUN_READY_WHEN: 'fixture_ready=1' },
  );
  assert.equal(ok.status, 0, `expected exit 0, got ${ok.status}: ${ok.stderr}`);
  assert.match(ok.stderr, /\[shadow-boot\] PASS .*runtime_errors=0 save_warnings=0/);
  assert.ok(!existsSync(join(ok.work, 'live_untouched.txt')), 'text2file leaked to live worktree');
  assert.ok(!existsSync(join(ok.work, 'changed.sav')), 'savefile leaked to live worktree');
  console.log('PASS shadow-boot succeeds with zero live disk writes');

  // 2. Startup DM runtime error fails with exit 1 and reports runtime_errors=1.
  const bad = runShadow(
    'runtime-err',
    `/world
    maxx = 9
    maxy = 9
    maxz = 1
/world/New()
    var/datum/item = null
    world.log << item.type
`,
  );
  assert.equal(bad.status, 1, `expected exit 1, got ${bad.status}: ${bad.stderr}`);
  assert.match(bad.stderr, /\[shadow-boot\] FAIL runtime_errors=1 save_warnings=0/);
  console.log('PASS shadow-boot catches startup DM runtime error before live drain');

  // 3. External side-effect boundary with 0 errors returns exit 2 (sandbox_boundary).
  const boundary = runShadow(
    'sandbox-boundary',
    `/world
    maxx = 9
    maxy = 9
    maxz = 1
/world/New()
    world.Export("http://127.0.0.1:1/shadow-probe")
`,
  );
  assert.equal(boundary.status, 2, `expected exit 2, got ${boundary.status}: ${boundary.stderr}`);
  assert.match(boundary.stderr, /\[shadow-boot\] SKIPPED sandbox_boundary=/);
  console.log('PASS shadow-boot returns exit 2 cleanly on external sandbox boundary');
} finally {
  rmSync(dir, { recursive: true, force: true });
}
