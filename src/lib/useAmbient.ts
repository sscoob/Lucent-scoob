// Ambiance Musique colors for the dock: the playing track's cover sampled on an offscreen canvas.
// Missing, unreadable or neutral art gets a fallback while playing, never a blank dock.

import { useEffect, useState } from "react";
import { useHub } from "../engine/DataHub";
import { dominantColors, musicPalette } from "./ambient";

const EMPTY_COLORS: string[] = [];
const FALLBACK = musicPalette([]);
const SAMPLE = 32;
const PAUSE_GRACE_MS = 30_000;
/** Lightweight fingerprint so we never pin a 300 KB base64 cover string in module memory. */
export function coverKey(src: string): string {
  return `${src.length}:${src.slice(0, 64)}:${src.slice(-32)}`;
}
let cached: { key: string; colors: string[] } | null = null;
let sampleCtx: CanvasRenderingContext2D | null = null;

function sample(src: string): Promise<string[]> {
  const key = coverKey(src);
  if (cached?.key === key) return Promise.resolve(cached.colors);
  return new Promise((resolve) => {
    const img = new Image();
    if (/^https?:/i.test(src)) img.crossOrigin = "anonymous";
    img.onload = () => {
      try {
        if (!sampleCtx) {
          const canvas = document.createElement("canvas");
          canvas.width = SAMPLE;
          canvas.height = SAMPLE;
          sampleCtx = canvas.getContext("2d", { willReadFrequently: true });
        }
        if (!sampleCtx) return resolve(FALLBACK);
        sampleCtx.clearRect(0, 0, SAMPLE, SAMPLE);
        sampleCtx.drawImage(img, 0, 0, SAMPLE, SAMPLE);
        const colors = musicPalette(dominantColors(sampleCtx.getImageData(0, 0, SAMPLE, SAMPLE).data));
        cached = { key, colors };
        resolve(colors);
      } catch {
        resolve(FALLBACK); // A tainted canvas throws on readback.
      }
    };
    img.onerror = () => resolve(FALLBACK);
    img.src = src;
  });
}

export function useAmbientColors(enabled: boolean): string[] {
  const hidden = useHub((s) => s.fullscreen);
  const status = useHub((s) => (enabled ? s.media.status : ""));
  const available = useHub((s) => (enabled ? s.media.available : false));
  const title = useHub((s) => (enabled ? s.media.title : ""));
  const thumbnail = useHub((s) => (enabled ? s.media.thumbnail : null));
  const [sampled, setSampled] = useState<typeof cached>(null);
  const [pausedLong, setPausedLong] = useState(false);
  const playing = status === "Playing";
  const paused = status === "Paused";
  const cover = enabled && available && (playing || paused) ? thumbnail : null;
  const key = cover ? coverKey(cover) : null;

  useEffect(() => {
    setPausedLong(false);
    if (!paused) return;
    const timer = window.setTimeout(() => setPausedLong(true), PAUSE_GRACE_MS);
    return () => window.clearTimeout(timer);
  }, [paused, title]);

  useEffect(() => {
    if (!cover || !key) {
      setSampled(null);
      return;
    }
    if (hidden) return;
    let alive = true;
    void sample(cover).then((colors) => alive && setSampled({ key, colors }));
    return () => {
      alive = false;
    };
  }, [cover, key, hidden]);

  if (!enabled || !available || (!playing && (!paused || pausedLong))) return EMPTY_COLORS;
  if (key && sampled?.key === key) return sampled.colors;
  // Hold the previous track's palette while the incoming cover decodes (~5–20 ms) instead of flashing fallback.
  if (key && sampled?.colors.length) return sampled.colors;
  return playing ? FALLBACK : EMPTY_COLORS;
}
