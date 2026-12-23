// Window-local reactive store fed by backend events, bridged onto the EventBus.

import { useSyncExternalStore } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { bus } from "./EventBus";
import { ipc, isExtraDock, subscribe } from "../lib/ipc";
import { setTimeFormat, startTimeFormatted } from "../lib/format";
import { normalizeLang, setActiveLang } from "../i18n";
import type {
  AiUsageData,
  CalendarData,
  DockLayout,
  DockPosition,
  MediaState,
  ProviderId,
  ProviderResult,
  RevenueData,
  Settings,
  TelemetrySample,
  UpcomingEvent,
} from "../types/lucent";

export const AI_PROVIDERS: ProviderId[] = ["claude", "chatgpt", "gemini", "grok", "deepseek", "glm"];
export const REVENUE_PROVIDERS: ProviderId[] = ["stripe", "polar", "dodo", "datafast"];

export const EMPTY_MEDIA: MediaState = {
  available: false,
  title: "",
  artist: "",
  album: "",
  status: "",
  sourceApp: "",
  isLiner: false,
  thumbnail: null,
  canNext: false,
  canPrevious: false,
  durationMs: 0,
  positionMs: 0,
  positionAt: 0,
  canSeek: false,
};

export interface HubState {
  settings: Settings | null;
  providers: Partial<Record<ProviderId, ProviderResult>>;
  telemetry: TelemetrySample[];
  media: MediaState;
  dockLayout: DockLayout | null;
  position: DockPosition;
  fullscreen: boolean;
}

const TELEMETRY_HISTORY = 60;

let state: HubState = {
  settings: null,
  providers: {},
  telemetry: [],
  media: EMPTY_MEDIA,
  dockLayout: null,
  position: "bottom",
  fullscreen: false,
};

const listeners = new Set<() => void>();

export function getHub(): HubState {
  return state;
}

export function setHub(patch: Partial<HubState>): void {
  // Formatters and non-React code follow the language as soon as settings arrive.
  if (patch.settings) {
    setTimeFormat(patch.settings.timeFormat);
    setActiveLang(normalizeLang(patch.settings.language));
  }
  if ((Object.keys(patch) as (keyof HubState)[]).every((key) => patch[key] === state[key])) return;
  state = { ...state, ...patch };
  for (const l of Array.from(listeners)) l();
}

