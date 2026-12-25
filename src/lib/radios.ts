// Radio states from telemetry with optimistic toggling (Quick Toggles widget + Windows-button menu).
// Lives in its own module so SystemMenuContent and SystemWidgets share it with zero circular imports.

import { useEffect, useState } from "react";
import { useI18n } from "../i18n";
import { usePreview, useTelemetry } from "./hooks";
import { errorMessage, ipc, TELEMETRY_CAPS } from "./ipc";

export type RadioKey = "wifi" | "bluetooth" | "hotspot";

export function useRadios() {
  const telemetry = useTelemetry(TELEMETRY_CAPS.RADIOS | TELEMETRY_CAPS.NET);
  const { t } = useI18n();
  const preview = usePreview();
  const [busy, setBusy] = useState<string | null>(null);
  // Positions set by a click, held until a sample agrees: the backend re-reads radios only every 15th
  // sample, so a fixed 3 s hold bounced the switch back to the old state.
  const [optimistic, setOptimistic] = useState<Partial<Record<RadioKey, { on: boolean; at: number }>>>({});
  const last = telemetry[telemetry.length - 1];
  const radios = last?.radios ?? { wifi: null, bluetooth: null, hotspot: null };

  const state = (key: RadioKey) => optimistic[key]?.on ?? radios[key];
  const release = (keys: RadioKey[]) =>
    setOptimistic((o) => {
      const copy = { ...o };
      keys.forEach((k) => delete copy[k]);
      return copy;
    });

  // Telemetry is the source of truth again once it agrees, or after 15 s (Windows ignored the change).
  useEffect(() => {
    const settled = (Object.keys(optimistic) as RadioKey[]).filter(
      (k) => radios[k] === optimistic[k]?.on || Date.now() - (optimistic[k]?.at ?? 0) > 15_000,
    );
    if (settled.length > 0) release(settled);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `radios` is derived from `last`
  }, [last, optimistic]);

  const toggle = async (key: RadioKey) => {
    if (preview) return;
    const next = !state(key);
    setBusy(key);
    setOptimistic((o) => ({ ...o, [key]: { on: next, at: Date.now() } }));
    try {
      if (key === "hotspot") await ipc.setHotspot(next);
      else await ipc.setRadio(key, next);
    } catch (err) {
      release([key]);
      void ipc.pushToast({
        id: `toggle-${key}`,
        kind: "system",
        title: t("toggle.failed", { label: t(`toggle.${key}`) }),
        subtitle: errorMessage(err),
      });
    } finally {
      setBusy(null);
    }
  };

  return { state, toggle, busy, last };
}
