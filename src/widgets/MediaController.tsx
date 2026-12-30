// Windows SMTC "Now Playing": album art, two-line metadata, prev / play-pause / next.
// Liner (tryliner.fun) is prioritized by the backend; when it is the source the card shows a
// subtle "Liner" pill and the artwork focuses the player window (or launches it).
// With artwork the cover fills the whole tile edge to edge (iOS Now Playing): a 350 ms crossfade +
// zoom between tracks, a multi-stop scrim and text shadows keep the controls readable on any cover.
// A seek bar runs along the bottom edge (2x1 / 3x1, players that report a timeline), and the wheel
// over the tile sets the playing app's own volume (its session in the per-app mixer).

import { LogicalSize, PhysicalPosition } from "@tauri-apps/api/dpi";
import { availableMonitors, getCurrentWindow, monitorFromPoint } from "@tauri-apps/api/window";
import { Music, Pause, PictureInPicture2, Play, SkipBack, SkipForward, X } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { Popover, WidgetCard } from "../components/ui";
import { getHub, useHub } from "../engine/DataHub";
import { useI18n } from "../i18n";
import { clamp, formatClock } from "../lib/format";
import { broadcast, errorMessage, ipc, subscribe } from "../lib/ipc";
import { pushDragCapture } from "../lib/hitRegions";
import { POSITION_KEY, isMiniPlayerDetached, useDetached } from "../lib/miniPlayer";
import { coverKey, useAmbientColors } from "../lib/useAmbient";
import { useMedia, usePreview } from "../lib/hooks";
import type { AppAudio, MediaState, WidgetProps } from "../types/lucent";
import { wheelStep } from "./VolumeWidget";
import { exeKey, seekTarget } from "../lib/dockApps";

export { forgetMiniPlayerSpot, isMiniPlayerDetached, setMiniPlayerSpot } from "../lib/miniPlayer";

/** Logical size of the floating player, the same as `modal_spec("mini-player")` in window_manager.rs. */
const MINI_W = 330;
const MINI_H = 60;

/** `?window=mini-player`: a compact dark pill (cover, title, prev / play / next), floating on the desktop.
 * Drag anywhere but the buttons; the X on hover or a double-click puts it back in the dock. */