function subscribeHub(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function useHub<T>(selector: (s: HubState) => T): T {
  return useSyncExternalStore(subscribeHub, () => selector(state));
}

function acceptProvider(result: ProviderResult): void {
  setHub({ providers: { ...state.providers, [result.id]: result } });
  bus.emit("provider:update", result);
  if (result.data && AI_PROVIDERS.includes(result.id)) {
    bus.emit("ai:usage", { providerId: result.id, data: result.data as AiUsageData, status: result.status });
  }
  if (result.data && REVENUE_PROVIDERS.includes(result.id)) {
    bus.emit("revenue:update", { providerId: result.id, data: result.data as RevenueData, status: result.status });
  }
  if (result.id === "calendar") emitCalendarTick();
}

export function upcomingEvents(now = Date.now()): UpcomingEvent[] {
  const data = state.providers.calendar?.data as CalendarData | null | undefined;
  if (!data?.events) return [];
  const nowDate = new Date(now);
  return data.events
    .map((event) => {
      const start = new Date(event.start);
      return {
        event,
        minutesUntil: (start.getTime() - now) / 60000,
        startTimeFormatted: startTimeFormatted(start, event.allDay, nowDate),
        end: new Date(event.end).getTime(),
      };
    })
    .filter((e) => e.end > now)
    .sort((a, b) => a.minutesUntil - b.minutesUntil)
    .map(({ event, minutesUntil, startTimeFormatted: s }) => ({ event, minutesUntil, startTimeFormatted: s }));
}

function emitCalendarTick(): void {
  const now = Date.now();
  bus.emit("calendar:tick", { now, upcoming: upcomingEvents(now) });
}

/** Wire this window to the backend. `calendarTicks` drives automations (dock window only). */
export function startHub(options: { calendarTicks?: boolean } = {}): () => void {
  const cleanups: Array<() => void> = [];

  let closed = false;
  cleanups.push(() => { closed = true; });


  // Register first. A delayed snapshot must never overwrite a newer event (or a remounted window).
  const acceptSettings = (settings: Settings) => setHub({ settings, position: settings.position });
  cleanups.push(subscribe("settings:changed", acceptSettings, () => {
    const previous = state.settings;
    void ipc.getSettings().then((settings) => {
      if (!closed && state.settings === previous) acceptSettings(settings);
    });
  }));
  cleanups.push(subscribe("provider:update", acceptProvider, () => {
    const previous = state.providers;
    void ipc.getProviders().then((list) => {
      if (closed) return;
      for (const result of list) {
        if (state.providers[result.id] === previous[result.id]) acceptProvider(result);
      }
    }).catch(() => undefined);
  }));
  cleanups.push(
    subscribe("telemetry:sample", (sample) => {
      // Hidden behind a fullscreen app: keep the bus fed but skip the 1 Hz widget re-render.
      if (state.fullscreen) {
        state = { ...state, telemetry: [...state.telemetry, sample].slice(-TELEMETRY_HISTORY) };
        bus.emit("telemetry:sample", sample);
        return;
      }
      const telemetry = [...state.telemetry, sample].slice(-TELEMETRY_HISTORY);
      setHub({ telemetry });
      bus.emit("telemetry:sample", sample);
    }),
  );
  const acceptMedia = (media: MediaState) => {
    setHub({ media });
    bus.emit("media:state", media);
  };
  const refreshMedia = () => {
    const previous = state.media;
    void ipc.mediaState().then((media) => {
      if (!closed && state.media === previous) acceptMedia(media);
    });
  };
  cleanups.push(
    subscribe("media:state", ({ coverKept, ...incoming }) => {
      const old = state.media;
      const reuse = coverKept && old.sourceApp === incoming.sourceApp && old.title === incoming.title && old.artist === incoming.artist;
      acceptMedia(reuse ? { ...incoming, thumbnail: old.thumbnail } : incoming);
      // A new webview or a missed track change can leave us without the omitted cover.
      if (coverKept && !state.media.thumbnail) refreshMedia();
    }, refreshMedia),
  );
  cleanups.push(
    subscribe("dock:position-changed", (position) => {
      setHub({ position });
      bus.emit("dock:position-changed", position);
    }),
  );
  cleanups.push(subscribe("dock:layout", (dockLayout) => setHub({ dockLayout, position: dockLayout.position })));
  // `fullscreen` in the hub means "dock slid away": a fullscreen app, or auto-hide (dock window only).
  const isDock = new URLSearchParams(window.location.search).get("window") === "dock" && !isExtraDock;
  let fullscreenApp = false;
  let autoHidden = false;
  const applyHidden = () => {
    const fullscreen = fullscreenApp || (isDock && autoHidden);
    if (fullscreen === state.fullscreen) return;
    // Pauses CSS animations (index.css) along with the timers gated on `fullscreen`.
    document.documentElement.dataset.hidden = String(fullscreen);
    setHub({ fullscreen });
  };
  cleanups.push(
    subscribe("dock:fullscreen", (v) => {
      // An extra dock is hidden by the backend for a fullscreen app on its own screen only.
      if (isExtraDock) return;
      fullscreenApp = v;
      applyHidden();
    }),
  );
  cleanups.push(
    subscribe("dock:autohide", (v) => {
      autoHidden = v;
      applyHidden();
    }),
  );
  if (isExtraDock) {
    const label = getCurrentWindow().label;
    cleanups.push(
      subscribe("dock:autohide-extra", ([l, v]) => {
        if (l !== label) return;
        fullscreenApp = v;
        applyHidden();
      }),
    );
  }

  if (options.calendarTicks && !isExtraDock) {
    const timer = window.setInterval(emitCalendarTick, 5000);
    cleanups.push(() => window.clearInterval(timer));
  }

  return () => cleanups.forEach((c) => c());
}
