import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from "react";
import { createSettingsPatcher, pollSnapshot, samePayload } from "./snapshots";
import { ensureProvidersLoaded, getHub, setHub, useHub } from "../engine/DataHub";
import { SAMPLE_MEDIA, SAMPLE_PROVIDER_DATA, sampleTelemetry } from "../widgets/samples";
import { ipc, TELEMETRY_CAPS } from "./ipc";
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
  const lastFetchedAt = useRef(0);
  const poll = useMemo(
    () =>
      pollSnapshot(load, (v) => {
        lastFetchedAt.current = Date.now();
        setValue((prev) => (samePayload(prev, v) ? prev : v));
      }),
    [load],
  );
  useEffect(() => {
    if (!enabled) {
      lastFetchedAt.current = 0;
      return;
    }
    if (hidden) return;
    let timer = 0;
    let interval = 0;
    const startLoop = () => {
      void poll.load();
      interval = window.setInterval(poll.load, everyMs);
    };
    const elapsed = lastFetchedAt.current > 0 ? Date.now() - lastFetchedAt.current : everyMs;
    const remaining = everyMs - elapsed;
    if (remaining <= 0) startLoop();
    else timer = window.setTimeout(startLoop, remaining);
    return () => {
      poll.invalidate();
      window.clearTimeout(timer);
      window.clearInterval(interval);
    };
  }, [poll, everyMs, enabled, hidden]);
  const update = useCallback(
    (v: T) => {
      poll.invalidate();
      lastFetchedAt.current = Date.now();
      setValue(v);
    },
    [poll],
  );
  return [value, update];
}

export function useSettings(): Settings | null {
  return useHub((s) => s.settings);
}

const runSettingsPatch = createSettingsPatcher<Settings>(
  () => getHub().settings ?? ipc.getSettings(),
  ipc.updateSettings,
  (settings) => setHub({ settings }),
);

export function patchSettings(mutate: (s: Settings) => Settings): Promise<Settings | null> {
  return runSettingsPatch(mutate);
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
  useEffect(() => {
    if (!preview) ensureProvidersLoaded();
  }, [preview]);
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

/** Mounted visible telemetry readers in this window (`readerId -> capability bitmask`). */
let nextTelemetryReaderId = 1;
const telemetryReaders = new Map<number, number>();
let lastTelemetryMask = 0;

function syncTelemetryDemand(): void {
  let mask = 0;
  for (const cap of telemetryReaders.values()) mask |= cap;
  if (mask === lastTelemetryMask) return;
  lastTelemetryMask = mask;
  void ipc.setTelemetryDemand(mask !== 0, mask !== 0 ? mask : undefined).catch(() => {
    if (lastTelemetryMask === mask) lastTelemetryMask = -1;
  });
}

/** Register capability-scoped telemetry demand while mounted, `active`, and visible (`!fullscreen`). */
export function useTelemetryDemand(caps: number = TELEMETRY_CAPS.ALL, active = true): void {
  const preview = usePreview();
  const hidden = useHub((s) => s.fullscreen);
  const wanted = !preview && active && !hidden && caps !== 0;
  useEffect(() => {
    if (!wanted) return;
    const id = nextTelemetryReaderId++;
    telemetryReaders.set(id, caps);
    syncTelemetryDemand();
    return () => {
      telemetryReaders.delete(id);
      syncTelemetryDemand();
    };
  }, [wanted, caps]);
}

export function useTelemetry(caps: number = TELEMETRY_CAPS.ALL): TelemetrySample[] {
  const preview = usePreview();
  useTelemetryDemand(caps, true);
  const live = useHub((s) => s.telemetry);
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
