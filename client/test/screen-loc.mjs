import test from 'node:test';
import assert from 'node:assert/strict';
import { screenCoord, screenLocUsesEdgeAlignment, screenPositions } from '../dist/view.js';

test('screenCoord and screenPositions support chained and double-signed BYOND offsets', () => {
  // Nova/tg right-hand HUD slot: ui_hand_position(2) -> "CENTER+-1:16,SOUTH+0:5"
  assert.deepStrictEqual(screenPositions('CENTER+-1:16,SOUTH+0:5', 15, 15), [[208, 5]]);
  // Left-hand HUD slot: ui_hand_position(1) -> "CENTER+0:16,SOUTH+0:5"
  assert.deepStrictEqual(screenPositions('CENTER+0:16,SOUTH+0:5', 15, 15), [[240, 5]]);
  // Double-minus sign folding: CENTER--1:16 === CENTER+1:16
  assert.deepStrictEqual(screenPositions('CENTER--1:16,SOUTH+0:5', 15, 15), [[272, 5]]);
  // Multi-term chained offset: ui_perk_position(2) -> "WEST+0.5:12,NORTH-2-1:20"
  assert.deepStrictEqual(screenPositions('WEST+0.5:12,NORTH-2-1:20', 15, 15), [[28, 372]]);
  // Mixed chained signs & fractional offsets
  assert.deepStrictEqual(screenPositions('CENTER+-1+0.5:16,NORTH-2+0.5:20', 15, 15), [[224, 420]]);
  assert.deepStrictEqual(screenPositions('CENTER + -1 + 0.5 : 16, NORTH - 2 - 1 : 20', 15, 15), [[224, 372]]);
  // Single-token CENTER with chained offsets
  assert.deepStrictEqual(screenPositions('CENTER+-1:16', 15, 15), [[208, 224]]);
  assert.deepStrictEqual(screenPositions('CENTER-2-1:4', 15, 15), [[132, 224]]);
  // Double-signed pixel offset (e.g. NORTH+0:--6)
  assert.deepStrictEqual(screenPositions('WEST+0:6,NORTH+0:--6', 15, 15), [[6, 454]]);
  // Numeric base with chained offsets & negative pixel offset
  assert.deepStrictEqual(screenPositions('3+1-0.5:-4,2-1:8', 15, 15), [[76, 8]]);
  // Swapped axes and keywords
  assert.deepStrictEqual(screenPositions('NORTH-0,1', 21, 15), [[0, 448]]);
  assert.deepStrictEqual(screenPositions('SOUTH:6,CENTER-3', 15, 15), [[128, 6]]);
  assert.equal(screenCoord('NORTH-2-1:20', 15, false), 372);
  assert.equal(screenCoord('CENTER+-1:16', 15, true), 208);
});

test('screenPositions distinguishes primary map prefixes from secondary maps', () => {
  assert.deepStrictEqual(screenPositions('character_preview_1:1,1', 15, 15), []);
  assert.deepStrictEqual(screenPositions('character_preview_[0x2001234]:1,1', 15, 15), []);
  assert.deepStrictEqual(screenPositions('lobby_map:CENTER', 15, 15), []);
  assert.deepStrictEqual(screenPositions('map:1,1', 15, 15), [[0, 0]]);
  assert.deepStrictEqual(screenPositions('mapwindow.map:CENTER+-1:16,SOUTH+0:5', 15, 15), [[208, 5]]);
});

test('screenCoord and screenPositions reject malformed axes', () => {
  for (const bad of [
    'CENTER1,SOUTH',
    'CENTER+-,SOUTH',
    'CENTER---1,SOUTH',
    'CENTER+1 2,SOUTH',
    'CENTER:abc,SOUTH',
    'CENTER:,SOUTH',
    'CENTER:1:2,SOUTH',
    'CENTERED,SOUTH',
    'CENTERED',
  ]) {
    assert.deepStrictEqual(screenPositions(bad, 15, 15), [], `expected empty for ${bad}`);
  }
  assert.equal(screenCoord('NORTH+1', 15, true), null);
  assert.equal(screenCoord('EAST-1', 15, false), null);
});

test('screenPositions expands full 29x17 WEST,SOUTH to EAST,NORTH without truncating top rows', () => {
  const positions = screenPositions('WEST,SOUTH to EAST,NORTH', 29, 17);
  assert.equal(positions.length, 29 * 17);
  assert.deepStrictEqual(positions[0], [0, 0]);
  assert.deepStrictEqual(positions.at(-1), [(29 - 1) * 32, (17 - 1) * 32]);

  // Pathological spans remain capped at 4096.
  const capped = screenPositions('WEST,SOUTH to EAST,NORTH', 100, 100);
  assert.equal(capped.length, 4096);
});

