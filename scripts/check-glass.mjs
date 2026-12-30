// Self-check for the liquid-glass math (Node >= 23 strips the TypeScript types): node scripts/check-glass.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { MAG_PEAK, magnifyScale, maxIconScale, springStep } from "../src/lib/magnify.ts";
import { SIZES, brightDiffusion, frostPreset } from "../src/engine/ThemeEngine.ts";

import { glassPads, MusicWaves } from "../src/lib/ambient.ts";
for (const [edge, inward] of Object.entries({ top: "bottom", bottom: "top", left: "right", right: "left" })) {
  for (const [side, pad] of Object.entries(glassPads[edge])) assert.equal(pad, side === inward ? 56 : 24);
}
const waves = new MusicWaves();
for (const count of [4, 12, 20]) {
  waves.count = count;
  waves.bands.fill(1);
  for (let i = 1; i < count; i += 2) waves.bands[i] = 0;
  const lut = waves.updateLut();
  assert.equal(lut.length, 256);
  assert.equal(lut[0], 0);
  assert.equal(lut.at(-1), 0);
  assert.ok(lut.every((v) => v >= 0 && v <= 1));
  for (let i = 0; i < count; i++) assert.ok(Math.abs(lut[Math.round(255 * (i + 1) / (count + 1))] - waves.bands[i]) < 0.01);
}

// Magnification profile: 1.34x hovered, 0.84x / 0.92x neighbours, 1x beyond.
assert.equal(MAG_PEAK, 1.34);
assert.equal(magnifyScale(0), 1.34);
assert.equal(magnifyScale(1), 0.84);
assert.equal(magnifyScale(2), 0.92);
assert.equal(magnifyScale(3), 1);
// A grown icon never leaves the capsule (+ bulge): 30px icon centred in a 58px pill, 8.5px bulge.
assert.ok(maxIconScale(29, 15, 0, 58, "bottom", 8.5, 4) <= MAG_PEAK);
assert.ok(maxIconScale(23, 18, 0, 46, "bottom", 0, 4) * 18 <= 23 - 1.5);

// Critically damped spring: reaches the target without overshoot, at any frame time.
for (const dt of [1 / 120, 1 / 60, 0.05]) {
  let [x, v] = [0, 0];
  let max = 0;
  for (let i = 0; i < Math.ceil(1 / dt); i++) {
    [x, v] = springStep(x, v, 100, 45, dt);
    max = Math.max(max, x);
  }
  assert.ok(max <= 100 + 1e-9, `overshoot at dt=${dt}: ${max}`);
  assert.ok(Math.abs(x - 100) < 0.01 && Math.abs(v) < 0.5, `settles at dt=${dt}: x=${x} v=${v}`);
}
// Moving right gives a positive velocity (the droplet leans with the motion).
assert.ok(springStep(0, 0, 50, 45, 1 / 60)[1] > 0);

// « Clair ↔ Givré »: blur and tint rise and refraction / clarity / rim fall monotonically.
const radius = (p) => p.offset * 2 ** p.levels;
let prev = frostPreset("liquid-glass", 0);
assert.ok(radius(prev) >= 2 && radius(prev) <= 2.5 && prev.tint <= 0.02 && prev.vibrancy === 1.38);
for (let i = 1; i <= 20; i++) {
  const p = frostPreset("liquid-glass", i / 20);
  assert.ok(radius(p) > radius(prev) && p.tint > prev.tint, `frost rises at ${i / 20}`);
  assert.ok(p.refraction < prev.refraction && p.clarity <= prev.clarity && p.rim < prev.rim, `optics fall at ${i / 20}`);
  assert.ok(p.levels >= 2 && p.levels <= 6 && p.offset >= 0.5 && p.offset <= 3.01, `kawase band at ${i / 20}: ${p.levels}/${p.offset}`);
  prev = p;
}
assert.ok(radius(prev) > 160 && prev.tint > 0.5);
// The matte theme is never fully clear; out-of-range / missing levels are clamped to sane values.
assert.ok(frostPreset("matte-glass", 0).tint > frostPreset("liquid-glass", 0.4).tint);
assert.deepEqual(frostPreset("liquid-glass", 7), frostPreset("liquid-glass", 1));
assert.deepEqual(frostPreset(undefined, Number.NaN), frostPreset("liquid-glass", 0.2));
// The default is crystal clear: barely any blur and a thin veil.
assert.ok(radius(frostPreset("liquid-glass", 0.2)) < 6 && frostPreset("liquid-glass", 0.2).tint < 0.05);
// Clear quarter: near-crystal; midpoint: low tint and ~45% less blur than v0.4.1 (31.7px).
assert.ok(frostPreset("liquid-glass", 0.25).tint <= 0.06 && radius(frostPreset("liquid-glass", 0.25)) < 6);
const mid = frostPreset("liquid-glass", 0.5);
assert.ok(mid.tint >= 0.08 && mid.tint <= 0.14 && radius(mid) < 31.7 * 0.6, JSON.stringify(mid));

