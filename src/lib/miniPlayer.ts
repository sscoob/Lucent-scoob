// Detached state + floating window position shared by the dock and mini-player window (same origin).
// Extracted from MediaController.tsx so App.tsx and DockContainer.tsx never pull MediaController eagerly.

import { useEffect, useState } from "react";

// Pre-rename localStorage keys, kept so the mini player keeps its place after the Lucent rename.
export const DETACHED_KEY = "winglass.miniPlayer";
export const POSITION_KEY = "winglass.miniPlayer.position";

/** Where the floating player opens next (screen physical px), e.g. under the cursor that tore it off the bar. */
export function setMiniPlayerSpot(x: number, y: number): void {
  localStorage.setItem(POSITION_KEY, JSON.stringify({ x: Math.round(x), y: Math.round(y) }));
}

/** The music tile is being pulled out: the player opens under the cursor, not where it was last time. */
export function forgetMiniPlayerSpot(): void {
  localStorage.removeItem(POSITION_KEY);
}

export function isMiniPlayerDetached(): boolean {
  return localStorage.getItem(DETACHED_KEY) === "open";
}

/** Detached flag, live across windows: `storage` events only reach the *other* windows, so set it locally too. */
export function useDetached(): [boolean, (detached: boolean) => void] {
  const [detached, setDetached] = useState(isMiniPlayerDetached);
  useEffect(() => {
    const onStorage = (e: StorageEvent) => e.key === DETACHED_KEY && setDetached(e.newValue === "open");
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);
  const set = (next: boolean) => {
    if (next) localStorage.setItem(DETACHED_KEY, "open");
    else localStorage.removeItem(DETACHED_KEY);
    setDetached(next);
  };
  return [detached, set];
}
