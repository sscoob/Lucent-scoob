// WebGL2 liquid glass: the live desktop behind the dock seen through a curved, refracting capsule.
//
// Pipeline (renders only when a new backdrop frame arrives, the canvas resizes, the optics change,
// the cursor moves, music waves play or the adaptive luminance is still easing, never on an idle rAF
// loop, so a static desktop costs zero GPU work):
//   upload  glass://capture BGRA  ->  source texture (swizzled to RGB in the first pass)
//           The live capture includes a 64px margin around the pill (X-Inner says where the pill
//           is), so the blur, the bulge and the shadow read real colour beyond the pill's edge.
//   pass 1  dual-Kawase blur pyramid; depth and offset come from the « Clair ↔ Givré » slider
//           (~8px effective radius when clear, ~170px when deeply frosted).
//   pass 1b separable Gaussian at half resolution on top of the pyramid (irons out Kawase
//           diamonds). The deepest pyramid level is read back (a few dozen texels) for the mean
//           luminance behind the pill, eased over ~300ms.
//   pass 2  composite, all from one deformed SDF `d` so rim, bevel, glint and shadow stay cohesive:
//             · curved meniscus: a 26px convex bevel, height h = sqrt(1 − (1 − s)²); UVs bend
//               inward along −∇d by (1 − h)^1.85 · refraction, so desktop lines bow and wrap round
//               the capsule edge while the flat centre stays undistorted. The rim looks through the
//               barely blurred first pyramid level (clear glass), the flat through the frost.
//             · prism rim: R/B split ≤ 0.0012 along the normal, outermost 2px bevel only, none
//               under the cursor droplet (no rainbow halo round the pointer)
//             · liquid droplet: the screen-centre rim swells under the cursor (Gaussian, 8.5px)
//               with capillary pinches (≈ −1.8px) on both sides; the motion leans it; the
//               screen-edge rim swells a little when the cursor rides it; the ends stretch ~3px
//             · dual-layer Fresnel: crisp 1px outer edge reflection + soft top-lip bevel light,
//               a glossy top sheen, a bottom inner reflection, and a specular glint gliding along
//               the warped rim with the cursor, all tinted by the dock's live ambient colour
//               (Ambiance Musique), eased like the CSS bar glow, plus a tinted glow in the meniscus
//             · vibrancy ×1.32 (luminance preserving), adaptive veil from the scene luminance,
//               soft inner shadow, anti-aliased mask, drop shadow from the same SDF.
//               Hover only re-runs this composite pass; the blur stays cached.

import { convertFileSrc } from "@tauri-apps/api/core";
import { useEffect, useRef, useState } from "react";
import { brightDiffusion, type FrostPreset } from "../engine/ThemeEngine";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { isExtraDock, subscribe } from "../lib/ipc";
import type { DockPosition } from "../types/lucent";
import { CREST_PX, MusicWaves, PAD, glassPads } from "../lib/ambient";
import { getGlassHover, onGlassHover } from "../lib/magnify";

const VERT = `#version 300 es
in vec2 a_pos;
out vec2 v_uv;
void main() {
  v_uv = a_pos * 0.5 + 0.5;
  gl_Position = vec4(a_pos, 0.0, 1.0);
}`;

const KAWASE_DOWN = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 o;
uniform sampler2D u_tex;
uniform vec2 u_halfpixel;
uniform float u_offset;
uniform float u_bgra;   // 1.0 for the raw capture (BGRA + top-down -> bottom-up flip), 0.0 afterwards
void main() {
  vec2 uv = vec2(v_uv.x, mix(v_uv.y, 1.0 - v_uv.y, u_bgra));
  vec2 hp = u_halfpixel * u_offset;
  vec4 sum = texture(u_tex, uv) * 4.0;
  sum += texture(u_tex, uv - hp);
  sum += texture(u_tex, uv + hp);
  sum += texture(u_tex, uv + vec2(hp.x, -hp.y));
  sum += texture(u_tex, uv - vec2(hp.x, -hp.y));
  sum /= 8.0;
  o = vec4(mix(sum.rgb, sum.bgr, u_bgra), 1.0);
}`;

const KAWASE_UP = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 o;
uniform sampler2D u_tex;
uniform vec2 u_halfpixel;
uniform float u_offset;
void main() {
  vec2 hp = u_halfpixel * u_offset;
  vec4 sum = texture(u_tex, v_uv + vec2(-hp.x * 2.0, 0.0));
  sum += texture(u_tex, v_uv + vec2(-hp.x, hp.y)) * 2.0;
  sum += texture(u_tex, v_uv + vec2(0.0, hp.y * 2.0));
  sum += texture(u_tex, v_uv + vec2(hp.x, hp.y)) * 2.0;
  sum += texture(u_tex, v_uv + vec2(hp.x * 2.0, 0.0));
  sum += texture(u_tex, v_uv + vec2(hp.x, -hp.y)) * 2.0;
  sum += texture(u_tex, v_uv + vec2(0.0, -hp.y * 2.0));
  sum += texture(u_tex, v_uv + vec2(-hp.x, -hp.y)) * 2.0;
  o = sum / 12.0;
}`;

// Separable Gaussian using CPU-precomputed bilinear-paired weights/offsets (zero exp() in shader;
// 5 taps at default/medium frost, max 19 taps at full frost — 5x-8x faster than fixed 25-tap loop).
const MAX_GAUSS_PAIRS = 9;
const GAUSS = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 o;
uniform sampler2D u_tex;
uniform vec2 u_dir;
uniform int u_taps;
uniform float u_w0;
uniform float u_off[${MAX_GAUSS_PAIRS}];
uniform float u_w[${MAX_GAUSS_PAIRS}];
void main() {
  vec4 sum = texture(u_tex, v_uv) * u_w0;
  for (int i = 0; i < ${MAX_GAUSS_PAIRS}; i++) {
    if (i >= u_taps) break;
    vec2 d = u_dir * u_off[i];
    sum += (texture(u_tex, v_uv + d) + texture(u_tex, v_uv - d)) * u_w[i];
  }
  o = sum;
}`;

const COMPOSITE = `#version 300 es
precision highp float;
in vec2 v_uv;
out vec4 o;
uniform sampler2D u_blur;     // frosted desktop
uniform sampler2D u_sharp;    // first pyramid level: barely blurred desktop, seen through the rim
uniform vec2 u_size;          // canvas size in device px
uniform vec4 u_pad;           // left, bottom, right, top in device px
uniform float u_radius;       // corner radius in device px
uniform float u_dpr;
uniform vec4 u_tint;          // veil colour + base opacity
uniform vec4 u_inner;         // pill rect inside the captured frame: xy = offset, zw = scale (uv)
uniform float u_refract;      // inward rim displacement, device px
uniform float u_clarity;      // 0..1, sharp desktop share at the rim
uniform float u_rim;          // specular strength
uniform float u_pure;         // 1 = flat body in u_body (Pure OLED Black, the matte app-icon themes)
uniform float u_solid;        // 1 = zero-FBO solid/extra-dock mode (skip backdrop refraction/dispersion)
uniform vec3 u_body;          // the solid theme's surface colour (black when not solid)
uniform float u_vibrancy;     // saturation boost
uniform float u_ink; // -1 for solid surfaces, 0 for light text, 1 for dark text
uniform float u_lum;          // eased mean luminance behind the pill, 0..1
uniform float u_hoverActive;  // 0..1 envelope
uniform float u_hoverX;       // spring-smoothed cursor, device px from the canvas' left edge
uniform float u_hoverY;       // −1 at the screen-edge rim .. +1 at the screen-centre rim
uniform float u_hoverVel;     // CSS px/s
uniform float u_hoverRadius;  // droplet sigma, device px
uniform float u_edgeDir;      // +1 docked at the bottom (centre side = up), −1 docked at the top
uniform vec2 u_wave;          // seconds, smoothed bass + overall energy
uniform sampler2D u_heights;
uniform vec2 u_gap;           // room at screen edge and end caps, CSS px
uniform vec2 u_inward;        // unit vector from dock edge toward screen centre
uniform vec3 u_amb[3];        // the dock's live ambient palette (cover art), eased; [0] tints highlights
#define u_ambient u_amb[0]
uniform float u_ambientMix;   // 0 neutral white highlights .. 1 tinted by u_ambient
uniform float u_tintFill;     // 0 .. 1 coloured-glass body from u_amb (chosen glass tint; 0 for the music glow)

