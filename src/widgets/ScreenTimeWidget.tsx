// Screen Time: total foreground time today + hourly histogram; popover lists top apps / domains.

import { ChevronLeft, ChevronRight, Hourglass } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Popover, WidgetCard } from "../components/ui";
import { useI18n } from "../i18n";
import { formatDuration, formatMediumDate } from "../lib/format";
import { ipc } from "../lib/ipc";
import { usePolled, usePreview } from "../lib/hooks";
import type { ScreenTimeDay, WidgetProps } from "../types/lucent";

const SAMPLE: ScreenTimeDay = {
  day: "",
  totalSeconds: 21_900,
  hourly: [0, 0, 0, 0, 0, 0, 0, 0, 1800, 3000, 3300, 2400, 1200, 2700, 3200, 2600, 1100, 600, 0, 0, 0, 0, 0, 0],
  topApps: [
    { app: "Code", domain: null, seconds: 9200 },
    { app: "chrome", domain: "github.com", seconds: 4100 },
    { app: "Figma", domain: null, seconds: 3300 },
  ],
};

function isoDayOffset(daysBack: number): { iso: string; date: Date } {
  const d = new Date();
  d.setHours(12, 0, 0, 0);
  d.setDate(d.getDate() - daysBack);
  const y = d.getFullYear();
  const m = String(d.getMonth() + 1).padStart(2, "0");
  const day = String(d.getDate()).padStart(2, "0");
  return { iso: `${y}-${m}-${day}`, date: d };
}

