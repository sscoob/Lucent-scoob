// Window router: ?window=dock | toast | picker | settings | setup
// `dock` lives for the whole session; `toast` (first toast .. last fade), `picker`, `settings` and `setup` are created on demand
// by the backend and destroyed when closed (see window_manager::open_modal).

import { lazy, Suspense, useEffect } from "react";
import { startHub, useHub } from "./engine/DataHub";
import { applyTheme } from "./engine/ThemeEngine";
import { I18nProvider, normalizeLang } from "./i18n";
import { isMiniPlayerDetached } from "./lib/miniPlayer";
import { broadcast, ipc, isExtraDock, subscribe } from "./lib/ipc";
import { installTooltips } from "./lib/tooltips";
import { installActivityTrail, installErrorReporter } from "./lib/reportErrors";

// One chunk per window: each WebView2 renderer parses and keeps only the code it shows (the toast
// window no longer carries Settings, the widget registry or the motion studio).
const DockContainer = lazy(() => import("./components/DockContainer").then((m) => ({ default: m.DockContainer })));
const MiniPlayer = lazy(() => import("./widgets/MediaController").then((m) => ({ default: m.MiniPlayer })));
const MotionVideoStudio = lazy(() => import("./components/MotionVideoStudio").then((m) => ({ default: m.MotionVideoStudio })));
const SettingsModal = lazy(() => import("./components/SettingsModal").then((m) => ({ default: m.SettingsModal })));
const SetupWizard = lazy(() => import("./components/SetupWizard").then((m) => ({ default: m.SetupWizard })));
const ToastOverlay = lazy(() => import("./components/ToastOverlay").then((m) => ({ default: m.ToastOverlay })));
const WidgetPickerModal = lazy(() => import("./components/WidgetPickerModal").then((m) => ({ default: m.WidgetPickerModal })));

export type WindowKind = "dock" | "toast" | "picker" | "settings" | "setup" | "mini-player" | "motion";

export function currentWindow(): WindowKind {
  const w = new URLSearchParams(window.location.search).get("window");
  if (w?.startsWith("motio")) return "motion";
  if (w === "toast" || w === "picker" || w === "settings" || w === "setup" || w === "mini-player" || w === "motion") return w;
  const isTauri = typeof window !== "undefined" && ("__TAURI_INTERNALS__" in window || "__TAURI__" in window);
  if (!isTauri && w !== "dock") return "motion";
  return "dock";
}

function useThemeSync(): void {
  const theme = useHub((s) => s.settings?.theme);
  const size = useHub((s) => s.settings?.size);
  const accent = useHub((s) => s.settings?.accent);
  const ecoMode = useHub((s) => s.settings?.ecoMode);
  useEffect(() => {
    if (theme && size && accent !== undefined) applyTheme(theme, size, accent);
    // « Mode économie »: CSS holds looping decorations still (index.css `html[data-eco]`).
    if (ecoMode !== undefined) document.documentElement.dataset.eco = String(ecoMode);
  }, [theme, size, accent, ecoMode]);
}

function DockWindow() {
  // First launch: the Setup Wizard opens once settings say it was never finished.
  const needsSetup = useHub((s) => !isExtraDock && s.settings?.hasCompletedSetup === false);
  // « CSS personnalisé » (#15): the user's own rules, after every built-in style so they win at equal specificity.
  const customCss = useHub((s) => s.settings?.customCss ?? "");
  useEffect(() => {
    let style = document.getElementById("lucent-custom-css");
    if (!customCss) return void style?.remove();
    if (!style) {
      style = document.createElement("style");
      style.id = "lucent-custom-css";
      document.head.appendChild(style);
    }
    style.textContent = customCss;
  }, [customCss]);
  useEffect(() => {
    if (needsSetup) void ipc.openWindow("setup").catch(() => undefined);
  }, [needsSetup]);
  // The music player was left detached last session: bring its floating window back.
  useEffect(() => {
    if (!isExtraDock && isMiniPlayerDetached()) void ipc.openWindow("mini-player").catch(() => undefined);
  }, []);
  useEffect(() => {
    const stopHub = startHub({ calendarTicks: !isExtraDock });
    if (isExtraDock) return stopHub;
    let disposed = false;
    let stopEngine: (() => void) | null = null;
    let offTest: (() => void) | null = null;
    let offReset: (() => void) | null = null;
    void import("./engine/AutomationEngine")
      .then(({ AutomationEngine }) => {
        if (disposed) return;
        stopEngine = AutomationEngine.start();
        offTest = subscribe("automation:test", ({ rule }) => {
          const result = AutomationEngine.test(rule);
          void broadcast("automation:test-result", { rule, ...result });
        });
        offReset = subscribe("automation:reset", () => AutomationEngine.resetHistory());
      })
      .catch(() => undefined);
    return () => {
      disposed = true;
      offTest?.();
      offReset?.();
      stopEngine?.();
      stopHub();
    };
  }, []);
  return <DockContainer />;
}

function PlainWindow(props: {
  children: React.ReactNode;
  providers?: boolean;
  media?: boolean;
  telemetry?: boolean;
}) {
  const { providers, media, telemetry, children } = props;
  useEffect(() => startHub({ providers, media, telemetry }), [providers, media, telemetry]);
  return <>{children}</>;
}

function WindowContent({ kind }: { kind: WindowKind }) {
  switch (kind) {
    case "toast":
      return (
        <PlainWindow providers={false} media={false} telemetry={false}>
          <ToastOverlay />
        </PlainWindow>
      );
    case "picker":
      return (
        <PlainWindow providers={false} media={false} telemetry={false}>
          <WidgetPickerModal />
        </PlainWindow>
      );
    case "settings":
      return (
        <PlainWindow telemetry={false}>
          <SettingsModal />
        </PlainWindow>
      );
    case "setup":
      return (
        <PlainWindow providers={false} media={false} telemetry={false}>
          <SetupWizard />
        </PlainWindow>
      );
    case "mini-player":
      return (
        <PlainWindow providers={false} telemetry={false}>
          <MiniPlayer />
        </PlainWindow>
      );
    case "motion":
      return <MotionVideoStudio />;
    default:
      return <DockWindow />;
  }
}

export default function App() {
  useThemeSync();
  const language = useHub((s) => s.settings?.language);
  const kind = currentWindow();
  useEffect(() => {
    document.documentElement.dataset.window = kind;
    // The backend keeps dock/toast hidden until the page is up (a cold WebView2 at boot would show
    // opaque rectangles). Not rAF: a hidden webview never draws a frame.
    if (kind === "dock" || kind === "toast") void ipc.overlayReady().catch(() => {});
    // Native context menu would look foreign in every lucent window.
    const block = (e: MouseEvent) => {
      if (!(e.target as HTMLElement).closest("input, textarea")) e.preventDefault();
    };
    window.addEventListener("contextmenu", block);
    // Overlays: Lucent's own hover label instead of WebView2's tooltip window (#32).
    const stopTips = kind === "dock" || kind === "toast" ? installTooltips() : undefined;
    const stopErrors = installErrorReporter();
    const stopTrail = kind === "dock" ? installActivityTrail() : undefined;
    return () => {
      window.removeEventListener("contextmenu", block);
      stopTips?.();
      stopErrors();
      stopTrail?.();
    };
  }, [kind]);

  // French until settings arrive (it is the first-launch default); switches live afterwards.
  return (
    <I18nProvider lang={normalizeLang(language)}>
      <Suspense fallback={null}>
        <WindowContent kind={kind} />
      </Suspense>
    </I18nProvider>
  );
}
