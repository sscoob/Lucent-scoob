// Window-local reactive store fed by backend events, bridged onto the EventBus.

import { useSyncExternalStore } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { bus } from "./EventBus";
import { mergeCoverKept } from "../lib/hubSync";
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
  if (result.id === "calendar") {
    syncCalendarTimer();
    emitCalendarTick();
  }
}

let calendarTicksAllowed = false;
let calendarTimer = 0;

function syncCalendarTimer(): void {
  const data = state.providers.calendar?.data as CalendarData | null | undefined;
  const auto = state.settings?.automations;
  const autoEnabled = !auto || auto.preMeetingPause.enabled || auto.renewalReminder.enabled;
  const need = calendarTicksAllowed && autoEnabled && !!data?.events?.length;
  if (need && !calendarTimer) {
    calendarTimer = window.setInterval(emitCalendarTick, 30_000);
  } else if (!need && calendarTimer) {
    window.clearInterval(calendarTimer);
    calendarTimer = 0;
  }
}

let fetchProvidersOnce: (() => void) | null = null;

/** Extra docks skip `ipc.getProviders()` until a provider widget actually mounts on that dock. */
export function ensureProvidersLoaded(): void {
  fetchProvidersOnce?.();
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

/** Wire this window to the backend. Auxiliary windows opt out of unused providers/media/telemetry. */
export function startHub(
  options: { calendarTicks?: boolean; providers?: boolean; media?: boolean; telemetry?: boolean } = {},
): () => void {
  const wantProviders = options.providers !== false;
  const wantMedia = options.media !== false;
  const wantTelemetry = options.telemetry !== false;
  const cleanups: Array<() => void> = [];
  let disposed = false;
  cleanups.push(() => {
    disposed = true;
  });

  // Register listeners first so initial snapshots fetched in `ready` never overwrite newer pushed events.
  let settingsArrived = false;
  const acceptSettings = (settings: Settings) => {
    setHub({ settings, position: settings.position });
    syncCalendarTimer();
  };
  cleanups.push(
    subscribe(
      "settings:changed",
      (settings) => {
        settingsArrived = true;
        acceptSettings(settings);
      },
      () => {
        if (settingsArrived) return;
        void ipc
          .getSettings()
          .then((settings) => {
            if (!disposed && !settingsArrived) acceptSettings(settings);
          })
          .catch(() => undefined);
      },
    ),
  );

  if (wantProviders) {
    const providersArrived = new Set<ProviderId>();
    let providersRequested = false;
    const loadProviders = () => {
      if (disposed || providersRequested) return;
      providersRequested = true;
      void ipc
        .getProviders()
        .then((list) => {
          if (disposed) return;
          for (const result of list) {
            if (!providersArrived.has(result.id)) acceptProvider(result);
          }
        })
        .catch(() => {
          providersRequested = false;
        });
    };
    fetchProvidersOnce = loadProviders;
    cleanups.push(() => {
      if (fetchProvidersOnce === loadProviders) fetchProvidersOnce = null;
    });
    cleanups.push(
      subscribe(
        "provider:update",
        (result) => {
          providersArrived.add(result.id);
          acceptProvider(result);
        },
        () => {
          if (!isExtraDock) loadProviders();
        },
      ),
    );
  }

  if (wantTelemetry) {
    cleanups.push(
      subscribe("telemetry:sample", (sample) => {
        // Hidden behind a fullscreen app: keep history warm without re-rendering widgets.
        if (state.fullscreen) {
          state = { ...state, telemetry: [...state.telemetry, sample].slice(-TELEMETRY_HISTORY) };
          return;
        }
        const telemetry = [...state.telemetry, sample].slice(-TELEMETRY_HISTORY);
        setHub({ telemetry });
      }),
    );
  }

  if (wantMedia) {
    let mediaArrived = false;
    let mediaEpoch = 0;
    const acceptMedia = (media: MediaState) => {
      const prev = state.media;
      if (
        prev.available === media.available &&
        prev.status === media.status &&
        prev.title === media.title &&
        prev.artist === media.artist &&
        prev.album === media.album &&
        prev.sourceApp === media.sourceApp &&
        prev.positionMs === media.positionMs &&
        prev.positionAt === media.positionAt &&
        prev.durationMs === media.durationMs &&
        prev.canNext === media.canNext &&
        prev.canPrevious === media.canPrevious &&
        prev.canSeek === media.canSeek &&
        prev.thumbnail === media.thumbnail
      ) {
        return;
      }
      setHub({ media });
      bus.emit("media:state", media);
    };
    const refreshMedia = () => {
      const at = mediaEpoch;
      void ipc
        .mediaState()
        .then((media) => {
          if (!disposed && mediaEpoch === at) acceptMedia(media);
        })
        .catch(() => undefined);
    };
    cleanups.push(
      subscribe(
        "media:state",
        (incoming) => {
          mediaArrived = true;
          mediaEpoch++;
          const media = mergeCoverKept(incoming, state.media);
          acceptMedia(media);
          // A new webview or a missed track change can leave us without the omitted cover.
          if (incoming.coverKept && !media.thumbnail) refreshMedia();
        },
        () => {
          if (!mediaArrived) refreshMedia();
        },
      ),
    );
  }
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
    calendarTicksAllowed = true;
    syncCalendarTimer();
    cleanups.push(() => {
      calendarTicksAllowed = false;
      syncCalendarTimer();
    });
  }

  return () => cleanups.forEach((c) => c());
}
