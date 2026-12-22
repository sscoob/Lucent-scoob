// Ambiance Musique colors for the dock: the playing track's cover sampled on an offscreen canvas.
// Missing, unreadable or neutral art gets a fallback while playing, never a blank dock.

import { useEffect, useState } from "react";
import { useHub } from "../engine/DataHub";
import { dominantColors, musicPalette } from "./ambient";

const FALLBACK = musicPalette([]);
const SAMPLE = 32;
const PAUSE_GRACE_MS = 30_000;
/** Last cover -> colors, so the same track never re-samples. */
let cached: { src: string; colors: string[] } | null = null;

function sample(src: string): Promise<string[]> {
  if (cached?.src === src) return Promise.resolve(cached.colors);
  return new Promise((resolve) => {
    const img = new Image();
    if (/^https?:/i.test(src)) img.crossOrigin = "anonymous";
    img.onload = () => {
      try {
        const canvas = document.createElement("canvas");
        canvas.width = SAMPLE;
        canvas.height = SAMPLE;
        const ctx = canvas.getContext("2d", { willReadFrequently: true });
        if (!ctx) return resolve(FALLBACK);
        ctx.drawImage(img, 0, 0, SAMPLE, SAMPLE);
        const colors = musicPalette(dominantColors(ctx.getImageData(0, 0, SAMPLE, SAMPLE).data));
        cached = { src, colors };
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
  const status = useHub((s) => s.media.status);
  const available = useHub((s) => s.media.available);
  const title = useHub((s) => s.media.title);
  const thumbnail = useHub((s) => s.media.thumbnail);
  const [sampled, setSampled] = useState<typeof cached>(null);
  const [pausedLong, setPausedLong] = useState(false);
  const playing = status === "Playing";
  const paused = status === "Paused";
  const cover = enabled && available && (playing || paused) ? thumbnail : null;

  useEffect(() => {
    setPausedLong(false);
    if (!paused) return;
    const timer = window.setTimeout(() => setPausedLong(true), PAUSE_GRACE_MS);
    return () => window.clearTimeout(timer);
  }, [paused, title]);

  useEffect(() => {
    if (!cover) {
      setSampled(null);
      return;
    }
    let alive = true;
    void sample(cover).then((colors) => alive && setSampled({ src: cover, colors }));
    return () => {
      alive = false;
    };
  }, [cover]);

  if (!enabled || !available || (!playing && (!paused || pausedLong))) return [];
  if (cover && sampled?.src === cover) return sampled.colors;
  return playing ? FALLBACK : [];
}
