// System volume in the dock bar (Windows Core Audio / WASAPI).
//   · speaker glyph (muted / low / medium / high) + percentage
//   · mouse wheel over the card: ±2 % per notch, ±4 % when spinning fast
//   · click: frosted popover above the dock with mute, master slider, output-device selector and a
//     per-app mixer (« Volume des applications », WASAPI sessions grouped by executable)
//   · inside the popover the wheel changes a volume ONLY while the cursor is on a slider; everywhere
//     else it scrolls the popover normally
// External changes (media keys, Liner, the Windows flyout) arrive as `audio:state` pushes from the
// endpoint-volume callback, so the card never polls.

import { Check, Speaker, Volume, Volume1, Volume2, VolumeX } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { AppIcon } from "../components/AppIcon";
import { Popover, StableValue, WidgetCard } from "../components/ui";
import { useI18n } from "../i18n";
import { pollSnapshot, samePayload } from "../lib/snapshots";
import { useHub } from "../engine/DataHub";
import { errorMessage, ipc, subscribe } from "../lib/ipc";
import { usePreview } from "../lib/hooks";
import type { AppAudio, AudioState, WidgetProps } from "../types/lucent";

const EMPTY: AudioState = { available: false, volume: 0, muted: false, deviceId: "", deviceName: "", devices: [] };
const SAMPLE: AudioState = {
  available: true,
  volume: 64,
  muted: false,
  deviceId: "sample",
  deviceName: "Speakers",
  devices: [{ id: "sample", name: "Speakers", isDefault: true }],
};

// ---------------------------------------------------------------- window-local audio store

let audio: AudioState = EMPTY;
let stop: (() => void) | undefined;
const listeners = new Set<() => void>();

function setAudio(next: AudioState): void {
  if (samePayload(next, audio)) return;
  audio = next;
  for (const l of listeners) l();
}

function subscribeAudio(listener: () => void) {
  listeners.add(listener);
  if (!stop) {
    // Subscribe first. Endpoint binding and device changes are both pushed by the worker.
    const poll = pollSnapshot(ipc.audioState, setAudio);
    const off = subscribe("audio:state", (state) => {
      poll.invalidate();
      setAudio(state);
    }, poll.load);
    stop = () => { poll.invalidate(); off(); };
  }
  return () => {
    listeners.delete(listener);
    if (!listeners.size) {
      stop?.();
      stop = undefined;
      audio = EMPTY;
    }
  };
}

const sampleAudio = () => SAMPLE;
const liveAudio = () => audio;
const skipAudio = () => () => undefined;

// ---------------------------------------------------------------- helpers

export type VolumeLevel = "muted" | "low" | "medium" | "high";

export function volumeLevel(volume: number, muted: boolean): VolumeLevel {
  if (muted || volume <= 0) return "muted";
  if (volume < 34) return "low";
  if (volume < 67) return "medium";
  return "high";
}

function VolumeGlyph({ level, size }: { level: VolumeLevel; size: number }) {
  const Icon = level === "muted" ? VolumeX : level === "low" ? Volume : level === "medium" ? Volume1 : Volume2;
  return <Icon size={size} className="shrink-0" style={{ color: level === "muted" ? "var(--lb-red)" : "var(--lb-text)" }} />;
}

/** Wheel notches -> step: 2 % normally, 4 % when notches arrive in quick succession. */
export function wheelStep(deltaY: number, msSinceLast: number): number {
  if (deltaY === 0) return 0;
  const magnitude = msSinceLast < 60 || Math.abs(deltaY) >= 200 ? 4 : 2;
  return deltaY < 0 ? magnitude : -magnitude;
}

/**
 * Range input that also takes the mouse wheel (±2 % / ±4 %). The listener is native and
 * non-passive so it can preventDefault (the popover must not scroll while a slider is under the
 * cursor) and stop propagation (the dock must not scroll horizontally either).
 */