test('screenPositions supports percentage offsets, edge-alignment icon sizes, MIDDLE, and corners', () => {
  assert.equal(screenLocUsesEdgeAlignment('BOTTOM,LEFT+50%'), true);
  assert.equal(screenLocUsesEdgeAlignment('WEST,SOUTH to EAST,NORTH'), false);
  assert.equal(screenLocUsesEdgeAlignment('CENTER+-1:16,SOUTH+0:5'), false);
  assert.equal(screenLocUsesEdgeAlignment('left_map:1,1'), false);
  assert.equal(screenLocUsesEdgeAlignment('map:TOP,LEFT'), true);

  // TG/TianGuan13 nuke explosion cinematic: 512x512 sprite at "BOTTOM,LEFT+50%"
  assert.deepStrictEqual(screenPositions('BOTTOM,LEFT+50%', 19, 15, 512, 512), [[48, 0]]);
  assert.deepStrictEqual(screenPositions('BOTTOM,LEFT+50%', 15, 15, 512, 512), [[-16, 0]]);
  // Default 32x32 icon matches existing behavior
  assert.deepStrictEqual(screenPositions('TOP,LEFT', 15, 15), [[0, 448]]);
  assert.deepStrictEqual(screenPositions('BOTTOM,LEFT+50%', 15, 15), [[224, 0]]);
  // Lobby background (151x123) at "TOP,CENTER:-61" on 15x15
  assert.deepStrictEqual(screenPositions('TOP,CENTER:-61', 15, 15, 151, 123), [[163, 357]]);
  // Edge alignment RIGHT, LEFT+100%, MIDDLE, and compound corners
  assert.deepStrictEqual(screenPositions('RIGHT,TOP', 15, 15, 64, 48), [[416, 432]]);
  assert.deepStrictEqual(screenPositions('LEFT+100%,BOTTOM+100%', 15, 15, 64, 48), [[416, 432]]);
  assert.deepStrictEqual(screenPositions('MIDDLE', 15, 15, 64, 48), [[208, 216]]);
  assert.deepStrictEqual(screenPositions('TOPRIGHT', 15, 15, 64, 48), [[416, 432]]);
  assert.deepStrictEqual(screenPositions('BOTTOMLEFT', 15, 15, 64, 48), [[0, 0]]);
  assert.deepStrictEqual(screenPositions('NORTHEAST', 15, 15, 64, 48), [[448, 448]]);
  // Grid keywords & bare percentages ignore icon size
  assert.deepStrictEqual(screenPositions('WEST+50%,SOUTH+50%', 15, 15, 512, 512), [[224, 224]]);
  assert.deepStrictEqual(screenPositions('50%,100%', 15, 15, 512, 512), [[224, 448]]);
  assert.deepStrictEqual(screenPositions('0%,0%', 15, 15, 512, 512), [[0, 0]]);

  for (const bad of [
    'LEFT50%,BOTTOM',
    'LEFT+%,BOTTOM',
    'LEFT+50%%,BOTTOM',
    '50%1,BOTTOM',
    'CENTER:50%,SOUTH',
    'MIDDLEED,SOUTH',
    'TOPLEFTED',
  ]) {
    assert.deepStrictEqual(screenPositions(bad, 15, 15), [], `expected empty for ${bad}`);
  }
});

test('screenLoc handles NaN/non-finite and negative coordinates via Euclidean modulo (#312)', async () => {
  const { screenLoc } = await import('../dist/input.js');
  assert.equal(screenLoc(0, 0), '1:1,1:1');
  assert.equal(screenLoc(31.9, 32.0), '1:32,2:1');
  // NaN / Infinity must never emit "NaN:NaN,NaN:NaN".
  assert.equal(screenLoc(NaN, 10), '1:1,1:1');
  assert.equal(screenLoc(10, NaN), '1:1,1:1');
  assert.equal(screenLoc(Infinity, -Infinity), '1:1,1:1');
  // Negative coordinates must match Rust rem_euclid (pixel offset stays in 1..=32).
  assert.equal(screenLoc(-0.1, -0.1), '0:32,0:32');
  assert.equal(screenLoc(-1, -5), '0:32,0:28');
  assert.equal(screenLoc(-32, -32.1), '0:1,-1:32');
});