export function MiniPlayer() {
  const { t } = useI18n();
  const media = useMedia();
  const [, setDetached] = useDetached();
  // Hoisted (function declaration) so the drop listener above can call it.
  function attach() {
    setDetached(false);
    void ipc.closeWindow("mini-player").catch(() => undefined);
  }
  useEffect(() => {
    // Put back on the bar before this page was up.
    if (!isMiniPlayerDetached()) {
      attach();
      return;
    }
    const win = getCurrentWindow();
    // Moves until the restored spot is applied are ours, not a drop by the user.
    let restoring = false;
    let restoreTimer = 0;
    const restore = () => {
      const saved = localStorage.getItem(POSITION_KEY);
      restoring = true;
      window.clearTimeout(restoreTimer);
      restoreTimer = window.setTimeout(() => (restoring = false), 800);
      if (!saved) return;
      const { x, y } = JSON.parse(saved) as { x: number; y: number };
      // A spot on a screen that is gone (unplugged, resolution change) would open it off-screen: keep the default.
      void availableMonitors()
        .then(async (screens) => {
          const visible = screens.some((m) => x + MINI_W / 2 >= m.position.x && y >= m.position.y && x < m.position.x + m.size.width && y < m.position.y + m.size.height);
          if (!visible) return;
          await win.setPosition(new PhysicalPosition(x, y));
          await settle(x, y, false);
        })
        .catch(() => undefined);
    };
    // Once it rests (no move for 350 ms): give it back its own size (crossing to a screen with another scale
    // rescaled it and cut the pill down to its bottom edge), keep it whole on the screen it landed on, then tell
    // the dock where it landed: dropped on the bar, it goes back in.
    const settle = async (x: number, y: number, dropped = true) => {
      // Resting with the button still down: the drag goes on.
      if (await ipc.primaryButtonDown().catch(() => false)) {
        window.clearTimeout(rest);
        rest = window.setTimeout(() => void win.outerPosition().then((p) => settle(p.x, p.y, dropped)), 150);
        return;
      }
      await win.setSize(new LogicalSize(MINI_W, MINI_H)).catch(() => undefined);
      const size = await win.outerSize();
      const screen = await monitorFromPoint(x + size.width / 2, y + size.height / 2).catch(() => null);
      if (screen) {
        const { position: p, size: s } = screen.workArea;
        const nx = clamp(x, p.x, p.x + s.width - size.width);
        const ny = clamp(y, p.y, p.y + s.height - size.height);
        if (nx !== x || ny !== y) {
          restoring = true; // our own correction, not a new drop
          await win.setPosition(new PhysicalPosition(nx, ny)).catch(() => undefined);
          window.setTimeout(() => (restoring = false), 400);
          x = nx;
          y = ny;
        }
      }
      if (dropped) void broadcast("miniplayer:dropped", { x, y, width: size.width, height: size.height });
    };
    let rest = 0;
    const off = win.onMoved(({ payload }) => {
      localStorage.setItem(POSITION_KEY, JSON.stringify({ x: payload.x, y: payload.y }));
      window.clearTimeout(rest);
      if (restoring) return;
      rest = window.setTimeout(() => void settle(payload.x, payload.y), 350);
    });
    // Pulled out of the bar with the button still down: the backend moves the window, the dock says where it ends.
    void ipc
      .primaryButtonDown()
      .catch(() => false)
      .then((down) => !down && restore());
    const offPlace = subscribe("miniplayer:place", restore);
    void broadcast("miniplayer:ready", null);
    // Dropped on the bar: forget the spot (it is in the drop zone), so the next detach opens centred.
    const offAttach = subscribe("miniplayer:attach", () => {
      localStorage.removeItem(POSITION_KEY);
      attach();
    });
    return () => {
      window.clearTimeout(rest);
      window.clearTimeout(restoreTimer);
      offAttach();
      offPlace();
      void off.then((f) => f());
    };
  }, []);
  const [error, setError] = useState<string | null>(null);
  const { onWheel, badge } = useSourceVolume(media, setError);
  const run = (action: "toggle" | "next" | "previous") => {
    setError(null);
    void ipc.mediaCommand(action).catch((e) => setError(errorMessage(e)));
  };
  const playing = media.status === "Playing";
  // Tinted by the cover: its blurred picture fills the pill (bright while playing, dimmed when paused) and
  // its dominant colour lights the rim.
  const [tint] = useAmbientColors(true);
  const ctrl = "lb-icon-btn relative flex shrink-0 items-center justify-center rounded-full border-none bg-transparent p-0 text-white disabled:opacity-30";
  return (
    <div
      onWheel={onWheel}
      title={error ?? (media.available ? t("media.wheelHint") : t("media.notPlaying"))}
      className="group relative flex h-[100dvh] w-full items-center gap-2.5 overflow-hidden rounded-[14px] ps-2.5 pe-3"
      style={{
        background: "rgb(22 22 26 / 0.94)",
        border: `1px solid ${tint ? `color-mix(in oklch, ${tint} 55%, transparent)` : "rgb(255 255 255 / 0.08)"}`,
        boxShadow: tint && playing ? `inset 0 0 18px color-mix(in oklch, ${tint} 35%, transparent)` : "none",
        color: "#fff",
        transition: "border-color 600ms ease, box-shadow 600ms ease",
      }}
      onDoubleClick={(e) => !(e.target as Element).closest("button, [role=slider]") && attach()}
      onMouseDown={(e) => {
        if (e.button === 0 && e.detail === 1 && !(e.target as Element).closest("button, [role=slider]")) void getCurrentWindow().startDragging();
      }}
    >
      {media.thumbnail && (
        <img
          key={coverKey(media.thumbnail)}
          src={media.thumbnail}
          alt=""
          aria-hidden
          draggable={false}
          className="pointer-events-none absolute inset-0 h-full w-full scale-150 object-cover"
          style={{ filter: "blur(22px) saturate(1.6)", opacity: playing ? 0.85 : 0.35, transition: "opacity 600ms ease" }}
        />
      )}
      {/* Keeps white text readable over any cover. */}
      <div aria-hidden className="pointer-events-none absolute inset-0" style={{ background: "linear-gradient(90deg, rgb(10 10 14 / 0.55), rgb(10 10 14 / 0.63))" }} />
      <div className="lb-art relative flex h-11 w-11 shrink-0 items-center justify-center overflow-hidden rounded-[8px]" style={{ background: "rgb(255 255 255 / 0.08)" }}>
        {media.thumbnail ? <img src={media.thumbnail} alt="" className="h-full w-full object-cover" draggable={false} /> : <Music size={18} opacity={0.6} />}
      </div>
      <div className="relative min-w-0 flex-1 leading-tight" title={media.title} style={{ textShadow: "0 1px 2px rgb(0 0 0 / 0.5)" }}>
        <div className="truncate text-[13px] font-semibold">{media.title || t("media.notPlaying")}</div>
        <div className="truncate text-[11.5px]" style={{ color: "rgb(255 255 255 / 0.82)" }}>{media.artist || sourceName(media.sourceApp)}</div>
      </div>
      {/* Transport keeps its left-to-right order in Arabic too (the icons are not mirrored). */}
      <div dir="ltr" className="me-2 flex shrink-0 items-center gap-1.5">
        <button className={`${ctrl} h-7 w-7`} disabled={!media.canPrevious} onClick={() => run("previous")} aria-label={t("common.previous")}>
          <SkipBack size={15} fill="currentColor" />
        </button>
        <button className={`${ctrl} h-9 w-9`} style={{ background: "#fff", color: "#111" }} disabled={!media.available} onClick={() => run("toggle")} aria-label={playing ? t("common.pause") : t("common.play")}>
          {playing ? <Pause size={16} fill="currentColor" /> : <Play size={16} fill="currentColor" className="translate-x-[1px]" />}
        </button>
        <button className={`${ctrl} h-7 w-7`} disabled={!media.canNext} onClick={() => run("next")} aria-label={t("common.next")}>
          <SkipForward size={15} fill="currentColor" />
        </button>
      </div>
      {media.canSeek && media.durationMs > 0 && <SeekBar key={media.title} media={media} onError={setError} />}
      <VolumeBadge badge={badge} />
      <button
        className="lb-focus absolute end-0.5 top-0.5 flex h-5 w-5 items-center justify-center rounded-full border-none p-0 opacity-0 transition-opacity group-hover:opacity-100 focus-visible:opacity-100"
        style={{ background: "rgb(255 255 255 / 0.18)", color: "#fff" }}
        onClick={attach}
        aria-label={t("media.attach")}
        title={t("media.attach")}
      >
        <X size={10} strokeWidth={2.8} />
      </button>
    </div>
  );
}

