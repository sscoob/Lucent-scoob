// Pure helpers for the dock's app icons (self-check: node scripts/check-dock-apps.mjs).

/** Wheel step choices over an app icon (Settings › Widgets). */
export const APP_VOLUME_STEPS = [1, 2, 5] as const;
export type AppVolumeStep = (typeof APP_VOLUME_STEPS)[number];

/** Executable key shared by window lists, audio sessions and SMTC ids: "C:\x\Spotify.exe" -> "spotify". */
export function exeKey(name: string): string {
  const base = (name.split("!").pop() ?? name).split(/[\\/]/).pop() ?? "";
  return base.toLowerCase().split("._crx_")[0].replace(/\.exe$/, "");
}

/** One wheel notch: up = louder. An unknown step falls back to 5; the result stays in 0..100. */
export function stepVolume(current: number, deltaY: number, step: number): number {
  if (deltaY === 0) return current;
  const size = (APP_VOLUME_STEPS as readonly number[]).includes(step) ? step : 5;
  return Math.min(100, Math.max(0, Math.round(current) + (deltaY < 0 ? size : -size)));
}

/** `order` first (saved ids), then every other app in the backend's order; `max` > 0 keeps the first `max`. */
export function orderApps<T extends { id: string }>(apps: T[], order: readonly string[], max = 0): T[] {
  const rank = (a: T, i: number) => {
    const at = order.indexOf(a.id);
    return at >= 0 ? at : order.length + i;
  };
  const sorted = apps.map((a, i) => ({ a, r: rank(a, i) })).sort((x, y) => x.r - y.r).map((x) => x.a);
  return max > 0 ? sorted.slice(0, max) : sorted;
}

/** The ids after moving `from` to `to` (indices in `ids`). */
export function moveId(ids: readonly string[], from: number, to: number): string[] {
  const next = [...ids];
  const [moved] = next.splice(from, 1);
  if (moved !== undefined) next.splice(Math.max(0, Math.min(to, next.length)), 0, moved);
  return next;
}

/** The browser rounds scroll offsets to physical pixels. Always snap once a frame stops moving. */
export function scrollDestination(base: number, delta: number, max: number, rtl: boolean): number {
  const next = Math.max(0, Math.min(max, Math.abs(base) + delta));
  return rtl && next ? -next : next;
}

/** Position within the always-LTR media track, including drags beyond its edges. */
export function seekTarget(x: number, left: number, width: number, duration: number): number {
  return width > 0 ? Math.round(Math.max(0, Math.min(1, (x - left) / width)) * duration) : 0;
}
