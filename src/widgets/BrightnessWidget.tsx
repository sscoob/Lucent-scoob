// « Luminosité »: screen brightness for the laptop panel (WMI) and external monitors (DDC/CI),
// see win32/brightness.rs. Wheel over the tile: ±5 % on every display; click: one slider per
// display. DDC/CI is slow, so writes are coalesced per display (one in flight, latest value next).

import { Sun, SunDim } from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Popover, WidgetCard } from "../components/ui";
import { pollSnapshot, samePayload } from "../lib/snapshots";
import { useHub } from "../engine/DataHub";
import { useI18n } from "../i18n";
import { formatPercent } from "../lib/format";
import { errorMessage, ipc, subscribe } from "../lib/ipc";
import { usePreview } from "../lib/hooks";
import type { BrightnessDisplay, WidgetProps } from "../types/lucent";

const SAMPLE: BrightnessDisplay[] = [{ id: "internal", name: "", internal: true, percent: 70 }];
const WHEEL_STEP = 5;

function BrightnessSlider(props: { value: number; label: string; onChange: (v: number) => void; onStep: (delta: number) => void }) {
  const { value, label, onChange, onStep } = props;
  const ref = useRef<HTMLInputElement | null>(null);
  const stepRef = useRef(onStep);
  stepRef.current = onStep;
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (e.deltaY === 0 || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
      e.preventDefault();
      e.stopPropagation();
      stepRef.current(e.deltaY < 0 ? WHEEL_STEP : -WHEEL_STEP);
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);
  return (
    <input
      ref={ref}
      type="range"
      min={0}
      max={100}
      value={value}
      data-testid="brightness-slider"
      aria-label={label}
      onChange={(e) => onChange(Number(e.target.value))}
      className="lb-range w-full"
      style={{ backgroundSize: value + "% 4px" }}
    />
  );
}

/** One write in flight per display; the newest requested value is sent next. */
function useCoalescedWriter(onResult: (d: BrightnessDisplay) => void, onError: (e: string) => void) {
  const state = useRef(new Map<string, { busy: boolean; next: number | null }>());
  return useCallback(
    (id: string, percent: number) => {
      const s = state.current.get(id) ?? { busy: false, next: null };
      state.current.set(id, s);
      if (s.busy) {
        s.next = percent;
        return;
      }
      const send = (value: number) => {
        s.busy = true;
        ipc
          .setBrightness(id, value)
          // A newer value is already queued: this answer is stale and would pull the slider back mid-drag.
          .then((d) => s.next === null && onResult(d))
          .catch((e) => onError(errorMessage(e)))
          .finally(() => {
            s.busy = false;
            if (s.next !== null) {
              const v = s.next;
              s.next = null;
              send(v);
            } else state.current.delete(id);
          });
      };
      send(percent);
    },
    [onResult, onError],
  );
}