function VolumeSlider(props: {
  value: number;
  onChange: (v: number) => void;
  onStep: (delta: number) => void;
  label: string;
  testId: string;
  disabled?: boolean;
}) {
  const { value, onChange, onStep, label, testId, disabled } = props;
  const ref = useRef<HTMLInputElement | null>(null);
  const stepRef = useRef(onStep);
  stepRef.current = onStep;
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    let last = 0;
    const onWheel = (e: WheelEvent) => {
      if (e.deltaY === 0 || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
      e.preventDefault();
      e.stopPropagation();
      const now = performance.now();
      const step = wheelStep(e.deltaY, now - last);
      last = now;
      if (step) stepRef.current(step);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);
  return (
    <input
      ref={ref}
      data-testid={testId}
      type="range"
      min={0}
      max={100}
      step={1}
      value={value}
      disabled={disabled}
      onChange={(e) => onChange(Number(e.target.value))}
      className="lb-range min-w-0 flex-1"
      style={{ backgroundSize: value + "% 4px" }}
      aria-label={label}
    />
  );
}

/** Per-app sessions, polled every second while the popover is open. */
function useAppSessions(open: boolean): [AppAudio[], (next: AppAudio[]) => void, string | null] {
  const [apps, setApps] = useState<AppAudio[]>([]);
  const [error, setError] = useState<string | null>(null);
  const poll = useMemo(() => pollSnapshot(ipc.getAudioSessions, (list) => {
    setApps((prev) => samePayload(prev, list) ? prev : list);
    setError(null);
  }, (e) => setError(errorMessage(e))), []);
  useEffect(() => {
    if (!open) return;
    void poll.load();
    const timer = window.setInterval(poll.load, 1000);
    return () => {
      poll.invalidate();
      window.clearInterval(timer);
    };
  }, [open, poll]);
  const accept = useCallback((next: AppAudio[]) => {
    poll.invalidate();
    setApps(next);
  }, [poll]);
  return [apps, accept, error];
}

function AppVolumeRow({ app, onChanged, onError }: { app: AppAudio; onChanged: (list: AppAudio[]) => void; onError: (e: string) => void }) {
  const { t } = useI18n();
  // Optimistic level; requests are serialized so a fast wheel never reorders them.
  const [pending, setPending] = useState<number | null>(null);
  const latest = useRef<number | null>(null);
  const busy = useRef(false);
  const level = pending ?? app.volume;

  const send = useCallback(() => {
    if (busy.current || latest.current === null) return;
    const v = latest.current;
    latest.current = null;
    busy.current = true;
    ipc
      .setAppVolume(app.pid, v)
      .then(onChanged)
      .catch((e) => onError(errorMessage(e)))
      .finally(() => {
        busy.current = false;
        if (latest.current !== null) send();
        else setPending(null);
      });
  }, [app.pid, onChanged, onError]);

  const setLevel = (v: number) => {
    const clamped = Math.min(100, Math.max(0, Math.round(v)));
    setPending(clamped);
    latest.current = clamped;
    send();
  };

  const name = app.isSystem ? t("volume.systemSounds") : app.name;
  const shownLevel = app.muted && pending === null ? 0 : level;
  return (
    <div data-testid="app-volume-row" className="flex items-center gap-2 px-1 py-1">
      <span className="flex h-7 w-7 shrink-0 items-center justify-center" style={{ opacity: app.active ? 1 : 0.65 }}>
        {app.isSystem ? <Volume2 size={18} className="lb-muted" /> : <AppIcon iconKey={app.iconKey} size={22} />}
      </span>
      <div className="min-w-0 flex-1">
        <div className="flex items-baseline justify-between gap-2">
          <span className="truncate" style={{ fontSize: "var(--lb-small)" }} title={name}>{name}</span>
          <span className="lb-percent">{shownLevel}%</span>
        </div>
        <div className="flex items-center gap-1.5">
          <button
            data-testid="app-volume-mute"
            className="lb-icon-btn h-6 w-6 shrink-0"
            onClick={() =>
              ipc
                .setAppMute(app.pid, !app.muted)
                .then(onChanged)
                .catch((e) => onError(errorMessage(e)))
            }
            title={app.muted ? t("volume.unmute") : t("volume.mute")}
            aria-label={app.muted ? t("volume.unmute") : t("volume.mute")}
          >
            <VolumeGlyph level={volumeLevel(level, app.muted)} size={14} />
          </button>
          <VolumeSlider
            testId="app-volume-slider"
            value={shownLevel}
            onChange={setLevel}
            onStep={(d) => {
              // Never unmute and blast audio at prior volume when scrolling DOWN on a muted app.
              if (app.muted && d < 0) return;
              setLevel((app.muted ? 0 : (latest.current ?? level)) + d);
            }}
            label={name}
          />
        </div>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- widget

export function VolumeWidget({ span, preview: previewProp }: WidgetProps) {
  const { t } = useI18n();
  const preview = usePreview() || !!previewProp;
  const state = useSyncExternalStore(preview ? skipAudio : subscribeAudio, preview ? sampleAudio : liveAudio);
  const hidden = useHub((s) => s.fullscreen);
  const ref = useRef<HTMLDivElement | null>(null);
  const [open, setOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // Optimistic value while a wheel / slider request is in flight.
  const [pending, setPending] = useState<number | null>(null);
  const lastWheel = useRef(0);
  const queued = useRef(0);
  /** Slider level waiting to be sent (wheel notches queued after it are added on top). */
  const target = useRef<number | null>(null);
  const inFlight = useRef(false);

  const shown = pending ?? state.volume;
  const effectiveMuted = state.muted && pending === null;
  const level = volumeLevel(shown, effectiveMuted);

  // One request in flight, the latest intent sent next: a slider drag fired one call per pixel, unordered, and
  // each answer reset the optimistic level, so the knob jumped back mid-drag.
  const flush = useCallback(() => {
    if (inFlight.current || (queued.current === 0 && target.current === null)) return;
    const delta = queued.current;
    const level = target.current;
    queued.current = 0;
    target.current = null;
    inFlight.current = true;
    (level === null ? ipc.audioStep(delta) : ipc.audioSetVolume(Math.min(100, Math.max(0, level + delta))))
      .then((s) => {
        setAudio(s);
        setError(null);
      })
      .catch((e) => setError(errorMessage(e)))
      .finally(() => {
        inFlight.current = false;
        if (queued.current !== 0 || target.current !== null) flush();
        else setPending(null);
      });
  }, []);

  const stepMaster = (step: number) => {
    if (preview || !state.available || !step) return;
    if (state.muted && step < 0) return;
    queued.current += step;
    setPending((p) => Math.min(100, Math.max(0, (p ?? state.volume) + step)));
    flush();
  };

  // Wheel over the dock card itself (stopPropagation keeps the dock from scrolling horizontally).
  const onCardWheel = (e: React.WheelEvent) => {
    if (e.deltaY === 0 || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
    e.stopPropagation();
    const now = performance.now();
    const step = wheelStep(e.deltaY, now - lastWheel.current);
    lastWheel.current = now;
    stepMaster(step);
  };

  const [apps, setApps, appsError] = useAppSessions(open && !preview && !hidden);
  const onAppError = useCallback((e: string) => setError(e), []);

  const setVolume = (v: number) => {
    setPending(v);
    queued.current = 0; // the knob's position supersedes notches still waiting
    target.current = v;
    flush();
  };

  const toggleMute = () => {
    ipc
      .audioSetMute(null)
      .then((s) => {
        setAudio(s);
        setError(null);
      })
      .catch((e) => setError(errorMessage(e)));
  };

  const pickDevice = (id: string) => {
    if (id === state.deviceId) return;
    ipc
      .audioSetDevice(id)
      .then((s) => {
        setAudio(s);
        setError(null);
      })
      .catch((e) => setError(errorMessage(e)));
  };

  useEffect(() => {
    if (!state.available) setOpen(false);
  }, [state.available]);

  const label = state.available ? (effectiveMuted ? t("volume.muted") : `${shown}%`) : "–";
  const wide = span !== "1x1";

  return (
    <>
      <WidgetCard
          span={span}
          cardRef={ref}
          title={error ?? (state.available ? `${state.deviceName} · ${label}` : t("volume.unavailable"))}
          onClick={() => !preview && state.available && setOpen((o) => !o)}
          onMouseDown={(e) => e.button === 1 && e.preventDefault()}
          onAuxClick={(e) => {
            if (e.button === 1 && !preview && state.available) {
              e.stopPropagation();
              toggleMute();
            }
          }}
          onWheel={onCardWheel}
          className="cursor-pointer gap-2"
          fit="icon"
        >
          <div
            data-testid="volume-widget"
            className={`flex min-w-0 items-center gap-2 ${wide ? "w-full" : "justify-center"}`}
          >
            <VolumeGlyph level={state.available ? level : "muted"} size={wide ? 18 : 17} />
            {wide ? (
              <div className="min-w-0 flex-1 leading-tight">
                <div className="flex items-baseline justify-between gap-1">
                  <span className="truncate font-semibold">{t("volume.title")}</span>
                  <span className="shrink-0 font-semibold tabular-nums">{label}</span>
                </div>
                <div className="mt-1 h-1 w-full overflow-hidden rounded-full" style={{ background: "var(--lb-track)" }}>
                  <div
                    className="h-full rounded-full transition-[width] duration-150"
                    style={{ width: `${effectiveMuted ? 0 : shown}%`, background: "var(--lb-accent)" }}
                  />
                </div>
              </div>
            ) : (
              <StableValue widest="100%" className="font-semibold tabular-nums" style={{ fontSize: "var(--lb-small)" }}>
                {state.available ? (effectiveMuted ? "0%" : `${shown}%`) : "–"}
              </StableValue>
            )}
          </div>
        </WidgetCard>
      <Popover anchor={ref} open={open && !preview} onClose={() => setOpen(false)} width={320}>
        <div data-testid="volume-popover" className="lb-thin-scroll -me-1.5 flex max-h-[420px] flex-col gap-3 overflow-y-auto pe-1.5">
          <div className="flex items-center gap-2">
            <button
              data-testid="volume-mute"
              className="lb-icon-btn h-8 w-8 shrink-0"
              onClick={toggleMute}
              aria-label={state.muted ? t("volume.unmute") : t("volume.mute")}
              title={state.muted ? t("volume.unmute") : t("volume.mute")}
            >
              <VolumeGlyph level={level} size={17} />
            </button>
            <VolumeSlider
              testId="volume-slider"
              // A drag while muted moves the knob at once (the backend un-mutes on a level above 0, #31).
              value={state.muted && pending === null ? 0 : shown}
              onChange={setVolume}
              onStep={stepMaster}
              label={t("volume.title")}
            />
            <span className="lb-percent">{state.muted && pending === null ? "0%" : `${shown}%`}</span>
          </div>
          <div className="flex flex-col gap-1">
            <div className="lb-faint uppercase tracking-wide" style={{ fontSize: "calc(var(--lb-small) - 1px)" }}>
              {t("volume.output")}
            </div>
            <div data-testid="volume-devices" className="flex flex-col gap-0.5">
              {state.devices.map((d) => (
                <button
                  key={d.id}
                  data-testid="volume-device"
                  className="lb-row flex min-h-9 w-full items-center gap-2 rounded-[10px] border-none bg-transparent px-2 py-1.5 text-start"
                  aria-pressed={d.isDefault}
                  title={d.name}
                  data-active={d.isDefault}
                  style={{ color: "var(--lb-text)" }}
                  onClick={() => pickDevice(d.id)}
                >
                  <Speaker size={14} className="shrink-0 lb-muted" />
                  <span className="min-w-0 flex-1 truncate">{d.name || t("volume.unknownDevice")}</span>
                  {d.isDefault && <Check size={14} className="shrink-0" style={{ color: "var(--lb-accent)" }} />}
                </button>
              ))}
            </div>
          </div>
          <div data-testid="volume-apps" className="flex flex-col gap-0.5">
            <div className="lb-faint uppercase tracking-wide" style={{ fontSize: "calc(var(--lb-small) - 1px)" }}>
              {t("volume.apps")}
            </div>
            {apps.length === 0 && (
              <div className="px-1 py-1 lb-muted" style={{ fontSize: "var(--lb-small)" }}>
                {t("volume.noApps")}
              </div>
            )}
            {apps.map((app) => (
              <AppVolumeRow key={app.pid} app={app} onChanged={setApps} onError={onAppError} />
            ))}
          </div>
          {(error ?? appsError) && (
            <div className="truncate" style={{ fontSize: "var(--lb-small)", color: "var(--lb-red)" }} title={error ?? appsError ?? ""}>
              {error ?? appsError}
            </div>
          )}
        </div>
      </Popover>
    </>
  );
}