float ambLayer(vec2 uv, float cx, float k) {
  return k * max(0.0, 1.0 - length((uv - vec2(cx, 0.5)) / vec2(0.42, 1.5)) / 0.72);
}

float sdRoundedBox(vec2 p, vec2 b, float r) {
  vec2 q = abs(p) - b + r;
  return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
}

vec3 frost(vec2 uv) { return texture(u_blur, u_inner.xy + uv * u_inner.zw).rgb; }
vec3 clear(vec2 uv) { return texture(u_sharp, u_inner.xy + uv * u_inner.zw).rgb; }

float sigma() { return max(u_hoverRadius, 1.0); }
float cursorX() { return u_hoverX - (u_size.x + u_pad.x - u_pad.z) * 0.5; }

float dropletPx(float x) {
  if (u_hoverActive <= 0.0001) return 0.0;
  float sig = sigma();
  float dx = x - cursorX();
  float lean = clamp(u_hoverVel / 1400.0, -1.0, 1.0);
  float R = sig * (1.0 - 0.3 * lean * tanh(1.5 * dx / sig));
  float u2 = dx * dx / (R * R);
  return u_hoverActive * u_dpr * (13.71 * exp(-0.5 * u2) - 5.21 * exp(-0.125 * u2));
}

struct PillGeom {
  vec2 p;
  vec2 c;
  vec2 hb;
  float r;
};

PillGeom pillGeom(vec2 p, vec2 hp, float r) {
  if (u_wave.y > 0.0) {
    vec2 axis = abs(u_inward.yx);
    float span = max(1.0, dot(hp, axis) - r);
    float x = clamp(0.5 + 0.5 * dot(p, axis) / span, 0.0, 1.0);
    float swell = texture(u_heights, vec2((x * 255.0 + 0.5) / 256.0, 0.5)).r * ${CREST_PX}.0 * u_dpr;
    p -= 0.5 * swell * u_inward;
    hp += 0.5 * swell * abs(u_inward);
  }
  if (u_hoverActive <= 0.0001) {
    return PillGeom(p, vec2(0.0), hp, r);
  }
  float b = dropletPx(p.x);
  float riding = smoothstep(0.1, 0.9, -u_hoverY);
  float bc = b * (1.0 - 0.25 * riding);
  float be = min(b * 0.32 * riding, max(0.0, u_gap.x - 1.0) * u_dpr);
  float bTop = u_edgeDir > 0.0 ? bc : be;
  float bBot = u_edgeDir > 0.0 ? be : bc;
  float cx = cursorX();
  float reach = 2.5 * sigma();
  float sR = u_hoverActive * 3.0 * u_dpr * smoothstep(hp.x - reach, hp.x, cx);
  float sL = u_hoverActive * 3.0 * u_dpr * smoothstep(hp.x - reach, hp.x, -cx);
  vec2 hb = vec2(hp.x + 0.5 * (sL + sR), hp.y + 0.5 * (bTop + bBot));
  vec2 c = vec2(0.5 * (sR - sL), 0.5 * (bTop - bBot));
  return PillGeom(p, c, hb, clamp(r + 0.5 * (bTop + bBot), 0.0, hb.y));
}

float sdPill(vec2 p, vec2 hp, float r) {
  PillGeom g = pillGeom(p, hp, r);
  return sdRoundedBox(g.p - g.c, g.hb, g.r);
}

