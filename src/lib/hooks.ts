import { createContext, useCallback, useContext, useEffect, useMemo, useState } from "react";
import { pollSnapshot, samePayload } from "./snapshots";
import { getHub, setHub, useHub } from "../engine/DataHub";
import { SAMPLE_MEDIA, SAMPLE_PROVIDER_DATA, sampleTelemetry } from "../widgets/samples";
import { ipc } from "./ipc";
import type { MediaState, ProviderId, ProviderResult, Settings, TelemetrySample } from "../types/lucent";

/** True inside the widget picker: hooks fall back to sample data so previews are never empty. */
export const PreviewContext = createContext(false);

export function usePreview(): boolean {
  return useContext(PreviewContext);
}

/**
 * Wall clock that re-renders every `intervalMs` (0 = frozen: a stopped timer needs no ticks). Ticks land
 * just after wall-clock multiples of the interval, so a minute readout on `useNow(60_000)` flips on time.
 * While the dock is hidden behind a fullscreen app nobody can see the result, so the timer stops unless
 * `essential`, e.g. a running Pomodoro that must still notice its deadline.
 */
export function useNow(intervalMs = 1000, essential = false): number {
  const [now, setNow] = useState(() => Date.now());
  const hidden = useHub((s) => s.fullscreen);
  const paused = intervalMs <= 0 || (hidden && !essential);
  useEffect(() => {
    if (paused) return;
    let timer = 0;
    const tick = () => {
      const t = Date.now();
      setNow(t);
      // +4 ms: a timer fired a hair early must not land just before the boundary it was aiming at.
      timer = window.setTimeout(tick, intervalMs - (t % intervalMs) + 4);
    };
    tick();
    return () => window.clearTimeout(timer);
  }, [intervalMs, paused]);
  return now;
}

/**
 * Value of `load()` refreshed every `everyMs` while `enabled`; paused while the dock is hidden behind
 * a fullscreen app. `load` must be a stable function (an `ipc.*` method).
 */
export function usePolled<T>(load: () => Promise<T>, everyMs: number, enabled: boolean): [T | null, (v: T) => void] {
  const [value, setValue] = useState<T | null>(null);
  const hidden = useHub((s) => s.fullscreen);
  const poll = useMemo(() => pollSnapshot(load, (v) => setValue((prev) => samePayload(prev, v) ? prev : v)), [load]);
  useEffect(() => {
    if (!enabled || hidden) return;
    void poll.load();
    const timer = window.setInterval(poll.load, everyMs);
    return () => {
      poll.invalidate();
      window.clearInterval(timer);
    };
  }, [poll, everyMs, enabled, hidden]);
  const update = useCallback((v: T) => { poll.invalidate(); setValue(v); }, [poll]);
  return [value, update];
}

export function useSettings(): Settings | null {
  return useHub((s) => s.settings);
}

export async function patchSettings(mutate: (s: Settings) => Settings): Promise<Settings | null> {
  const current = getHub().settings ?? (await ipc.getSettings());
  const next = mutate(structuredClone(current));
  setHub({ settings: next });
  return ipc.updateSettings(next);
}

export interface ProviderView<T> {
  status: ProviderResult["status"] | "loading";
  data: T | null;
  error: string | null;
  fetchedAt: number | null;
  isSample: boolean;
}

export function useProvider<T>(id: ProviderId): ProviderView<T> {
  const preview = usePreview();
  const result = useHub((s) => s.providers[id]);
  return useMemo(() => {
    if (result?.data) {
      return { status: result.status, data: result.data as T, error: result.error, fetchedAt: result.fetchedAt, isSample: false };
    }
    if (preview && SAMPLE_PROVIDER_DATA[id]) {
      return { status: "simulated", data: SAMPLE_PROVIDER_DATA[id] as T, error: null, fetchedAt: null, isSample: true };
    }
    if (!result) return { status: "loading", data: null, error: null, fetchedAt: null, isSample: false };
    return { status: result.status, data: null, error: result.error, fetchedAt: result.fetchedAt, isSample: false };
  }, [result, preview, id]);
}

const SAMPLE_TELEMETRY = sampleTelemetry();

/** Mounted live telemetry readers in this window; the backend samples only while some window has one. */
let telemetryReaders = 0;

export function useTelemetry(): TelemetrySample[] {
  const preview = usePreview();
  const live = useHub((s) => s.telemetry);
  useEffect(() => {
    if (preview) return;
    if (telemetryReaders++ === 0) void ipc.setTelemetryDemand(true).catch(() => undefined);
    return () => {
      if (--telemetryReaders === 0) void ipc.setTelemetryDemand(false).catch(() => undefined);
    };
  }, [preview]);
  return preview && live.length < 2 ? SAMPLE_TELEMETRY : live;
}

export function useMedia(): MediaState {
  const preview = usePreview();
  const media = useHub((s) => s.media);
  return preview && !media.available ? SAMPLE_MEDIA : media;
}

/** Persisted per-widget UI state (pomodoro progress, stopwatch, etc.).
 *  Existing keys keep their `winglass.` prefix: renaming one would drop the state saved before the Lucent rename. */
export function useLocalState<T>(key: string, initial: T): [T, (v: T | ((p: T) => T)) => void] {
  const [value, setValue] = useState<T>(() => {
    try {
      const raw = window.localStorage.getItem(key);
      return raw ? (JSON.parse(raw) as T) : initial;
    } catch {
      return initial;
    }
  });
  const set = (v: T | ((p: T) => T)) => {
    setValue((prev) => {
      const next = typeof v === "function" ? (v as (p: T) => T)(prev) : v;
      try {
        window.localStorage.setItem(key, JSON.stringify(next));
      } catch {
        /* storage unavailable: state stays in memory */
      }
      return next;
    });
  };
  return [value, set];
}
