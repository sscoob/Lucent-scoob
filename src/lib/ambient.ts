// « Ambiance Musique »: 2–3 dominant, harmonious colors from a cover-art thumbnail, calibrated in
// OKLCH so the glow behind the bar stays soft and never fights the text. Pure (no DOM): the dock
// samples the cover on an offscreen canvas and passes the RGBA pixels here.

export interface Oklch {
  l: number;
  c: number;
  h: number;
}

function linear(v: number): number {
  const c = v / 255;
  return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
}

/** sRGB (0–255) -> OKLCH (Björn Ottosson's OKLab matrices). */
export function toOklch(r: number, g: number, b: number): Oklch {
  const lr = linear(r);
  const lg = linear(g);
  const lb = linear(b);
  const l = Math.cbrt(0.4122214708 * lr + 0.5363325363 * lg + 0.0514459929 * lb);
  const m = Math.cbrt(0.2119034982 * lr + 0.6806995451 * lg + 0.1073969566 * lb);
  const s = Math.cbrt(0.0883024619 * lr + 0.2817188376 * lg + 0.6299787005 * lb);
  const L = 0.2104542553 * l + 0.793617785 * m - 0.0040720468 * s;
  const A = 1.9779984951 * l - 2.428592205 * m + 0.4505937099 * s;
  const B = 0.0259040371 * l + 0.7827717662 * m - 0.808675766 * s;
  const h = (Math.atan2(B, A) * 180) / Math.PI;
  return { l: L, c: Math.hypot(A, B), h: h < 0 ? h + 360 : h };
}

const BINS = 18;
/** Too dark, too light or too dull to carry an ambiance (blacks, whites, greys). */
const MIN_L = 0.28;
const MAX_L = 0.94;
const MIN_C = 0.05;
/** Picked hues are at least this far apart, so the glow is not three shades of one color. */
const MIN_HUE_GAP = 35;
/** Output calibration: balanced lightness, chroma capped so the glow stays soft. */
const OUT_L = 0.7;
const MAX_OUT_C = 0.16;

function hueGap(a: number, b: number): number {
  const d = Math.abs(a - b) % 360;
  return d > 180 ? 360 - d : d;
}

/**
 * Up to `max` dominant colors of an RGBA buffer, most prominent first. Vivid pixels weigh more than
 * dull ones; an empty array means the cover has no usable color (use the playback fallback).
 */
export function dominantColors(rgba: ArrayLike<number>, max = 3): Oklch[] {
  const bins = Array.from({ length: BINS }, () => ({ w: 0, l: 0, c: 0, x: 0, y: 0 }));
  let total = 0;
  for (let i = 0; i + 3 < rgba.length; i += 4) {
    if (rgba[i + 3] < 200) continue;
    const p = toOklch(rgba[i], rgba[i + 1], rgba[i + 2]);
    if (p.l < MIN_L || p.l > MAX_L || p.c < MIN_C) continue;
    const bin = bins[Math.floor(p.h / (360 / BINS)) % BINS];
    const w = p.c;
    const rad = (p.h * Math.PI) / 180;
    bin.w += w;
    bin.l += p.l * w;
    bin.c += p.c * w;
    bin.x += Math.cos(rad) * w;
    bin.y += Math.sin(rad) * w;
    total += w;
  }
  if (total === 0) return [];
  const ranked = bins
    .filter((b) => b.w >= total * 0.06)
    .sort((a, b) => b.w - a.w)
    .map((b) => {
      const h = (Math.atan2(b.y, b.x) * 180) / Math.PI;
      return { l: b.l / b.w, c: b.c / b.w, h: h < 0 ? h + 360 : h };
    });
  const picked: Oklch[] = [];
  for (const color of ranked) {
    if (picked.length >= max) break;
    if (picked.every((p) => hueGap(p.h, color.h) >= MIN_HUE_GAP)) picked.push(color);
  }
  return picked.map((p) => ({ l: OUT_L, c: Math.min(p.c * 1.1, MAX_OUT_C), h: p.h }));
}

export function oklchCss(color: Oklch): string {
  return `oklch(${(color.l * 100).toFixed(1)}% ${color.c.toFixed(3)} ${color.h.toFixed(1)})`;
}

/** Preserve cover hues, lifting muted art and extending a single colour across the dock. */
export function musicPalette(colors: Oklch[]): string[] {
  const primary = colors[0] ?? { l: OUT_L, c: MAX_OUT_C, h: 40 };
  const palette = colors.length ? [...colors] : [primary, { ...primary, h: 310 }, { ...primary, h: 255 }];
  if (palette.length === 1) palette.push({ ...primary, h: (primary.h + 325) % 360 });
  if (palette.length === 2) palette.push({ ...primary, h: (primary.h + 35) % 360 });
  return palette.map((color) => oklchCss({ ...color, c: Math.max(0.13, color.c) }));
}