function sourceName(aumid: string): string {
  const base = (aumid.split("!").pop() ?? aumid).split(/\._crx_/i)[0];
  const name = base.replace(/\.exe$/i, "").split(/[._]/).filter(Boolean).pop() ?? "";
  return name ? name.charAt(0).toUpperCase() + name.slice(1) : "";
}

/** "Spotify.exe" / "chrome" / "MSEdge" -> "spotify" / "chrome" / "msedge". */
/** The mixer entry of the app behind the SMTC session (packaged players may not match). */
function sourceSession(apps: AppAudio[], sourceApp: string): AppAudio | undefined {
  const key = exeKey(sourceApp);
  return key ? apps.find((a) => !a.isSystem && exeKey(a.exe) === key) : undefined;
}

/** Position now: the player's last report advanced by the time spent playing since. */
function livePosition(media: MediaState, now: number): number {
  const elapsed = media.status === "Playing" && media.positionAt > 0 ? Math.max(0, now - media.positionAt) : 0;
  return Math.min(media.durationMs, media.positionMs + elapsed);
}

function SeekBar({ media, onError }: { media: MediaState; onError: (message: string) => void }) {
  const { t } = useI18n();
  const preview = usePreview();
  const hidden = useHub((s) => s.fullscreen);
  const playing = media.status === "Playing";
  const sliderRef = useRef<HTMLDivElement | null>(null);
  const fillRef = useRef<HTMLDivElement | null>(null);
  // A click shows its target at once. Expire it even when the paused clock is frozen.
  const [held, setHeld] = useState<{ ms: number; at: number; reportedAt: number } | null>(null);
  useEffect(() => {
    if (!held) return;
    const timeout = window.setTimeout(() => setHeld(null), 2500);
    return () => window.clearTimeout(timeout);
  }, [held]);
  const [hover, setHover] = useState<number | null>(null);
  const [drag, setDrag] = useState<number | null>(null);
  const releaseCapture = useRef<(() => void) | null>(null);
  useEffect(() => () => releaseCapture.current?.(), []);

  const currentPos = (now = Date.now()) => {
    const holding = held && held.reportedAt === media.positionAt && now - held.at < 2500;
    return holding
      ? Math.min(media.durationMs, held.ms + (playing ? Math.max(0, now - held.at) : 0))
      : livePosition(media, now);
  };

  // Drive the fill bar directly on its GPU-composited DOM ref (0 React renders/sec).
  // Only push ARIA value updates while focused/dragging so background playback never churns Chromium's AXTree/UIA.
  useEffect(() => {
    let lastAriaSec = -1;
    const paint = (forceAria = false) => {
      const pos = drag ?? currentPos();
      const ratio = media.durationMs > 0 ? clamp(pos / media.durationMs, 0, 1) : 0;
      if (fillRef.current) fillRef.current.style.transform = `scaleX(${ratio})`;
      const el = sliderRef.current;
      if (el && (forceAria || drag !== null || document.activeElement === el)) {
        const sec = Math.round(pos / 1000);
        if (sec !== lastAriaSec) {
          lastAriaSec = sec;
          el.setAttribute("aria-valuenow", String(sec));
          el.setAttribute("aria-valuetext", `${formatClock(pos / 1000)} / ${formatClock(media.durationMs / 1000)}`);
        }
      }
    };
    paint(true);
    if (!playing || preview || hidden || drag !== null) return;
    // Floor to 500 ms (1000 ms in eco) so the transparent dock window isn't re-composited at 10 Hz for shorts.
    const minEvery = getHub().settings?.ecoMode ? 1000 : 500;
    const everyMs = clamp(Math.round(media.durationMs / 400), minEvery, 1000);
    const timer = window.setInterval(() => paint(false), everyMs);
    return () => window.clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- `currentPos` reads media/held/playing
  }, [media, held, playing, preview, hidden, drag]);

  const initialPos = drag ?? currentPos();
  const initialLabel = `${formatClock(initialPos / 1000)} / ${formatClock(media.durationMs / 1000)}`;
  const at = (e: React.PointerEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    return seekTarget(e.clientX, rect.left, rect.width, media.durationMs);
  };
  const seek = (ms: number) => {
    const target = clamp(ms, 0, media.durationMs);
    const intent = { ms: target, at: Date.now(), reportedAt: media.positionAt };
    setHeld(intent);
    if (!preview) ipc.mediaSeek(target).catch((e) => {
      setHeld((current) => current === intent ? null : current);
      onError(errorMessage(e));
    });
  };
  return (
    <div
      ref={sliderRef}
      role="slider"
      tabIndex={0}
      aria-label={t("media.seek")}
      aria-valuemin={0}
      aria-valuemax={Math.round(media.durationMs / 1000)}
      aria-valuenow={Math.round(initialPos / 1000)}
      aria-valuetext={initialLabel}
      data-no-drag
      dir="ltr"
      className="lb-seek lb-focus"
      onClick={(e) => e.stopPropagation()}
      onPointerDown={(e) => {
        if (preview || e.button !== 0) return;
        e.stopPropagation();
        e.currentTarget.setPointerCapture(e.pointerId);
        releaseCapture.current?.();
        releaseCapture.current = pushDragCapture(() => {
          releaseCapture.current = null;
          setDrag(null);
        });
        setDrag(at(e));
      }}
      onPointerMove={(e) => {
        if (e.currentTarget.hasPointerCapture(e.pointerId)) setDrag(at(e));
        else setHover(at(e));
      }}
      onPointerLeave={() => setHover(null)}
      onLostPointerCapture={() => {
        releaseCapture.current?.();
        releaseCapture.current = null;
        setDrag(null);
        setHover(null);
      }}
      onPointerUp={(e) => {
        if (e.currentTarget.hasPointerCapture(e.pointerId)) {
          seek(at(e));
          releaseCapture.current?.();
          releaseCapture.current = null;
        }
      }}
      onKeyDown={(e) => {
        if (e.key === "Home" || e.key === "End") {
          e.preventDefault();
          return seek(e.key === "Home" ? 0 : media.durationMs);
        }
        const step = e.key === "ArrowRight" ? 1 : e.key === "ArrowLeft" ? -1 : 0;
        if (!step) return;
        e.preventDefault();
        e.stopPropagation();
        seek(currentPos() + step * 5000);
      }}
    >
      {(drag ?? hover) !== null && (
        <span className="lb-seek-time" style={{ left: "clamp(30px, " + (drag ?? hover ?? 0) / media.durationMs * 100 + "%, 100% - 30px)" }}>
          {formatClock((drag ?? hover ?? 0) / 1000)}
        </span>
      )}
      <div className="lb-seek-track">
        <div
          ref={fillRef}
          className="lb-seek-fill"
          style={{ willChange: "transform", transform: `scaleX(${media.durationMs > 0 ? clamp(initialPos / media.durationMs, 0, 1) : 0})` }}
        />
      </div>
    </div>
  );
}

