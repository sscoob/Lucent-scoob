// Self-check for src/lib/ambient.ts (Node >= 23 strips the TypeScript types): node scripts/check-ambient.mjs
import assert from "node:assert/strict";
import { dominantColors, musicPalette, toOklch, MusicWaves, BAND_COUNT, CREST_PX } from "../src/lib/ambient.ts";

const fill = (pixels) => new Uint8ClampedArray(pixels.flatMap(([r, g, b, n]) => Array.from({ length: n }, () => [r, g, b, 255]).flat()));

// Pure red / blue land at their known OKLab hues.
assert.ok(Math.abs(toOklch(255, 0, 0).h - 29.2) < 1);
assert.ok(Math.abs(toOklch(0, 0, 255).h - 264.1) < 1);

// Black, white and grey covers carry no ambiance.
assert.deepEqual(dominantColors(fill([[0, 0, 0, 50], [255, 255, 255, 50], [128, 128, 128, 50]])), []);

// A mostly orange cover with a blue accent: orange first, blue second, greys ignored.
const picked = dominantColors(fill([[240, 120, 30, 600], [30, 90, 230, 250], [20, 20, 20, 900]]));
assert.equal(picked.length, 2);
assert.ok(picked[0].h > 40 && picked[0].h < 70, `orange hue, got ${picked[0].h}`);
assert.ok(picked[1].h > 240 && picked[1].h < 275, `blue hue, got ${picked[1].h}`);
// Calibrated: fixed lightness, soft chroma.
assert.ok(picked.every((c) => c.l === 0.7 && c.c <= 0.16));

// Two near-identical hues collapse into one color.
assert.equal(dominantColors(fill([[220, 40, 40, 300], [230, 60, 50, 300]])).length, 1);

// Missing/neutral art still has three vivid colours. Preserve the cover's actual hue when available.
const fallback = musicPalette([]);
assert.equal(new Set(fallback).size, 3);
assert.match(musicPalette([{ l: 0.7, c: 0.055, h: 355 }])[0], /0\.130 355\.0/);
assert.match(musicPalette(picked)[0], new RegExp(picked[0].h.toFixed(1)));
assert.notDeepEqual(musicPalette(picked), fallback);

// Real spectrum packets contain 20 bytes. Independent bass bins span both
// halves of the dock and keep deep valleys, even on a dense mix.
assert.equal(BAND_COUNT, 20);
const packet = Array(BAND_COUNT).fill(40);
packet.fill(226, 0, 5);
function render(width, fps, bytes = packet) {
  const waves = new MusicWaves();
  assert.ok(waves.receive(bytes, 0, width));
  for (let i = 1; i <= fps / 10; i++) assert.ok(waves.step(i * 1000 / fps, 1 / fps, true));
  return waves;
}
for (const width of [390, 1400]) {
  const waves = render(width, 60);
  const heights = waves.bands.slice(0, waves.count).map((b) => b * CREST_PX);
  assert.ok(Math.max(...heights.slice(0, heights.length / 2)) > 16);
  assert.ok(Math.max(...heights.slice(heights.length / 2)) > 16);
  assert.ok(Math.min(...heights) < 2 && Math.max(...heights) <= 24);
  const fast = render(width, 120);
  assert.ok(fast.bands.every((v, i) => Math.abs(v - waves.bands[i]) < 1e-5));
  const before = waves.strength;
  assert.ok(waves.step(120, 0.02, false) && waves.strength < before);
  assert.equal(waves.step(1200, 1.08, false), false);
  assert.ok(waves.bands.every((b) => b === 0));
  assert.equal(fast.step(1200, 1.1, true), false, "stale spectrum settles");
}
const dense = render(1400, 60, Array(BAND_COUNT).fill(255));
assert.ok(Math.max(...dense.bands) > 0.85 && Math.min(...dense.bands) < 0.25);
const silent = new MusicWaves();
for (const bytes of [[], [1], Array(20).fill(NaN), Array(20).fill(-1), Array(20).fill(0)]) {
  assert.equal(silent.receive(bytes, 0, 400), false);
  assert.equal(silent.step(16, 0.016, true), false);
}
console.log("ambient: ok");