// Concentric cards: outer radius - padding - the 1px border (xs, small, medium, large).
assert.deepEqual(Object.values(SIZES).map((s) => s.cardRadius), [13, 15, 16, 15]);

// Adaptive diffusion over bright backdrops: untouched over dark ones, blur grows with brightness,
// stays in the Kawase band, and only blur changes (tint, rim and refraction are the preset's).
for (const level of [0, 0.2, 0.5, 1]) {
  const base = frostPreset("liquid-glass", level);
  assert.deepEqual(brightDiffusion(base, 0), base);
  let prevR = radius(base);
  for (let b = 0.1; b <= 1.0001; b += 0.1) {
    const f = brightDiffusion(base, b);
    assert.ok(radius(f) > prevR && f.levels <= 6 && f.offset >= 0.5 && f.offset <= 3.01, `diffusion at level ${level}, bright ${b}`);
    assert.ok(f.tint === base.tint && f.rim === base.rim && f.refraction === base.refraction);
    prevR = radius(f);
  }
}
// The default glass over a white page gets a light frost (~5 px more blur): text behind softens, the glass stays clear.
assert.ok(radius(brightDiffusion(frostPreset("liquid-glass", 0.2), 1)) > 6 && radius(brightDiffusion(frostPreset("liquid-glass", 0.2), 1)) < 9);

// Bright patches in a dark capture must not switch all widgets to dark ink.
const glass = readFileSync(new URL("../src/components/LiquidGlassCanvas.tsx", import.meta.url), "utf8");
const inkMath = glass.slice(glass.indexOf("const SRGB_LINEAR"), glass.indexOf("console.assert(", glass.indexOf("function inkTarget")));
const inkTarget = Function(stripTypeScriptTypes(inkMath) + "\nreturn inkTarget;")();
for (const previous of [0, 1]) {
  assert.equal(inkTarget(0.3, previous, 0.3), 0);
  assert.equal(inkTarget(0.7, previous, 0.7), 1);
  assert.equal(inkTarget(0.2, previous, 0.48), previous);
}

// Clock flyout second-hand sweep (#169): explicit `from` keyframe keeps inline `transform` as reduced-motion fallback only.
const css = readFileSync(new URL("../src/index.css", import.meta.url), "utf8");
const sweepBlock = css.match(/@keyframes\s+lb-sweep\s*\{([\s\S]*?)\n\}/);
assert.ok(sweepBlock, "@keyframes lb-sweep block must exist in src/index.css");
assert.match(sweepBlock[1], /from\s*\{\s*transform:\s*rotate\(0deg\);\s*\}/);
assert.match(sweepBlock[1], /to\s*\{\s*transform:\s*rotate\(360deg\);\s*\}/);

const formatSource = readFileSync(new URL("../src/lib/format.ts", import.meta.url), "utf8").replace(
  /^import\s+\{[^}]*\}\s+from\s+"\.\.\/i18n";/m,
  'const getLang = () => "en"; const getLocale = () => "en-US"; const t = (k: string) => k;',
);
const { clockSweepDelaySeconds } = await import(
  `data:text/javascript;base64,${Buffer.from(stripTypeScriptTypes(formatSource)).toString("base64")}`
);
const midMinuteDelay = clockSweepDelaySeconds(new Date(2026, 0, 1, 12, 0, 15, 500));
assert.equal(midMinuteDelay, -15.5);
assert.equal(-midMinuteDelay * 6, 93);
assert.ok(Math.abs((-midMinuteDelay / 60) * 360 - 93) < 1e-12);
assert.ok(Object.is(clockSweepDelaySeconds(new Date(2026, 0, 1, 12, 0, 0, 0)), 0));
assert.equal(clockSweepDelaySeconds(new Date(2026, 0, 1, 12, 0, 59, 999)), -59.999);

// Wizard motion-preview CSS must use longhand animation-duration/fill-mode (never `animation: 1.6s both`, which LightningCSS collapses to `animation:none`).
const wizardCss = readFileSync(new URL("../src/styles/wizard.css", import.meta.url), "utf8");
assert.match(wizardCss, /animation-duration:\s*1\.6s/);
assert.match(wizardCss, /animation-fill-mode:\s*both/);
assert.doesNotMatch(wizardCss, /animation:\s*1\.6s\s+both/);

console.log("check-glass: ok");