// The audio worker emits 20 log bands as bytes. Interleave the octaves so
// neighbouring bass bins land on different parts of the rim.
const ORDER = [15, 5, 12, 1, 18, 8, 13, 3, 17, 6, 10, 0, 16, 9, 4, 19, 11, 2, 14, 7];
export const BAND_COUNT = ORDER.length;
export const CREST_PX = 24;

// CSS pixels. Only the edge facing the desktop needs room for a crest.
export const PAD = 24;
const INWARD = PAD + CREST_PX + 8;
export const glassPads = {
  bottom: { left: PAD, bottom: PAD, right: PAD, top: INWARD },
  top: { left: PAD, bottom: INWARD, right: PAD, top: PAD },
  left: { left: PAD, bottom: PAD, right: INWARD, top: PAD },
  right: { left: INWARD, bottom: PAD, right: PAD, top: PAD },
};

function tangent(a: number, b: number) {
  return a * b > 0 ? 2 * a * b / (a + b) : 0;
}

export class MusicWaves {
  readonly lut = new Float32Array(256);

  // Monotone cubic Hermite spline with flat extrema and resting end caps.
  updateLut() {
    const n = this.lut.length - 1;
    for (let j = 0; j <= n; j++) {
      const x = j * (this.count + 1) / n;
      const i = Math.floor(x) - 1;
      const t = x - (i + 1);
      const a = this.bands[i - 1] ?? 0;
      const b = i < this.count ? this.bands[i] ?? 0 : 0;
      const c = i + 1 < this.count ? this.bands[i + 1] : 0;
      const d = i + 2 < this.count ? this.bands[i + 2] : 0;
      const slope = (1 - t) * tangent(b - a, c - b) - t * tangent(c - b, d - c);
      this.lut[j] = b + (c - b) * t * t * (3 - 2 * t) + t * (1 - t) * slope;
    }
    return this.lut;
  }

  readonly bands = new Float32Array(BAND_COUNT);
  private readonly target = new Float32Array(BAND_COUNT);
  private at = -Infinity;
  private beat = 0;
  strength = 0;
  count = BAND_COUNT;

  receive(bytes: number[], now: number, span: number) {
    if (!Array.isArray(bytes) || bytes.length !== BAND_COUNT || bytes.some((b) => !Number.isFinite(b))) return false;
    this.at = now;
    // Short docks get fewer, wider hills. Keep the strongest note in each group.
    this.count = Math.min(BAND_COUNT, Math.max(4, Math.floor(span / 48) - 1));
    const level = (i: number) => Math.max(0, Math.min(1, bytes[i] / 255));
    let sum = 0;
    let bass = 0;
    for (let i = 0; i < BAND_COUNT; i++) {
      sum += level(i);
      if (i < 6) bass = Math.max(bass, level(i));
    }
    const mean = sum / BAND_COUNT;
    this.beat = 0.55 * bass + 0.45 * mean;
    // Remove the common energy floor. Dense mixes still have valleys, and
    // isolated transients keep their full height.
    const floor = Math.min(0.78, mean * 0.91);
    this.target.fill(0);
    for (let i = 0; i < BAND_COUNT; i++) {
      const j = Math.floor(i * this.count / BAND_COUNT);
      const x = Math.max(0, (level(ORDER[i]) - floor) / (0.96 - floor));
      this.target[j] = Math.max(this.target[j], Math.min(1, x * x * 1.34));
    }
    // Broadband hits can drive adjacent groups equally hard. Deepen the
    // valleys on the quieter side without damping an isolated crest.
    let left = 0;
    for (let i = 0; i < this.count; i++) {
      const v = this.target[i];
      const neighbour = Math.max(left, this.target[i + 1] ?? 0);
      const dip = Math.min(1, neighbour * 1.8) * Math.max(0, Math.min(1, 1 + (neighbour - v) * 3));
      this.target[i] *= 1 - dip * (i % 2 ? 0.08 : 0.81);
      left = v;
    }
    return this.beat > 0;
  }

  /** Seconds-based attack and decay. Snap the tail to zero so rAF can sleep. */
  step(now: number, dt: number, enabled: boolean): boolean {
    if (!enabled) this.at = -Infinity;
    const fresh = now - this.at < 180;
    const attack = 1 - Math.exp(-dt / 0.024);
    const decay = 1 - Math.exp(-dt / (fresh ? 0.068 : 0.085));
    const ease = (v: number, goal: number) => {
      const next = v + (goal - v) * (goal > v ? attack : decay);
      return goal === 0 && next < 0.001 ? 0 : next;
    };
    this.strength = ease(this.strength, fresh ? this.beat : 0);
    let active = this.strength > 0;
    for (let i = 0; i < BAND_COUNT; i++) {
      this.bands[i] = ease(this.bands[i], fresh ? this.target[i] : 0);
      active ||= this.bands[i] > 0;
    }
    return active;
  }
}