/** Wheel over the tile -> the playing app's volume, with a short-lived "Spotify 45 %" badge. */
function useSourceVolume(media: MediaState, onError: (message: string) => void) {
  const preview = usePreview();
  const lastWheel = useRef(0);
  // One shared fetch: wheel notches arriving while it runs add up on the same session objects.
  const sessions = useRef<{ list: Promise<AppAudio[]>; at: number }>({ list: Promise.resolve([]), at: 0 });
  const [badge, setBadge] = useState<{ name: string; volume: number } | null>(null);
  const hideTimer = useRef<number | null>(null);
  useEffect(() => {
    setBadge(null);
    return () => {
      sessions.current = { list: Promise.resolve([]), at: 0 };
      if (hideTimer.current) window.clearTimeout(hideTimer.current);
    };
  }, [media.sourceApp]);

  const onWheel = async (e: React.WheelEvent) => {
    if (preview || !media.available || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return;
    // The dock scrolls horizontally on the wheel: this tile keeps it.
    e.stopPropagation();
    const now = performance.now();
    const step = wheelStep(e.deltaY, now - lastWheel.current);
    lastWheel.current = now;
    if (!step) return;
    if (Date.now() - sessions.current.at > 2000) {
      sessions.current = { list: ipc.getAudioSessions().catch(() => []), at: Date.now() };
    }
    const request = sessions.current;
    const app = sourceSession(await request.list, media.sourceApp);
    if (request !== sessions.current) return;
    if (!app) return;
    // Never unmute at the old loud volume on a downward wheel scroll; scrolling up steps cleanly from 0.
    if (app.muted && step < 0) return;
    const base = app.muted ? 0 : app.volume;
    app.volume = clamp(base + step, 0, 100);
    if (app.muted && step > 0) app.muted = false;
    setBadge({ name: app.name || exeKey(app.exe), volume: app.volume });
    if (hideTimer.current) window.clearTimeout(hideTimer.current);
    hideTimer.current = window.setTimeout(() => setBadge(null), 1200);
    ipc.setAppVolume(app.pid, app.volume).catch((err) => onError(errorMessage(err)));
  };
  return { onWheel, badge };
}

function VolumeBadge({ badge }: { badge: { name: string; volume: number } | null }) {
  if (!badge) return null;
  return (
    <div aria-live="polite" className="lb-media-volume pointer-events-none">
      <span className="truncate">{badge.name}</span>
      <span className="tabular-nums">{badge.volume}%</span>
    </div>
  );
}

function LinerPill() {
  return (
    <span
      data-testid="liner-pill"
      className="shrink-0 rounded-full px-1.5 font-semibold uppercase tracking-wide"
      style={{
        fontSize: "calc(var(--lb-small) - 2px)",
        lineHeight: "1.55",
        color: "var(--lb-text)",
        background: "color-mix(in srgb, var(--lb-accent) 30%, transparent)",
        boxShadow: "inset 0 0 0 1px color-mix(in srgb, var(--lb-accent) 55%, transparent)",
      }}
    >
      Liner
    </span>
  );
}

/** Full-bleed artwork: each new cover crossfades in over the previous one, which is then dropped.
 *  When hidden (CSS animations paused), swap straight to the new cover so the old bitmap isn't retained. */
function CoverArt({ src }: { src: string }) {
  const hidden = useHub((s) => s.fullscreen);
  const [layers, setLayers] = useState([{ src, key: 0 }]);
  useEffect(() => {
    setLayers((l) => {
      const top = l[l.length - 1];
      if (top.src === src) return l.length > 1 && hidden ? [top] : l;
      return hidden ? [{ src, key: top.key + 1 }] : [top, { src, key: top.key + 1 }];
    });
  }, [src, hidden]);
  return layers.map((layer, i) => (
    <img
      key={layer.key}
      src={layer.src}
      alt=""
      draggable={false}
      className="lb-cover"
      onAnimationEnd={i > 0 ? () => setLayers([layer]) : undefined}
    />
  ));
}

export function MediaController({ span }: WidgetProps) {
  const media = useMedia();
  const preview = usePreview();
  const { t } = useI18n();
  const [error, setError] = useState<string | null>(null);
  const { onWheel, badge } = useSourceVolume(media, setError);
  const playing = media.status === "Playing";
  const idle = !media.available || !media.title;
  // Idle: the artwork launches Liner. Playing: a click on the tile opens the large-cover flyout.
  const artOpensLiner = !preview && idle;
  const cardRef = useRef<HTMLDivElement | null>(null);
  const [open, setOpen] = useState(false);
  useEffect(() => {
    if (idle) setOpen(false);
  }, [idle]);
  const toggle = preview ? undefined : () => setOpen((o) => !o);
  const [detached, setDetached] = useDetached();
  const detach = (openWindow = true) => {
    setOpen(false);
    setDetached(true);
    if (!openWindow) return;
    void ipc.openWindow("mini-player").catch((e) => {
      setDetached(false);
      setError(errorMessage(e));
    });
  };
  // Pulled out of the bar (DockContainer « tear » drag): only the originating dock opens the window.
  const detachRef = useRef(detach);
  detachRef.current = detach;
  useEffect(
    () =>
      preview
        ? undefined
        : subscribe("miniplayer:detach", (source) => {
            const own = !source || source === getCurrentWindow().label;
            detachRef.current(own);
          }),
    [preview],
  );
  // Let go over the bar before the player's page was up: the tile comes back by itself.
  useEffect(() => (preview ? undefined : subscribe("miniplayer:attach", () => setDetached(false))), [preview]);

  const run = (action: "toggle" | "next" | "previous") => {
    if (preview) return;
    setError(null);
    ipc.mediaCommand(action).catch((e) => setError(errorMessage(e)));
  };

  const openLiner = () => {
    setError(null);
    // "Liner is not installed" is expected for people who use another player: stay quiet.
    ipc.mediaOpenSource().catch((e) => media.isLiner && setError(errorMessage(e)));
  };

  const artInner = media.thumbnail ? (
    <img src={media.thumbnail} alt="" className="h-full w-full object-cover" draggable={false} />
  ) : (
    <Music size={16} className="lb-muted" />
  );
  const artClass = "lb-art flex aspect-square h-[calc(100%-8px)] shrink-0 items-center justify-center overflow-hidden rounded-[9px] border-none p-0";
  const art = artOpensLiner ? (
    <button
      data-no-drag
      className={`${artClass} lb-focus`}
      style={{ background: "var(--lb-card-hover)" }}
      title={media.isLiner ? t("media.showLiner") : t("media.openLiner")}
      aria-label={media.isLiner ? t("media.showLiner") : t("media.openLiner")}
      onClick={(e) => {
        e.stopPropagation();
        openLiner();
      }}
    >
      {artInner}
    </button>
  ) : (
    <div className={artClass} style={{ background: "var(--lb-card-hover)" }}>
      {artInner}
    </div>
  );

  // Detached: the tile lives in its floating window, not in the dock.
  if (detached) return null;

  if (idle) {
    return (
      <WidgetCard span={span} padded={false} className="ps-1 pe-2">
        <div className="flex h-full w-full items-center gap-2">
          {art}
          <div className="min-w-0 flex-1 leading-tight">
            <div className="truncate font-semibold">{t("media.notPlaying")}</div>
            {span !== "1x1" && (
              <div className="truncate lb-muted" style={{ fontSize: "var(--lb-small)" }}>
                {t("media.hint")}
              </div>
            )}
          </div>
        </div>
      </WidgetCard>
    );
  }

  const playButton = (
    <button
      className="lb-icon-btn pointer-events-auto shrink-0"
      style={{ width: 28, height: 28, background: "var(--lb-accent)", color: "#fff" }}
      onClick={(e) => {
        e.stopPropagation();
        run("toggle");
      }}
      aria-label={playing ? t("common.pause") : t("common.play")}
    >
      {playing ? <Pause size={13} fill="currentColor" /> : <Play size={13} fill="currentColor" className="translate-x-[1px]" />}
    </button>
  );

  const secondLine = media.artist || sourceName(media.sourceApp);
  const state = playing ? t("media.playing") : t("media.paused");
  // Transport keeps its left-to-right order in Arabic too (the icons are not mirrored).
  const transport = (
    <div dir="ltr" className="flex shrink-0 items-center gap-2">
      {span !== "1x1" && (
        <button
          className="lb-icon-btn pointer-events-auto h-6 w-6 shrink-0"
          disabled={!media.canPrevious}
          onClick={(e) => {
            e.stopPropagation();
            run("previous");
          }}
          aria-label={t("common.previous")}
        >
          <SkipBack size={13} fill="currentColor" />
        </button>
      )}
      {playButton}
      {span !== "1x1" && (
        <button
          className="lb-icon-btn pointer-events-auto h-6 w-6 shrink-0"
          disabled={!media.canNext}
          onClick={(e) => {
            e.stopPropagation();
            run("next");
          }}
          aria-label={t("common.next")}
        >
          <SkipForward size={13} fill="currentColor" />
        </button>
      )}
    </div>
  );
  const meta = (
    <div className="min-w-0 flex-1 leading-tight">
      <div className="truncate font-semibold">{media.title}</div>
      <div className="flex min-w-0 items-center gap-1" style={{ fontSize: "var(--lb-small)" }}>
        <span className="truncate lb-muted">{secondLine}</span>
        {media.isLiner && span !== "1x1" && <LinerPill />}
      </div>
    </div>
  );

  const canSeekBar = media.canSeek && media.durationMs > 0;
  const seekBar = span !== "1x1" && canSeekBar && <SeekBar key={media.sourceApp + media.title} media={media} onError={setError} />;
  const flyoutSeekBar = canSeekBar && <SeekBar key={`flyout-${media.sourceApp}-${media.title}`} media={media} onError={setError} />;
  // The seek bar runs along the card's bottom edge: lift the centred title / artist off it (#15, compact sizes).
  const aboveSeek = seekBar ? " pb-[5px]" : "";
  const title = error ?? `${media.title} · ${secondLine} · ${state}\n${t("media.wheelHint")}`;

  const flyout = (
    <Popover anchor={cardRef} open={open} onClose={() => setOpen(false)} width={280} testId="media-flyout">
      <div className="lb-art mb-3 flex aspect-square w-full items-center justify-center overflow-hidden rounded-[12px]" style={{ background: "var(--lb-card-hover)" }}>
        {media.thumbnail ? <img src={media.thumbnail} alt="" className="h-full w-full object-cover" draggable={false} /> : <Music size={48} className="lb-muted" />}
      </div>
      <div className="truncate font-semibold" title={media.title}>{media.title}</div>
      {flyoutSeekBar && <div className="lb-player-seek relative h-5">{flyoutSeekBar}</div>}
      <div className="mb-3 truncate lb-muted" style={{ fontSize: "var(--lb-small)" }}>{secondLine}</div>
      <div dir="ltr" className="flex items-center justify-center gap-4">
        <button className="lb-icon-btn lb-focus h-9 w-9" disabled={!media.canPrevious} onClick={() => run("previous")} aria-label={t("common.previous")}>
          <SkipBack size={18} fill="currentColor" />
        </button>
        <button className="lb-icon-btn lb-focus h-11 w-11" style={{ background: "var(--lb-accent)", color: "#fff" }} onClick={() => run("toggle")} aria-label={playing ? t("common.pause") : t("common.play")}>
          {playing ? <Pause size={20} fill="currentColor" /> : <Play size={20} fill="currentColor" className="translate-x-[1px]" />}
        </button>
        <button className="lb-icon-btn lb-focus h-9 w-9" disabled={!media.canNext} onClick={() => run("next")} aria-label={t("common.next")}>
          <SkipForward size={18} fill="currentColor" />
        </button>
      </div>
      {media.isLiner && (
        <button className="lb-icon-btn lb-focus mt-3 h-8 w-full text-[12px] font-semibold" style={{ background: "var(--lb-track)" }} onClick={openLiner}>
          {t("media.showLiner")}
        </button>
      )}
      <button className="lb-icon-btn lb-focus mt-2 flex h-8 w-full items-center justify-center gap-1.5 text-[12px] font-semibold" style={{ background: "var(--lb-track)" }} onClick={() => detach(true)}>
        <PictureInPicture2 size={13} strokeWidth={2.4} /> {t("media.detach")}
      </button>
    </Popover>
  );

  if (media.thumbnail) {
    return (
      <>
      <WidgetCard span={span} title={title} onWheel={onWheel} onClick={toggle} cardRef={cardRef} padded={false} className="lb-media-cover cursor-pointer ps-3 pe-2">
        <CoverArt src={media.thumbnail} />
        <div aria-hidden className="lb-cover-scrim" />
        {artOpensLiner && (
          <button
            className="lb-cover-hit lb-focus"
            title={media.isLiner ? t("media.showLiner") : t("media.openLiner")}
            aria-label={media.isLiner ? t("media.showLiner") : t("media.openLiner")}
            onClick={(e) => {
              e.stopPropagation();
              openLiner();
            }}
          />
        )}
        {/* Clicks fall through to the artwork button except on the transport controls. */}
        <div className={`pointer-events-none relative flex h-full w-full min-w-0 items-center gap-2${aboveSeek}`}>
          {meta}
          {transport}
        </div>
        {seekBar}
        <VolumeBadge badge={badge} />
      </WidgetCard>
      {flyout}
      </>
    );
  }

  return (
    <>
    <WidgetCard span={span} title={title} onWheel={onWheel} onClick={toggle} cardRef={cardRef} padded={false} className="cursor-pointer ps-1 pe-2">
      <div className={`flex h-full w-full items-center gap-2${aboveSeek}`}>
        {art}
        {meta}
        {transport}
      </div>
      {seekBar}
      <VolumeBadge badge={badge} />
    </WidgetCard>
    {flyout}
    </>
  );
}