export function BrightnessWidget({ span, preview: previewProp }: WidgetProps) {
  const { t } = useI18n();
  const preview = usePreview() || Boolean(previewProp);
  const [displays, setDisplays] = useState<BrightnessDisplay[] | null>(preview ? SAMPLE : null);
  const [error, setError] = useState<string | null>(null);
  const [open, setOpen] = useState(false);
  const card = useRef<HTMLDivElement | null>(null);
  const latest = useRef(displays);
  latest.current = displays;

  const hidden = useHub((s) => s.fullscreen);
  const poll = useMemo(() => pollSnapshot(ipc.getBrightness, (list) => {
    setDisplays((old) => samePayload(old, list) ? old : list);
    setError(null);
  }, (e) => setError(errorMessage(e))), []);

  useEffect(() => {
    if (preview || hidden) return;
    void poll.load();
    const timer = window.setInterval(poll.load, 60_000);
    return () => {
      poll.invalidate();
      window.clearInterval(timer);
    };
  }, [poll, preview, hidden]);
  useEffect(() => {
    if (open && !preview && !hidden) void poll.load();
  }, [open, preview, hidden, poll]);

  // Fn keys / Windows' slider change the laptop panel: Windows pushes the new level (sentinel power
  // notification). Our own writes echo back too, so echoes within 800 ms of a local change are ignored.
  const localAt = useRef(-Infinity);
  useEffect(() => {
    if (preview) return;
    return subscribe("brightness:changed", (p) => {
      if (performance.now() - localAt.current < 800) return;
      poll.invalidate();
      setDisplays((list) => list?.map((x) => (x.internal ? { ...x, percent: p } : x)) ?? list);
    });
  }, [preview, poll]);

  const onResult = useCallback((d: BrightnessDisplay) => setDisplays((list) => list?.map((x) => (x.id === d.id ? { ...x, percent: d.percent } : x)) ?? list), []);
  const write = useCoalescedWriter(onResult, setError);

  const setOne = (id: string, percent: number) => {
    const p = Math.max(0, Math.min(100, Math.round(percent)));
    poll.invalidate();
    localAt.current = performance.now();
    setDisplays((list) => list?.map((x) => (x.id === id ? { ...x, percent: p } : x)) ?? list);
    if (!preview) write(id, p);
  };

  // Native non-passive wheel listener: the wheel changes brightness instead of scrolling the dock.
  useEffect(() => {
    const el = card.current;
    if (!el || preview) return;
    const onWheel = (e: WheelEvent) => {
      if (Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
      e.preventDefault();
      poll.invalidate();
      e.stopPropagation();
      const step = e.deltaY < 0 ? WHEEL_STEP : -WHEEL_STEP;
      const next = (latest.current ?? []).map((d) => ({ ...d, percent: Math.max(0, Math.min(100, d.percent + step)) }));
      latest.current = next;
      localAt.current = performance.now();
      setDisplays(next);
      next.forEach((d) => write(d.id, d.percent));
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [write, preview, poll]);

  const list = displays ?? [];
  const main = list[0];
  const label = (d: BrightnessDisplay, i: number) => (d.internal ? t("brightness.internal") : list.length > 1 || !d.name || d.name.startsWith("#") ? t("brightness.monitor", { n: i + 1 - (list[0]?.internal ? 1 : 0) }) : d.name);
  const Icon = main && main.percent < 40 ? SunDim : Sun;

  return (
    <>
      <WidgetCard span={span} cardRef={card} title={error ?? t("widget.brightness.name")} onClick={() => !preview && list.length > 0 && setOpen((o) => !o)}>
        <div data-testid="brightness-tile" className="flex w-full min-w-0 items-center gap-2">
          <Icon size={18} className="shrink-0" style={{ color: "var(--lb-amber)" }} />
          {span === "1x1" ? (
            <div className="min-w-0 leading-tight">
              <div className="font-semibold tabular-nums" style={{ fontSize: "var(--lb-large)" }}>
                {main ? formatPercent(main.percent) : "–"}
              </div>
              <div className="truncate lb-muted" style={{ fontSize: "var(--lb-small)" }}>
                {main ? t("brightness.short") : displays ? t("brightness.none") : t("brightness.short")}
              </div>
            </div>
          ) : (
            <div className="flex min-w-0 flex-1 items-center gap-2">
              {main ? (
                <>
                  <input
                    type="range"
                    min={0}
                    max={100}
                    value={main.percent}
                    aria-label={t("widget.brightness.name")}
                    onClick={(e) => e.stopPropagation()}
                    onChange={(e) => list.forEach((d) => setOne(d.id, Number(e.target.value)))}
                    className="lb-range min-w-0 flex-1"
                    style={{ backgroundSize: main.percent + "% 4px" }}
                  />
                  <span className="w-[38px] shrink-0 text-end font-semibold tabular-nums">{formatPercent(main.percent)}</span>
                </>
              ) : (
                <span className="truncate lb-muted" style={{ fontSize: "var(--lb-small)" }}>
                  {displays ? t("brightness.none") : "–"}
                </span>
              )}
            </div>
          )}
        </div>
      </WidgetCard>
      <Popover anchor={card} open={open && !preview} onClose={() => setOpen(false)} width={300}>
        <div data-testid="brightness-popover" className="flex flex-col gap-3">
          <div className="font-semibold">{t("widget.brightness.name")}</div>
          {list.map((d, i) => (
            <div key={d.id} className="flex flex-col gap-1">
              <div className="flex items-center justify-between gap-2">
                <span className="truncate font-medium" title={d.name || label(d, i)}>{label(d, i)}</span>
                <span className="lb-percent">{formatPercent(d.percent)}</span>
              </div>
              <BrightnessSlider
                value={d.percent}
                label={label(d, i)}
                onChange={(v) => setOne(d.id, v)}
                onStep={(delta) => setOne(d.id, (latest.current?.find((x) => x.id === d.id)?.percent ?? d.percent) + delta)}
              />
            </div>
          ))}
          <div className="lb-faint" style={{ fontSize: "calc(var(--lb-small) - 1px)" }}>
            {t("brightness.hint")}
          </div>
          {error && (
            <div className="truncate" style={{ fontSize: "var(--lb-small)", color: "var(--lb-red)" }} title={error}>
              {error}
            </div>
          )}
        </div>
      </Popover>
    </>
  );
}