void main() {
  vec2 hp = (u_size - u_pad.xy - u_pad.zw) * 0.5;
  vec2 pill_size = hp * 2.0;
  vec2 p = v_uv * u_size - u_pad.xy - hp;
  float r = min(u_radius, min(hp.x, hp.y));
  PillGeom g = pillGeom(p, hp, r);
  float d = sdRoundedBox(g.p - g.c, g.hb, g.r);

  // Derivatives MUST run in uniform control flow before any early return.
  vec2 gradient = vec2(dFdx(d), dFdy(d));

  // Fast bounding cull before shadow/glow or any texture fetch (max shadow shift is 5*dpr + 16*dpr).
  if (d > 22.0 * u_dpr) {
    o = vec4(0.0);
    return;
  }

  float outerD = d;
  d /= max(1.0, length(gradient));
  float alpha = 1.0 - smoothstep(-0.75 * u_dpr, 0.75 * u_dpr, d);

  vec2 puv = (p + hp) / pill_size;
  float along = dot(puv, abs(u_inward.yx));
  float drift = u_wave.y * 0.15 * sin(4.0 * along - 1.7 * u_wave.x);
  vec3 sweep = vec3(1.0);
  if (u_tintFill > 0.0001 || u_ambientMix > 0.0001) {
    float hue = mix(along + drift, puv.x, u_tintFill);
    sweep = mix(mix(u_amb[0], u_amb[1], clamp(hue * 2.0, 0.0, 1.0)), u_amb[2], clamp(hue * 2.0 - 1.0, 0.0, 1.0));
  }

  vec3 col = vec3(0.0);
  if (alpha > 0.0001) {
    if (u_pure > 0.999) {
      col = u_body;
    } else {
      vec2 n = normalize(gradient + 1e-6);
      float wet = u_wave.y * max(dot(n, u_inward), 0.0);
      float sig = sigma();
      float dxc = p.x - cursorX();
      float prox = u_hoverActive > 0.0001 ? u_hoverActive * exp(-0.5 * dxc * dxc / (sig * sig)) : 0.0;

      // Curved meniscus: glass height rises from 0 at the rim to 1 on the flat, 26px in.
      float s = clamp(-d / (26.0 * u_dpr), 0.0, 1.0);
      float h = sqrt(max(0.0, 1.0 - (1.0 - s) * (1.0 - s)));
      float rimF = 1.0 - h;

      if (u_solid > 0.5) {
        // Extra docks / solid capture fallback: skip backdrop refraction & dispersion completely,
        // keeping tint, ambient sweep, rim highlights, droplet bulge, and 20-band music waves intact.
        col = u_body;
      } else {
        float bend = rimF > 0.0001 ? pow(rimF, 1.85) : 0.0;
        vec2 uv = puv - n * bend * u_refract * (1.0 + 0.35 * prox + 0.42 * wet) / pill_size;

        if (prox > 0.0001) {
          vec2 lensCenter = vec2((u_hoverX - u_pad.x) / pill_size.x, 0.5);
          vec2 toC = uv - lensCenter;
          float lens = 0.12 * prox * (1.0 - 0.5 * clamp(length(toC * vec2(pill_size.x / pill_size.y, 1.0)) * 0.5, 0.0, 1.0));
          uv = lensCenter + toC * (1.0 - lens);
        }

        float centreSharp = 0.55 * (1.0 - smoothstep(0.4, 0.8, u_lum));
        float sharpMix = u_clarity * mix(centreSharp, 1.0, rimF > 0.0001 ? pow(rimF, 0.8) : 0.0);
        sharpMix += (1.0 - sharpMix) * wet * (rimF > 0.0001 ? sqrt(rimF) : 0.0) * 0.52;

        // Keep sharp desktop lettering out of the label area, including frozen snapshots.
        sharpMix *= smoothstep(-8.0 * u_dpr, -2.0 * u_dpr, d);

        // Only split R/B on the outermost 2px bevel (away from the droplet). Interior pixels fetch 1-2x instead of 6x.
        float bevel2 = smoothstep(-2.0 * u_dpr, 0.0, d);
        if (bevel2 > 0.0001 && prox < 0.9999) {
          vec2 disp = n * 0.0012 * bevel2 * (1.0 - prox) * vec2(1.0, pill_size.x / pill_size.y);
          vec3 fr = vec3(frost(uv + disp).r, frost(uv).g, frost(uv - disp).b);
          if (sharpMix > 0.001) {
            vec3 cl = vec3(clear(uv + disp).r, clear(uv).g, clear(uv - disp).b);
            col = mix(fr, cl, sharpMix);
          } else {
            col = fr;
          }
        } else {
          col = frost(uv);
          if (sharpMix > 0.001) {
            col = mix(col, clear(uv), sharpMix);
          }
        }

        float luma = dot(col, vec3(0.2126, 0.7152, 0.0722));
        col = max(mix(vec3(luma), col, u_vibrancy), 0.0);

        float veil = clamp(0.26 * u_tint.a + 0.07 * smoothstep(0.35, 0.95, u_lum) + 0.04 * smoothstep(0.55, 0.98, luma), 0.0, 0.9);
        col = mix(col, u_tint.rgb, veil);
        col = mix(col, vec3(1.0), 0.02 + 0.2 * u_tint.a);
      }

      if (u_tintFill > 0.0001) {
        col = mix(col, mix(col * sweep * 1.7, sweep, 0.5), 0.6 * u_tintFill);
      }

      float inner = smoothstep(-16.0 * u_dpr, 0.0, d);
      if (inner > 0.0001) {
        col *= 1.0 - 0.07 * inner * inner * (0.55 + 0.45 * clamp(-n.y, 0.0, 1.0));
      }

      vec3 hl = mix(vec3(1.0), u_ambient, 0.62 * u_ambientMix);
      if (u_ambientMix > 0.0001 && rimF > 0.0001) {
        col += u_ambient * (rimF * rimF) * 0.14 * u_ambientMix;
      }

      float top = smoothstep(0.0, 0.95, n.y);
      float bottom = smoothstep(0.25, 0.9, -n.y);
      float fresnel = smoothstep(-1.0 * u_dpr, 0.0, d) * (1.0 - smoothstep(0.0, 0.6 * u_dpr, d));
      if (u_rim > 0.0001) {
        if (fresnel > 0.0001) {
          col = mix(col, hl, fresnel * u_rim * (0.18 + 0.34 * top + 0.12 * bottom));
        }
        if (rimF > 0.0001) {
          float defLine = smoothstep(-2.4 * u_dpr, -1.6 * u_dpr, d) * (1.0 - smoothstep(-1.2 * u_dpr, -0.8 * u_dpr, d));
          col *= 1.0 - defLine * 0.2 * smoothstep(0.45, 0.95, u_lum);
          col = mix(col, hl, pow(rimF, 1.3) * top * (1.0 - fresnel) * 0.34 * u_rim);
          col = mix(col, hl, pow(rimF, 1.6) * bottom * (1.0 - fresnel) * 0.14 * u_rim);
        }
        col = mix(col, hl, smoothstep(0.05, 1.0, p.y / hp.y) * (1.0 - fresnel) * 0.11 * u_rim);
        float slant = p.x + 0.9 * hp.x - 1.3 * p.y;
        float wide = 14.0 * u_dpr;
        float thin = 4.0 * u_dpr;
        float gap = slant - 26.0 * u_dpr;
        float diag = 0.07 * exp(-0.5 * slant * slant / (wide * wide)) + 0.05 * exp(-0.5 * gap * gap / (thin * thin));
        col = mix(col, hl, diag * step(d, 0.0) * (1.0 - fresnel) * u_rim);
      }

      float band = smoothstep(-5.0 * u_dpr, -0.5 * u_dpr, d) * (1.0 - smoothstep(-0.5 * u_dpr, 0.6 * u_dpr, d));
      if (u_hoverActive > 0.0001 && u_rim > 0.0001) {
        float centreSide = u_edgeDir > 0.0 ? top : smoothstep(0.0, 0.95, -n.y);
        float glint = u_hoverActive * exp(-dxc * dxc / (1.44 * sig * sig)) * band;
        vec3 glintCol = mix(vec3(1.0), u_ambient, 0.55 * u_ambientMix);
        col = mix(col, glintCol, glint * u_rim * (0.38 * centreSide + 0.10));
      }

      if (u_ambientMix > 0.0001) {
        vec2 musicUV = mix(vec2(along + drift, dot(puv, abs(u_inward))), puv, u_tintFill);
        float musicMix = u_ambientMix * (1.0 + 0.22 * u_wave.y);
        col = mix(col, u_amb[2], ambLayer(musicUV, 0.92, 0.34) * musicMix);
        col = mix(col, u_amb[1], ambLayer(musicUV, 0.52, 0.30) * musicMix);
        col = mix(col, u_amb[0], ambLayer(musicUV, 0.10, 0.40) * musicMix);
      }
      if (wet > 0.0001 && u_rim > 0.0001) {
        float catchLight = pow(max(0.0, dot(n, 0.94 * u_inward - 0.34 * abs(u_inward.yx))), 12.0);
        col = mix(col, mix(vec3(1.0), sweep, 0.25), wet * u_rim * (0.28 * fresnel + band * (0.22 + 0.5 * catchLight)));
      }
      // A single foreground spans the dock. Limit opposite-brightness patches
      // under it after tint and music, leaving the reflective bevel untouched.
      if (u_ink >= 0.0) {
        vec3 base = clamp(col, 0.0, 1.0);
        float peak = max(max(base.r, base.g), base.b);
        float low = min(min(base.r, base.g), base.b);
        vec3 safe = u_ink > 0.5
          ? 1.0 - (1.0 - base) * (0.32 / max(0.32, 1.0 - low))
          : base * (0.36 / max(0.36, peak));
        col = mix(safe, col, smoothstep(-6.0 * u_dpr, -2.0 * u_dpr, d));
      }
      if (u_pure > 0.0001) {
        col = mix(col, u_body, u_pure);
      }
    }
  }

  // Only compute drop shadow & outer music halo outside the opaque pill core.
  if (alpha >= 0.9999) {
    o = vec4(clamp(col, 0.0, 1.0), 1.0);
    return;
  }

  float ds;
  float dsw;
  if (abs(u_inward.y) > 0.5) {
    // Horizontal dock: p.x is unchanged for the vertical shadow offsets, so reuse g directly (0 extra LUT/droplet math).
    ds = sdRoundedBox(g.p + vec2(0.0, 2.0 * u_dpr) - g.c, g.hb, g.r);
    dsw = sdRoundedBox(g.p + vec2(0.0, 5.0 * u_dpr) - g.c, g.hb, g.r);
  } else {
    ds = sdPill(p + vec2(0.0, 2.0 * u_dpr), hp, r);
    dsw = sdPill(p + vec2(0.0, 5.0 * u_dpr), hp, r);
  }
  float contact = 0.13 * (1.0 - smoothstep(-1.0 * u_dpr, 5.0 * u_dpr, ds));
  float penumbra = 1.0 - smoothstep(-4.0 * u_dpr, 16.0 * u_dpr, dsw);
  float shadow = contact + 0.1 * penumbra * penumbra - contact * 0.1 * penumbra * penumbra;
  vec2 room = u_gap + vec2(dot(hp, abs(u_inward)) + dot(p, u_inward),
                           dot(hp - abs(p), abs(u_inward.yx))) / u_dpr;
  float fade = smoothstep(0.5, 9.0, min(room.x, room.y));
  shadow *= fade;
  float glow = u_ambientMix > 0.0001
    ? fade * (0.55 + 0.18 * u_wave.y) * u_ambientMix * (1.0 - smoothstep(-6.0 * u_dpr, 20.0 * u_dpr, outerD))
    : 0.0;
  vec3 halo = mix(u_ambient, sweep, 1.0 - u_tintFill);
  float outA = shadow + glow - shadow * glow;
  o = vec4(clamp(col, 0.0, 1.0) * alpha + (1.0 - alpha) * glow * halo, alpha + (1.0 - alpha) * outA);
}`;

interface Target {
  fb: WebGLFramebuffer;
  tex: WebGLTexture;
  w: number;
  h: number;
}

function compile(gl: WebGL2RenderingContext, type: number, src: string): WebGLShader {
  const shader = gl.createShader(type);
  if (!shader) throw new Error("createShader failed");
  gl.shaderSource(shader, src);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    throw new Error(gl.getShaderInfoLog(shader) ?? "shader compile failed");
  }
  return shader;
}

function program(gl: WebGL2RenderingContext, frag: string): WebGLProgram {
  const p = gl.createProgram();
  if (!p) throw new Error("createProgram failed");
  const vs = compile(gl, gl.VERTEX_SHADER, VERT);
  const fs = compile(gl, gl.FRAGMENT_SHADER, frag);
  gl.attachShader(p, vs);
  gl.attachShader(p, fs);
  gl.bindAttribLocation(p, 0, "a_pos");
  gl.linkProgram(p);
  gl.deleteShader(vs);
  gl.deleteShader(fs);
  if (!gl.getProgramParameter(p, gl.LINK_STATUS)) throw new Error(gl.getProgramInfoLog(p) ?? "link failed");
  return p;
}

function makeTexture(gl: WebGL2RenderingContext, w: number, h: number): WebGLTexture {
  const tex = gl.createTexture();
  if (!tex) throw new Error("createTexture failed");
  gl.bindTexture(gl.TEXTURE_2D, tex);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
  return tex;
}

function makeTarget(gl: WebGL2RenderingContext, w: number, h: number): Target {
  const tex = makeTexture(gl, w, h);
  const fb = gl.createFramebuffer();
  if (!fb) throw new Error("createFramebuffer failed");
  gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, tex, 0);
  gl.bindFramebuffer(gl.FRAMEBUFFER, null);
  return { fb, tex, w, h };
}

/** Compute bilinear-paired 1D Gaussian tap offsets & normalized weights for `sigma` (old stride-1.5 taps). */
function gaussianKernel(sigma: number): { taps: number; w0: number; off: Float32Array; w: Float32Array } {
  const sigmaPx = Math.max(0.5, sigma) * 1.5;
  const maxR = Math.min(MAX_GAUSS_PAIRS * 2, Math.max(2, Math.ceil(sigmaPx * 2.8)));
  const inv2s2 = -0.5 / (sigmaPx * sigmaPx);
  const off = new Float32Array(MAX_GAUSS_PAIRS);
  const w = new Float32Array(MAX_GAUSS_PAIRS);
  let taps = 0;
  let total = 1.0;
  for (let t1 = 1; t1 <= maxR && taps < MAX_GAUSS_PAIRS; t1 += 2) {
    const t2 = t1 + 1;
    const wa = Math.exp(inv2s2 * t1 * t1);
    const wb = t2 <= maxR ? Math.exp(inv2s2 * t2 * t2) : 0;
    const sum = wa + wb;
    if (sum < 1e-4) break;
    off[taps] = (t1 * wa + t2 * wb) / sum;
    w[taps] = sum;
    total += 2 * sum;
    taps++;
  }
  const w0 = 1.0 / total;
  for (let i = 0; i < taps; i++) w[i] /= total;
  return { taps, w0, off, w };
}

/** CPU fallback luminance on a top-down BGRA buffer when `X-Lum`/`X-Rel-Lum` headers are absent. */
function bgraLuminanceCpu(px: Uint8Array, w: number, h: number, inner: [number, number, number, number]): [number, number] {
  const x0 = Math.min(Math.max(0, inner[0]), Math.max(0, w - 1));
  const y0 = Math.min(Math.max(0, inner[1]), Math.max(0, h - 1));
  const x1 = Math.min(w, x0 + Math.max(1, inner[2]));
  const y1 = Math.min(h, y0 + Math.max(1, inner[3]));
  const sx = Math.max(1, Math.min(4, (x1 - x0) >> 4));
  const sy = Math.max(1, Math.min(4, (y1 - y0) >> 3));
  let sum = 0;
  let rel = 0;
  let count = 0;
  for (let y = y0; y < y1; y += sy) {
    const row = y * w;
    for (let x = x0; x < x1; x += sx) {
      const i = (row + x) * 4;
      const b = px[i];
      const g = px[i + 1];
      const r = px[i + 2];
      sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
      rel += 0.2126 * SRGB_LINEAR[r] + 0.7152 * SRGB_LINEAR[g] + 0.0722 * SRGB_LINEAR[b];
      count++;
    }
  }
  return count ? [sum / (count * 255), rel / count] : [0, 0];
}

class GlassRenderer {
  /** « Effet de bulle »: 0 keeps the capsule rigid under the cursor (no droplet, lens or glint). */
  bulge = 1;
  gap = 10;
  readonly waves = new MusicWaves();
  private heights: WebGLTexture;
  private heightsU8: Uint8Array;
  private solidTex: WebGLTexture;
  private solidMode = false;
  private gl: WebGL2RenderingContext;
  private down: WebGLProgram | null = null;
  private up: WebGLProgram | null = null;
  private gauss: WebGLProgram | null = null;
  private comp: WebGLProgram;
  private samplersBound = false;
  private vao: WebGLVertexArrayObject;
  private vbo: WebGLBuffer;
  private source: WebGLTexture | null = null;
  private srcW = 0;
  private srcH = 0;
  /** Pill rect inside the source frame, in source pixels (top-left origin). */
  private inner: [number, number, number, number] = [0, 0, 0, 0];
  /** What `pure` paints: the solid surface colour, 0..1 sRGB, exact (no vibrancy, veil or rim on top). */
  body: [number, number, number] = [0, 0, 0];
  /** `levels` downsample targets (`chain[0]` kept as `u_sharp`), plus 2 half-res ping-pong targets. */
  private chain: Target[] = [];
  private chainKey = "";
  private gaussSigma = -1;
  private uniformCache = new Map<WebGLProgram, Map<string, WebGLUniformLocation | null>>();
  /** Mean luminance (0..1) of the desktop behind the pill for the latest frame; −1 before any. */
  luminance = -1;
  /** WCAG 2.x relative luminance (linearised sRGB, 0..1) of the same area; −1 before any frame. */
  relLuminance = -1;

  constructor(private canvas: HTMLCanvasElement) {
    // Explicit depth:false / stencil:false drops the unused D24S8 buffer, and low-power avoids waking
    // a hybrid laptop's discrete GPU UMD heap (+40-80 MB GPU process PM) for a 2D dock bar.
    const gl = canvas.getContext("webgl2", {
      premultipliedAlpha: true,
      antialias: false,
      alpha: true,
      depth: false,
      stencil: false,
      powerPreference: "low-power",
      preserveDrawingBuffer: false,
    });
    if (!gl) throw new Error("WebGL2 unavailable");
    this.gl = gl;
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 1);
    this.heightsU8 = new Uint8Array(this.waves.lut.length);
    this.heights = makeTexture(gl, this.waves.lut.length, 1);
    // R8 UNSIGNED_BYTE (256 B, 0.09 px height precision with GL_LINEAR): 4x smaller than R16F FLOAT
    // and avoids per-frame CPU f32->f16 conversion inside ANGLE/D3D11.
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.R8, this.waves.lut.length, 1, 0, gl.RED, gl.UNSIGNED_BYTE, this.heightsU8);
    this.solidTex = makeTexture(gl, 1, 1);
    this.comp = program(gl, COMPOSITE);
    const vao = gl.createVertexArray();
    const vbo = gl.createBuffer();
    if (!vao || !vbo) throw new Error("buffer allocation failed");
    this.vao = vao;
    this.vbo = vbo;
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
    // Single oversized triangle covering clip space.
    gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
    gl.enableVertexAttribArray(0);
    gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);
  }

  private ensureBlurPrograms(): { down: WebGLProgram; up: WebGLProgram; gauss: WebGLProgram } {
    this.down ??= program(this.gl, KAWASE_DOWN);
    this.up ??= program(this.gl, KAWASE_UP);
    this.gauss ??= program(this.gl, GAUSS);
    return { down: this.down, up: this.up, gauss: this.gauss };
  }

  /** Drop transient source & intermediate blur textures when tucked away (reallocated lazily on next capture). */
  trimHidden(): void {
    const gl = this.gl;
    if (this.source) {
      gl.deleteTexture(this.source);
      this.source = null;
    }
    if (this.chain.length > 0 && this.blurred && this.blurred !== this.solidTex) {
      // Keep chain[0] (u_sharp) and halfA (this.blurred) intact for zero-flash reveal; delete scratch FBOs.
      const sharpTex = this.chain[0]?.tex;
      const keepBlur = this.blurred;
      const kept: Target[] = [];
      for (const t of this.chain) {
        if (t.tex === sharpTex || t.tex === keepBlur) {
          kept.push(t);
        } else {
          gl.deleteFramebuffer(t.fb);
          gl.deleteTexture(t.tex);
        }
      }
      this.chain = kept;
      this.chainKey = "";
    }
  }

  private loc(p: WebGLProgram, name: string): WebGLUniformLocation | null {
    let m = this.uniformCache.get(p);
    if (!m) {
      m = new Map();
      this.uniformCache.set(p, m);
    }
    if (!m.has(name)) m.set(name, this.gl.getUniformLocation(p, name));
    return m.get(name) ?? null;
  }

  private clearChain(): void {
    for (const t of this.chain) {
      this.gl.deleteFramebuffer(t.fb);
      this.gl.deleteTexture(t.tex);
    }
    this.chain = [];
    this.chainKey = "";
  }

  /** Zero-FBO flat colour mode for solid themes and extra docks without live capture. */
  setSolid(r: number, g: number, b: number): void {
    const gl = this.gl;
    this.body = [r, g, b];
    this.solidMode = true;
    this.inner = [0, 0, 1, 1];
    this.srcW = 1;
    this.srcH = 1;
    const rb = Math.round(r * 255);
    const gb = Math.round(g * 255);
    const bb = Math.round(b * 255);
    this.luminance = (0.2126 * rb + 0.7152 * gb + 0.0722 * bb) / 255;
    this.relLuminance = 0.2126 * SRGB_LINEAR[rb] + 0.7152 * SRGB_LINEAR[gb] + 0.0722 * SRGB_LINEAR[bb];
    gl.bindTexture(gl.TEXTURE_2D, this.solidTex);
    gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array([rb, gb, bb, 255]));
    if (this.chain.length > 0) this.clearChain();
    if (this.source) {
      gl.deleteTexture(this.source);
      this.source = null;
    }
    this.blurred = this.solidTex;
    this.frameSeq++;
    this.blurredSeq = this.frameSeq;
  }

  /** `pixels` is the capture's raw top-down BGRA buffer; pass 0 swizzles BGRA and flips Y on GPU (zero CPU copy). */
  upload(width: number, height: number, pixels: Uint8Array, inner: [number, number, number, number], lum?: number, relLum?: number): void {
    const gl = this.gl;
    this.solidMode = false;
    this.inner = inner;
    if (!this.source || width !== this.srcW || height !== this.srcH) {
      if (this.source) gl.deleteTexture(this.source);
      this.source = makeTexture(gl, width, height);
      this.srcW = width;
      this.srcH = height;
    }
    gl.bindTexture(gl.TEXTURE_2D, this.source);
    gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, width, height, gl.RGBA, gl.UNSIGNED_BYTE, pixels);
    if (lum !== undefined && relLum !== undefined && Number.isFinite(lum) && Number.isFinite(relLum)) {
      this.luminance = lum;
      this.relLuminance = relLum;
    } else {
      const [l, rl] = bgraLuminanceCpu(pixels, width, height, inner);
      this.luminance = l;
      this.relLuminance = rl;
    }
    this.frameSeq++;
  }

  private ensureChain(levels: number): void {
    const key = `${this.srcW}x${this.srcH}x${levels}`;
    if (key === this.chainKey) return;
    this.clearChain();
    const size = (level: number) => [Math.max(1, Math.round(this.srcW / 2 ** level)), Math.max(1, Math.round(this.srcH / 2 ** level))];
    // `chain[0..levels-1]` = downsample pyramid (`chain[0]` kept intact as `u_sharp`),
    // `chain[levels]` and `chain[levels+1]` = half-res ping-pong targets for final up + separable Gauss.
    const downs = Array.from({ length: levels }, (_, i) => size(i + 1));
    const half = size(1);
    this.chain = [...downs, half, half].map(([w, h]) => makeTarget(this.gl, w, h));
    this.chainKey = key;
  }

  private pass(prog: WebGLProgram, input: WebGLTexture, inW: number, inH: number, target: Target, offset: number, bgra = false): void {
    const gl = this.gl;
    gl.useProgram(prog);
    gl.bindFramebuffer(gl.FRAMEBUFFER, target.fb);
    gl.viewport(0, 0, target.w, target.h);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, input);
    gl.uniform1i(this.loc(prog, "u_tex"), 0);
    gl.uniform2f(this.loc(prog, "u_halfpixel"), 0.5 / inW, 0.5 / inH);
    gl.uniform1f(this.loc(prog, "u_offset"), offset);
    if (prog === this.down) gl.uniform1f(this.loc(prog, "u_bgra"), bgra ? 1 : 0);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
  }

  /** Last blurred half-res texture (reused by hover-only redraws). */
  private blurred: WebGLTexture | null = null;
  private blurredSeq = -1;
  private blurPreset?: FrostPreset;
  private frameSeq = 0;

  /** Whether the full-resolution source texture is currently resident on the GPU. */
  hasSource(): boolean {
    return this.solidMode || this.source !== null;
  }

  /** Blur when the frame / optics / size changed. False until a frame has been uploaded. */
  prepare(frost: FrostPreset): boolean {
    if (this.solidMode) return true;
    if (!this.source) {
      // After `trimHidden()` releases the raw source texture while auto-hidden, keep compositing the
      // preserved `u_sharp` (chain[0]) and `this.blurred` textures for a zero-flash reveal until a
      // fresh capture restores `this.source`.
      return Boolean(this.blurred && this.blurred !== this.solidTex && this.chain[0]?.tex);
    }
    const prev = this.blurPreset;
    if (!this.blurred || this.blurredSeq !== this.frameSeq || prev?.levels !== frost.levels || prev.offset !== frost.offset || prev.gauss !== frost.gauss) {
      this.blurred = this.blur(frost);
      this.blurredSeq = this.frameSeq;
      this.blurPreset = frost;
    }
    return true;
  }

  private blur(frost: FrostPreset): WebGLTexture {
    const gl = this.gl;
    const { down, up, gauss } = this.ensureBlurPrograms();
    const source = this.source as WebGLTexture;
    const levels = Math.max(2, Math.min(6, Math.round(frost.levels)));
    this.ensureChain(levels);
    gl.bindVertexArray(this.vao);
    gl.disable(gl.BLEND);

    // Down the pyramid (chain[0] stays preserved as `u_sharp`)…
    let input = source;
    let inW = this.srcW;
    let inH = this.srcH;
    for (let i = 0; i < levels; i++) {
      const target = this.chain[i];
      this.pass(down, input, inW, inH, target, frost.offset, i === 0);
      input = target.tex;
      inW = target.w;
      inH = target.h;
    }
    // …and back up to half resolution, reusing intermediate down targets and landing in `chain[levels]`.
    for (let level = levels - 2; level >= 1; level--) {
      const target = this.chain[level];
      this.pass(up, input, inW, inH, target, frost.offset);
      input = target.tex;
      inW = target.w;
      inH = target.h;
    }
    const halfA = this.chain[levels];
    const halfB = this.chain[levels + 1];
    this.pass(up, input, inW, inH, halfA, frost.offset);
    input = halfA.tex;
    inW = halfA.w;
    inH = halfA.h;

    // Separable bilinear-paired Gaussian smoothing (horizontal -> halfB, vertical -> halfA).
    const sigma = Math.max(0.5, frost.gauss);
    gl.useProgram(gauss);
    if (sigma !== this.gaussSigma) {
      this.gaussSigma = sigma;
      const k = gaussianKernel(sigma);
      gl.uniform1i(this.loc(gauss, "u_taps"), k.taps);
      gl.uniform1f(this.loc(gauss, "u_w0"), k.w0);
      gl.uniform1fv(this.loc(gauss, "u_off[0]"), k.off);
      gl.uniform1fv(this.loc(gauss, "u_w[0]"), k.w);
    }
    gl.uniform1i(this.loc(gauss, "u_tex"), 0);
    for (const [target, horizontal] of [[halfB, true], [halfA, false]] as const) {
      gl.bindFramebuffer(gl.FRAMEBUFFER, target.fb);
      gl.viewport(0, 0, target.w, target.h);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, input);
      gl.uniform2f(this.loc(gauss, "u_dir"), horizontal ? 1 / inW : 0, horizontal ? 0 : 1 / inH);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      input = target.tex;
      inW = target.w;
      inH = target.h;
    }

    return input;
  }

  /** Composite pass only (hover animation, optics, radius, luminance / ambient easing). */
  composite(ink: number, radiusCss: number, frost: FrostPreset, lum: number, ambient: number[], ambientMix: number, tintFill: number, edge: DockPosition, time: number): boolean {
    const gl = this.gl;
    const input = this.blurred;
    const sharp = this.solidMode ? this.solidTex : this.chain[0]?.tex;
    const w = this.canvas.width;
    const h = this.canvas.height;
    if (!input || !sharp || w === 0 || h === 0) return false;
    const dpr = window.devicePixelRatio || 1;
    const hover = getGlassHover();
    const u = (name: string) => this.loc(this.comp, name);
    gl.bindVertexArray(this.vao);
    gl.disable(gl.BLEND);
    gl.useProgram(this.comp);
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    gl.viewport(0, 0, w, h);
    gl.clearColor(0, 0, 0, 0);
    gl.clear(gl.COLOR_BUFFER_BIT);
    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, input);
    gl.activeTexture(gl.TEXTURE1);
    gl.bindTexture(gl.TEXTURE_2D, sharp);
    if (!this.samplersBound) {
      gl.uniform1i(u("u_blur"), 0);
      gl.uniform1i(u("u_sharp"), 1);
      gl.uniform1i(u("u_heights"), 2);
      this.samplersBound = true;
    }
    gl.uniform2f(u("u_size"), w, h);
    const pad = glassPads[edge];
    gl.uniform4f(u("u_pad"), pad.left * dpr, pad.bottom * dpr, pad.right * dpr, pad.top * dpr);
    gl.uniform1f(u("u_radius"), radiusCss * dpr);
    gl.uniform1f(u("u_dpr"), dpr);
    gl.uniform4f(u("u_tint"), frost.tintRgb[0], frost.tintRgb[1], frost.tintRgb[2], frost.tint);
    gl.uniform1f(u("u_refract"), frost.refraction * dpr);
    gl.uniform1f(u("u_clarity"), frost.clarity);
    gl.uniform1f(u("u_rim"), frost.rim);
    gl.uniform1f(u("u_pure"), frost.pure ?? 0);
    gl.uniform1f(u("u_solid"), this.solidMode ? 1 : 0);
    gl.uniform3f(u("u_body"), ...this.body);
    gl.uniform1f(u("u_vibrancy"), frost.vibrancy);
    gl.uniform1f(u("u_ink"), this.solidMode ? -1 : ink);
    gl.uniform1f(u("u_lum"), Math.max(0, lum));
    gl.uniform1f(u("u_hoverActive"), hover.active * this.bulge);
    gl.uniform1f(u("u_hoverX"), (hover.x + pad.left) * dpr);
    gl.uniform1f(u("u_hoverY"), hover.y);
    gl.uniform1f(u("u_hoverVel"), hover.vel);
    gl.uniform1f(u("u_hoverRadius"), hover.radius * dpr);
    gl.uniform1f(u("u_edgeDir"), edge === "top" ? -1 : 1);
    gl.uniform2f(u("u_inward"), edge === "left" ? 1 : edge === "right" ? -1 : 0, edge === "bottom" ? 1 : edge === "top" ? -1 : 0);
    const vertical = edge === "left" || edge === "right";
    const room = vertical ? window.innerHeight - h / dpr : window.innerWidth - w / dpr;
    gl.uniform2f(u("u_gap"), this.gap, PAD + room / 2);
    gl.uniform2f(u("u_wave"), time, this.waves.strength);
    gl.activeTexture(gl.TEXTURE2);
    gl.bindTexture(gl.TEXTURE_2D, this.heights);
    if (this.waves.strength > 0) {
      const lut = this.waves.updateLut();
      const u8 = this.heightsU8;
      let dirty = false;
      for (let i = 0; i < u8.length; i++) {
        const b = Math.max(0, Math.min(255, Math.round(lut[i] * 255)));
        if (u8[i] !== b) {
          u8[i] = b;
          dirty = true;
        }
      }
      if (dirty) {
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 0, u8.length, 1, gl.RED, gl.UNSIGNED_BYTE, u8);
      }
    }
    gl.uniform3fv(u("u_amb[0]"), ambient);
    gl.uniform1f(u("u_ambientMix"), ambientMix);
    gl.uniform1f(u("u_tintFill"), tintFill);
    // The texture is uploaded flipped (v = 0 is the bottom row), so the pill's bottom edge maps to
    // `srcH - (y + h)`.
    const [ix, iy, iw, ih] = this.inner;
    gl.uniform4f(u("u_inner"), ix / this.srcW, (this.srcH - iy - ih) / this.srcH, iw / this.srcW, ih / this.srcH);
    gl.drawArrays(gl.TRIANGLES, 0, 3);
    gl.activeTexture(gl.TEXTURE0);
    return true;
  }

  /** Free GPU resources but keep the context: the canvas may be re-used by a remount
   *  (StrictMode / theme toggles), and a lost context cannot compile shaders again. */
  dispose(): void {
    const gl = this.gl;
    this.clearChain();
    gl.deleteTexture(this.heights);
    gl.deleteTexture(this.solidTex);
    if (this.source) gl.deleteTexture(this.source);
    this.source = null;
    this.blurred = null;
    if (this.down) gl.deleteProgram(this.down);
    if (this.up) gl.deleteProgram(this.up);
    if (this.gauss) gl.deleteProgram(this.gauss);
    this.down = this.up = this.gauss = null;
    gl.deleteProgram(this.comp);
    gl.deleteBuffer(this.vbo);
    gl.deleteVertexArray(this.vao);
  }
}

const CAPTURE_URL = convertFileSrc("capture", "glass");
/** Extra docks (`dock-1`…) read their own screen's capture. */
const CAPTURE_DOCK = isExtraDock ? `&dock=${encodeURIComponent(getCurrentWindow().label)}` : "";

/** `X-Inner: x,y,w,h`, the pill inside the frame; the whole frame when absent or malformed. */
function parseInner(header: string | null, width: number, height: number): [number, number, number, number] {
  const parts = (header ?? "").split(",").map(Number);
  const [x, y, w, h] = parts;
  const valid = parts.length === 4 && parts.every((n) => Number.isFinite(n) && n >= 0) && w > 0 && h > 0 && x + w <= width && y + h <= height;
  return valid ? [x, y, w, h] : [0, 0, width, height];
}

/** Time constants of the adaptive-luminance / foreground-ink and ambient-colour easing (the CSS bar glow takes 600 ms). */
const LUM_TAU = 0.35;
const AMBIENT_TAU = 0.2;

/** sRGB byte -> linear channel, WCAG 2.x (webaim.org/resources/contrastchecker). */
const SRGB_LINEAR = Float32Array.from({ length: 256 }, (_, v) => {
  const c = v / 255;
  return c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
});

/** WCAG 2.x contrast ratio between two relative luminances. */
function contrastRatio(a: number, b: number): number {
  return (Math.max(a, b) + 0.05) / (Math.min(a, b) + 0.05);
}

/** Dark ink of the Frost White theme (#111113), the foreground the dock switches to over bright desktops. */
const INK_L = 0.0056;

/** Whether the foreground should be dark ink (1) or stay white (0) over a backdrop of luminance `bg`.
 *  Ink wins once it
 *  out-contrasts white (crossover L ≈ 0.19); ±0.02 of hysteresis keeps a backdrop near it from flickering. */
function inkTarget(bg: number, current: number, mean = 1): number {
  // Blur averages encoded channels. A few white patches can inflate the raw linear mean.
  bg = Math.min(bg, SRGB_LINEAR[Math.round(255 * Math.max(0, Math.min(1, mean)))]);
  const margin = current >= 0.5 ? 0.02 : -0.02;
  return contrastRatio(INK_L, bg + margin) > contrastRatio(1, bg + margin) ? 1 : 0;
}
console.assert(
  inkTarget(0.3, 1, 0.3) === 0 && inkTarget(1, 0) === 1 && inkTarget(0.05, 1) === 0 && inkTarget(0.2, 0) === 0 && inkTarget(0.2, 1) === 1 && contrastRatio(1, 0) === 21,
  "inkTarget",
);

function smoothstep(a: number, b: number, x: number): number {
  const t = Math.min(1, Math.max(0, (x - a) / (b - a)));
  return t * t * (3 - 2 * t);
}

let probe: CanvasRenderingContext2D | null = null;
/** Any CSS colour (the ambient palette is oklch) -> sRGB 0..1, rasterised by a 1×1 canvas. */
function cssRgb(css: string): [number, number, number] {
  if (!probe) {
    const c = document.createElement("canvas");
    c.width = 1;
    c.height = 1;
    probe = c.getContext("2d", { willReadFrequently: true });
  }
  if (!probe) return [1, 1, 1];
  probe.clearRect(0, 0, 1, 1);
  probe.fillStyle = "#fff";
  probe.fillStyle = css;
  probe.fillRect(0, 0, 1, 1);
  const [r, g, b] = probe.getImageData(0, 0, 1, 1).data;
  return [r / 255, g / 255, b / 255];
}

/**
 * Renders behind the dock pill. `onActiveChange(true)` once the first desktop frame has been
 * drawn; until then (or if capture is unavailable) the dock shows its CSS fallback surface.
 * The eased luminance is mirrored on the pill as `--lb-glass-lum` / `data-glass-bright` so the
 * foreground can add contrast shadows over bright desktops. `ambient` is the dock's live palette
 * (Ambiance Musique, up to 3 colours), or empty for neutral white highlights. `tintFill` (0..1) also
 * fills the whole body with that palette: 1 for a chosen glass tint, 0 for the softer music glow.
 */
export function LiquidGlassCanvas(props: {
  radius: number;
  frost: FrostPreset;
  ambient: string[];
  tintFill?: number;
  /** « Effet de bulle » (default on). */
  bulge?: boolean;
  waves: boolean;
  hidden: boolean;
  edgeGap: number;
  edge: DockPosition;
  /** Solid themes (Pure OLED, Frost White, Obsidian): a flat colour replaces the desktop capture. */
  solid?: string;
  /** A missing first desktop snapshot must not disable music indefinitely. */
  fallback: boolean;
  onActiveChange: (active: boolean) => void;
}) {
  const { radius, frost, ambient, onActiveChange, solid } = props;
  const bulgeRef = useRef(props.bulge ?? true);
  bulgeRef.current = props.bulge ?? true;
  const edgeRef = useRef(props.edge);
  edgeRef.current = props.edge;
  const hidden = useRef(props.hidden);
  hidden.current = props.hidden;
  const wavesRef = useRef(props.waves);
  wavesRef.current = props.waves;
  const gapRef = useRef(props.edgeGap);
  gapRef.current = props.edgeGap;
  const solidRef = useRef(solid);
  solidRef.current = solid;
  const rendererRef = useRef<GlassRenderer | null>(null);
  const tintFill = props.tintFill ?? 0;
  const ambientRef = useRef<number[] | null>(null);
  const tintRef = useRef(tintFill);
  tintRef.current = tintFill;
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const radiusRef = useRef(radius);
  radiusRef.current = radius;
  const frostRef = useRef(frost);
  frostRef.current = frost;
  const activeCb = useRef(onActiveChange);
  activeCb.current = onActiveChange;
  const redraw = useRef<((paced?: boolean) => void) | null>(null);
  const kickPull = useRef<((force?: boolean) => void) | null>(null);
  // Bumped when the browser gives back a lost WebGL context: the renderer is rebuilt from scratch.
  const [generation, setGeneration] = useState(0);

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    let renderer: GlassRenderer;
    try {
      renderer = new GlassRenderer(canvas);
    } catch (err) {
      console.warn("[lucent] liquid glass disabled:", err);
      activeCb.current(false);
      return;
    }
    rendererRef.current = renderer;
    canvas.style.opacity = "0";

    let disposed = false;
    // GPU process reset (driver update or reset, DWM restart): every GL object is gone until the
    // context comes back, so nothing is drawn or uploaded meanwhile and the CSS fallback shows.
    let lost = false;
    let inflight = false;
    let wanted = 0;
    let fetched = -1;
    let hasFrame = false;
    let raf = 0;
    let paceTimer = 0;
    let paced60 = false;
    let nextFrame = 0;
    let lum = -1;
    let easedAt = 0;
    let lumCss = "";
    let ink = -1;
    let inkAttr = "";
    const amb = [1, 1, 1, 1, 1, 1, 1, 1, 1];
    let ambMix = 0;
    let tintMix = 0;

    const host = canvas.parentElement;
    const mirrorLuminance = () => {
      // Discrete light/dark foreground switch transitioned by CSS (avoids 165 Hz JS style recalc + SVG filter storms).
      const nextInk = ink >= 0.5 ? "dark" : "light";
      if (host && nextInk !== inkAttr) {
        inkAttr = nextInk;
        host.dataset.glassInk = nextInk;
      }
      const css = lum.toFixed(2);
      if (!host || css === lumCss) return;
      lumCss = css;
      host.style.setProperty("--lb-glass-lum", css);
      host.dataset.glassMid = lum > 0.25 ? "true" : "false";
      host.dataset.glassBright = lum > 0.62 ? "true" : "false";
    };

    const draw = (now: number) => {
      raf = 0;
      if (disposed || lost || hidden.current) return;
      // Cap music-wave / ambient easing to 30 Hz (matches the 30 Hz WASAPI FFT input; cuts
      // Renderer->GPU Mojo IPC and ANGLE GPU work in half while keeping smooth organic ripples).
      // Active cursor hover keeps crisp 60 Hz pacing.
      const hoverMoving = bulgeRef.current && getGlassHover().active > 0.001;
      const frameInterval = hoverMoving ? 1000 / 60 : 1000 / 30;
      if (paced60 && now + 0.5 < nextFrame) {
        const delay = Math.max(1, Math.floor(nextFrame - now - 2));
        if (!paceTimer) {
          paceTimer = window.setTimeout(() => {
            paceTimer = 0;
            scheduleDraw(true);
          }, delay);
        }
        return;
      }
      nextFrame = (paced60 && now - nextFrame < frameInterval ? nextFrame : now) + frameInterval;
      // More diffusion over bright backdrops (from the eased luminance), in 0.1 steps so the cached
      // blur pyramid is rebuilt at most ~10 times while the luminance eases.
      const frost = brightDiffusion(frostRef.current, lum < 0 ? 0 : Math.round(10 * smoothstep(0.4, 0.8, lum)) / 10);
      renderer.bulge = bulgeRef.current ? 1 : 0;
      let ok = renderer.prepare(frost);
      if (ok) {
        const dt = easedAt ? Math.max(0, Math.min(0.1, (now - easedAt) / 1000)) : 1 / 60;
        easedAt = now;
        const target = renderer.luminance;
        const k = 1 - Math.exp(-dt / LUM_TAU);
        lum = lum < 0 ? target : lum + (target - lum) * k;
        ink = inkTarget(renderer.relLuminance, ink, target);
        // Ambient colour: glides between tracks; appears / fades out through the mix.
        const goal = ambientRef.current;
        const a = 1 - Math.exp(-dt / AMBIENT_TAU);
        if (goal) for (let i = 0; i < 9; i++) amb[i] += (goal[i] - amb[i]) * (ambMix < 0.01 ? 1 : a);
        ambMix += ((goal ? 1 : 0) - ambMix) * a;
        const tintGoal = goal ? tintRef.current : 0;
        tintMix += (tintGoal - tintMix) * a;
        renderer.gap = gapRef.current;
        const moving = renderer.waves.step(now, dt, wavesRef.current);
        ok = renderer.composite(ink, radiusRef.current, frost, lum, amb, ambMix, tintMix, edgeRef.current, now / 1000);
        mirrorLuminance();
        // Keep easing (composite-only frames, 60 Hz capped; CSS handles ink transition).
        const easing =
          Math.abs(target - lum) > 0.005 ||
          Math.abs((goal ? 1 : 0) - ambMix) > 0.005 ||
          Math.abs(tintGoal - tintMix) > 0.005 ||
          (goal !== null && goal.some((v, i) => Math.abs(v - amb[i]) > 0.005));
        if (easing || moving) scheduleDraw(true);
        else easedAt = 0;
      }
      if (ok !== hasFrame) {
        hasFrame = ok;
        // Fades in over the CSS fallback (the pill's background eases out at the same pace) instead of popping.
        canvas.style.opacity = ok ? "1" : "0";
        activeCb.current(ok);
      }
    };
    const scheduleDraw = (paced = false) => {
      if (disposed || lost || hidden.current) return;
      if (paced) {
        if (raf || paceTimer) return;
        const remain = nextFrame - performance.now();
        if (remain > 2) {
          paceTimer = window.setTimeout(() => {
            paceTimer = 0;
            if (!disposed && !lost && !hidden.current && !raf) {
              paced60 = true;
              raf = requestAnimationFrame(draw);
            }
          }, Math.floor(remain - 1));
          return;
        }
        paced60 = true;
        raf = requestAnimationFrame(draw);
        return;
      }
      if (paceTimer) {
        window.clearTimeout(paceTimer);
        paceTimer = 0;
      }
      paced60 = false;
      if (!raf) raf = requestAnimationFrame(draw);
    };
    redraw.current = scheduleDraw;

    const pull = async (force = false) => {
      if (inflight || disposed || hidden.current || (!force && wanted === fetched)) return;
      inflight = true;
      const seq = force ? Math.max(wanted, fetched) : wanted;
      try {
        const resp = await fetch(`${CAPTURE_URL}?t=${seq}${CAPTURE_DOCK}${force ? "&r=1" : ""}`, { cache: "no-store" });
        if (resp.status === 200) {
          const w = Number(resp.headers.get("X-Width"));
          const h = Number(resp.headers.get("X-Height"));
          const lumHdr = resp.headers.get("X-Lum");
          const relHdr = resp.headers.get("X-Rel-Lum");
          const lumVal = lumHdr !== null ? Number(lumHdr) : undefined;
          const relVal = relHdr !== null ? Number(relHdr) : undefined;
          const buf = new Uint8Array(await resp.arrayBuffer());
          if (w > 0 && h > 0 && buf.length === w * h * 4 && !disposed && !lost) {
            renderer.upload(w, h, buf, parseInner(resp.headers.get("X-Inner"), w, h), lumVal, relVal);
            scheduleDraw();
          }
        }
        fetched = seq;
      } catch (err) {
        fetched = seq; // Wait for the next frame instead of spinning on a failed request.
        console.warn("[lucent] glass frame fetch failed", err);
      } finally {
        inflight = false;
        if (wanted !== fetched && !hidden.current) void pull();
      }
    };
    kickPull.current = (force = false) => void pull(force);

    // Device-pixel layout size: unlike getBoundingClientRect it ignores the pill's slide-away scale (0.94), which
    // left the buffer under-resolved after a reveal, and it also fires when the dock moves to a screen of another scale.
    const resize = (entries: ResizeObserverEntry[]) => {
      const box = entries[entries.length - 1]?.devicePixelContentBoxSize?.[0];
      if (!box) return;
      const w = Math.max(1, Math.round(box.inlineSize));
      const h = Math.max(1, Math.round(box.blockSize));
      if (canvas.width !== w || canvas.height !== h) {
        canvas.width = w;
        canvas.height = h;
        // Resizing clears the buffer: repaint before this frame is shown (an rAF draw left the bar transparent for one).
        if (raf) cancelAnimationFrame(raf);
        if (paceTimer) {
          window.clearTimeout(paceTimer);
          paceTimer = 0;
        }
        paced60 = false;
        draw(performance.now());
      }
    };
    const ro = new ResizeObserver(resize);
    ro.observe(canvas, { box: "device-pixel-content-box" });

    // Cursor droplet: composite-only redraws, paced to 60 Hz (avoids 165 Hz GPU churn) and skipped when bulge is off.
    let hoverWasActive = false;
    const offHover = onGlassHover(() => {
      if (!hasFrame || !bulgeRef.current) return;
      const active = getGlassHover().active > 0.001;
      if (!active && !hoverWasActive) return;
      hoverWasActive = active;
      scheduleDraw(true);
    });

    // preventDefault keeps the context restorable; once it is back the effect runs again.
    const onLost = (e: Event) => {
      e.preventDefault();
      lost = true;
      if (raf) cancelAnimationFrame(raf);
      if (paceTimer) window.clearTimeout(paceTimer);
      raf = 0;
      paceTimer = 0;
      if (hasFrame) {
        hasFrame = false;
        activeCb.current(false);
      }
      console.warn("[lucent] liquid glass lost its WebGL context");
    };
    const onRestored = () => setGeneration((g) => g + 1);
    canvas.addEventListener("webglcontextlost", onLost);
    canvas.addEventListener("webglcontextrestored", onRestored);

    // Solid themes never read the desktop: their flat source is uploaded by the effect below.
    const off = solidRef.current
      ? () => undefined
      : subscribe("glass:frame", (seq) => {
          wanted = seq;
          if (!hidden.current) void pull();
        });
    // Pick up a frame captured before this component mounted.
    if (!solidRef.current) {
      wanted = Number.MAX_SAFE_INTEGER;
      if (!hidden.current) void pull();
    }

    return () => {
      disposed = true;
      redraw.current = null;
      kickPull.current = null;
      rendererRef.current = null;
      off();
      offHover();
      ro.disconnect();
      canvas.removeEventListener("webglcontextlost", onLost);
      canvas.removeEventListener("webglcontextrestored", onRestored);
      if (raf) cancelAnimationFrame(raf);
      if (paceTimer) window.clearTimeout(paceTimer);
      // A lost context's objects are already gone (deleting them on the restored one only warns).
      if (!lost) renderer.dispose();
      host?.style.removeProperty("--lb-glass-lum");
      if (host) {
        delete host.dataset.glassMid;
        delete host.dataset.glassBright;
        delete host.dataset.glassInk;
      }
      activeCb.current(false);
    };
  }, [generation]);

  // Solid source: zero-FBO 1x1 colour texture (skips Kawase pyramid + Gaussian blur on solid themes and extra docks).
  useEffect(() => {
    const renderer = rendererRef.current;
    if (!renderer) return;
    // Keep listening for capture frames. The first real upload replaces this provisional surface.
    if (!solid && (!props.fallback || renderer.luminance >= 0)) return;
    const [r, g, b] = cssRgb(solid ?? "#16161a");
    renderer.setSolid(r, g, b);
    redraw.current?.();
  }, [solid, generation, props.fallback]);

  // Resume fetching any desktop frame that arrived while auto-hidden; while tucked >1.5 s,
  // drop transient source & scratch blur FBO textures to shrink WebView2 GPU process VRAM/RAM.
  // On reveal over a completely static desktop, force one fetch if `source` was trimmed so frost changes stay live.
  useEffect(() => {
    if (!props.hidden) {
      if (!solid) kickPull.current?.(!rendererRef.current?.hasSource());
      return;
    }
    const timer = window.setTimeout(() => rendererRef.current?.trimHidden(), 1500);
    return () => window.clearTimeout(timer);
  }, [props.hidden, solid]);

  useEffect(() => {
    if (!props.waves) return;
    return subscribe("media:spectrum", (bands) => {
      const renderer = rendererRef.current;
      const canvas = canvasRef.current;
      if (!renderer || !canvas) return;
      const vertical = edgeRef.current === "left" || edgeRef.current === "right";
      const span = (vertical ? canvas.height : canvas.width) / window.devicePixelRatio - 2 * PAD;
      if (renderer.waves.receive(bands, performance.now(), span)) redraw.current?.(true);
    });
  }, [props.waves]);

  // Slider / theme / radius / ambient / bulge changes re-composite the frame already on the GPU.
  useEffect(() => {
    ambientRef.current = ambient.length ? [0, 1, 2].flatMap((i) => cssRgb(ambient[i] ?? ambient[0])) : null;
    if (!solid && !props.hidden && rendererRef.current && !rendererRef.current.hasSource()) {
      kickPull.current?.(true);
    }
    redraw.current?.();
  }, [frost, radius, ambient.join("|"), tintFill, props.bulge, props.waves, props.hidden, props.edge, props.edgeGap, solid]);

  // The canvas covers the pill's border box (the pill border is transparent while glass is live)
  const pad = glassPads[props.edge];
  return (
    <canvas
      ref={canvasRef}
      className="pointer-events-none absolute"
      style={{ left: -1 - pad.left, top: -1 - pad.top, width: `calc(100% + ${2 + pad.left + pad.right}px)`, height: `calc(100% + ${2 + pad.top + pad.bottom}px)`, transition: "opacity 220ms ease" }}
      aria-hidden
    />
  );
}