export function ScreenTimeWidget({ span }: WidgetProps) {
  const preview = usePreview();
  const { t, lang } = useI18n();
  // Paused while the dock is slid away or behind a fullscreen app; disabled in picker preview.
  const [live, setLive] = usePolled(ipc.getScreenTime, 15_000, !preview);
  const data = preview && (!live || live.totalSeconds === 0) ? SAMPLE : live;
  const [open, setOpen] = useState(false);
  const [daysBack, setDaysBack] = useState(0);
  const [pastData, setPastData] = useState<ScreenTimeDay | null>(null);
  const ref = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!open || preview) return;
    let cancelled = false;
    if (daysBack === 0) {
      setPastData(null);
      void ipc.getScreenTime().then((fresh) => {
        if (!cancelled) setLive(fresh);
      }).catch(() => undefined);
    } else {
      const { iso } = isoDayOffset(daysBack);
      void ipc.getScreenTime(iso).then((fresh) => {
        if (!cancelled) setPastData(fresh);
      }).catch(() => undefined);
    }
    return () => {
      cancelled = true;
    };
  }, [open, preview, daysBack, setLive]);

  const hourly = data?.hourly ?? new Array<number>(24).fill(0);
  const currentHour = new Date().getHours();
  // 3x1 shows the whole day; smaller spans show the 12 hours leading up to now.
  const offset = span === "3x1" ? 0 : Math.max(0, currentHour - 11);
  const visible = span === "3x1" ? hourly : hourly.slice(offset, offset + 12);
  const max = Math.max(3600, ...visible);
  const hourSuffix = lang === "fr" ? " h" : ":00";

  const popData = daysBack === 0 ? data : pastData;
  const popHourly = popData?.hourly ?? new Array<number>(24).fill(0);
  const popMax = Math.max(3600, ...popHourly);
  const topMax = Math.max(1, popData?.topApps?.[0]?.seconds ?? 1);
  const dayLabel = daysBack === 0 ? t("common.today") : formatMediumDate(isoDayOffset(daysBack).date);

  return (
    <>
      <WidgetCard span={span} cardRef={ref} title={t("widget.screen-time.name")} onClick={() => !preview && setOpen((o) => !o)}>
        <div className="flex h-full w-full items-center gap-2">
          <Hourglass size={18} className="shrink-0" style={{ color: "var(--lb-accent)" }} />
          <div className="min-w-0 shrink-0 leading-tight">
            <div className="whitespace-nowrap lb-muted" style={{ fontSize: "var(--lb-small)" }}>
              {span === "1x1" ? t("screenTime.short") : t("screenTime.label")}
            </div>
            <div className="font-semibold tabular-nums" style={{ fontSize: "var(--lb-large)" }}>
              {data ? formatDuration(data.totalSeconds) : "–"}
            </div>
          </div>
          {span !== "1x1" && (
            <div className="flex h-[62%] min-w-0 flex-1 items-end gap-[2px]">
              {visible.map((v, i) => (
                <div
                  key={i}
                  className="flex-1 rounded-[2px]"
                  title={`${i + offset}${hourSuffix} · ${formatDuration(v)}`}
                  style={{
                    height: `${Math.max(6, (v / max) * 100)}%`,
                    background: i + offset === currentHour ? "var(--lb-accent)" : v > 0 ? "var(--lb-muted)" : "var(--lb-track)",
                    opacity: v > 0 ? 1 : 0.6,
                  }}
                />
              ))}
            </div>
          )}
        </div>
      </WidgetCard>
      <Popover anchor={ref} open={open} onClose={() => { setOpen(false); setDaysBack(0); }} width={280}>
        <div className="mb-2 flex items-center justify-between gap-2">
          <div className="flex items-center gap-1">
            <button
              type="button"
              data-testid="screen-time-prev"
              className="lb-icon-btn h-6 w-6"
              disabled={daysBack >= 59}
              aria-label={t("screenTime.prevDay")}
              title={t("screenTime.prevDay")}
              onClick={() => setDaysBack((d) => Math.min(59, d + 1))}
            >
              <ChevronLeft size={14} className="rtl-flip" />
            </button>
            <span className="font-semibold">{dayLabel}</span>
            <button
              type="button"
              data-testid="screen-time-next"
              className="lb-icon-btn h-6 w-6"
              disabled={daysBack === 0}
              aria-label={t("screenTime.nextDay")}
              title={t("screenTime.nextDay")}
              onClick={() => setDaysBack((d) => Math.max(0, d - 1))}
            >
              <ChevronRight size={14} className="rtl-flip" />
            </button>
          </div>
          <span className="tabular-nums lb-muted">{popData ? formatDuration(popData.totalSeconds) : "–"}</span>
        </div>
        {/* Whole day, hour by hour. */}
        <div data-testid="screen-time-hours" className="mb-1 flex h-[44px] items-end gap-[2px]">
          {popHourly.map((v, h) => (
            <div
              key={h}
              className="flex-1 rounded-[2px]"
              title={`${h}${hourSuffix} · ${formatDuration(v)}`}
              style={{ height: `${Math.max(5, (v / popMax) * 100)}%`, background: daysBack === 0 && h === currentHour ? "var(--lb-accent)" : v > 0 ? "var(--lb-muted)" : "var(--lb-track)", opacity: v > 0 ? 1 : 0.6 }}
            />
          ))}
        </div>
        <div className="mb-2 flex justify-between lb-faint tabular-nums" style={{ fontSize: "calc(var(--lb-small) - 1px)" }}>
          <span>0{hourSuffix}</span>
          <span>12{hourSuffix}</span>
          <span>23{hourSuffix}</span>
        </div>
        {popData && popData.topApps.length > 0 ? (
          <div className="flex flex-col gap-1.5">
            {popData.topApps.map((a) => (
              <div key={`${a.app}-${a.domain ?? ""}`} className="flex flex-col gap-0.5">
                <div className="flex justify-between gap-2">
                  <span className="truncate">{a.domain ?? a.app}</span>
                  <span className="shrink-0 tabular-nums lb-muted">{formatDuration(a.seconds)}</span>
                </div>
                <div className="h-[3px] rounded-full" style={{ background: "var(--lb-track)" }}>
                  <div className="h-full rounded-full" style={{ width: `${(a.seconds / topMax) * 100}%`, background: "var(--lb-accent)" }} />
                </div>
              </div>
            ))}
          </div>
        ) : (
          <div className="lb-muted">{t("screenTime.empty")}</div>
        )}
        <div className="mt-2 lb-faint" style={{ fontSize: "var(--lb-small)" }}>
          {t("screenTime.local")}
        </div>
      </Popover>
    </>
  );
}
