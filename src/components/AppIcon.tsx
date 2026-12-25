// App icons by key (exe / shortcut path, or hwnd:<n>) from the backend's bounded icon LRU.

import { AppWindow } from "lucide-react";
import { useEffect, useState } from "react";
import { ipc } from "../lib/ipc";

/** Successful icons only; misses are retried (the backend may be busy or the file still loading). */
const iconCache = new Map<string, string>();
const inflight = new Map<string, Promise<string | null>>();
/** Mirrors the backend LRU bound so a long session cannot accumulate icon data URLs. */
const ICON_CACHE_LIMIT = 64;

function rememberIcon(key: string, url: string): void {
  iconCache.delete(key);
  iconCache.set(key, url);
  while (iconCache.size > ICON_CACHE_LIMIT) {
    const oldest = iconCache.keys().next().value;
    if (oldest === undefined) break;
    iconCache.delete(oldest);
  }
}

function fetchIcon(key: string): Promise<string | null> {
  let p = inflight.get(key);
  if (!p) {
    p = ipc
      .getAppIcon(key)
      .catch(() => null)
      .then((url) => {
        inflight.delete(key);
        if (url) rememberIcon(key, url);
        return url;
      });
    inflight.set(key, p);
  }
  return p;
}

export function useIcon(key: string, retries = 0): string | null {
  const [src, setSrc] = useState<string | null>(() => iconCache.get(key) ?? null);
  useEffect(() => {
    const cached = iconCache.get(key);
    if (!cached) setSrc(null);
    if (cached) {
      rememberIcon(key, cached);
      setSrc(cached);
      return;
    }
    let alive = true;
    let attempts = 0;
    let timer = 0;
    const attempt = () => {
      attempts += 1;
      void fetchIcon(key).then((url) => {
        if (!alive) return;
        if (url) setSrc(url);
        else if (attempts <= retries) timer = window.setTimeout(attempt, 2500 * attempts);
      });
    };
    attempt();
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [key, retries]);
  return src;
}

export function AppIcon({ iconKey, size = 24 }: { iconKey: string; size?: number }) {
  const url = useIcon(iconKey);
  return url ? (
    <img src={url} alt="" className="shrink-0 object-contain" style={{ width: size, height: size }} draggable={false} />
  ) : (
    <AppWindow size={Math.round(size * 0.82)} className="shrink-0 lb-muted" />
  );
}

