// The Windows button at the far left of the dock, right against the app icons.
// The Start menu body, WinX list, Wi-Fi/Bluetooth panels, and live glass backdrop live in
// `SystemMenuContent.tsx` and are lazy-loaded only when the user actually opens the menu.

import { ImagePlus, RotateCcw } from "lucide-react";
import { lazy, Suspense, useEffect, useRef, useState, type CSSProperties, type PointerEvent as ReactPointerEvent } from "react";
import { convertFileSrc } from "@tauri-apps/api/core";
import { ContextMenu, type MenuItem } from "./ContextMenu";
import { Popover } from "./ui";
import { useI18n } from "../i18n";
import { patchSettings, useSettings } from "../lib/hooks";
import { acquireWinKey, errorMessage, ipc, isExtraDock, subscribe } from "../lib/ipc";
import { pushDragCapture } from "../lib/hitRegions";
import { useHub } from "../engine/DataHub";
import { clamp } from "../lib/format";
import { APP_ICON_THEMES, appCapsuleUrl, appIconUrl, ICON_TILE_BACKGROUND, THEMES } from "../engine/ThemeEngine";
import type { ThemeId } from "../types/lucent";

const SystemMenuPopoverContent = lazy(() => import("./SystemMenuContent"));
const StillFrame = lazy(() => import("../widgets/MediaFrameWidget").then((m) => ({ default: m.StillFrame })));

const RADIUS = 24;
const PAD = 14;
const MENU_WIDTH = 540;
const EXTENSIONS: Record<string, string> = { "image/gif": "gif", "image/png": "png", "image/jpeg": "jpg", "image/webp": "webp" };
const mayAnimate = (url: string) => /\.(gif|webp)(?:$|[?#])/i.test(url);

const SURFACE: CSSProperties = {
  borderRadius: RADIUS,
  padding: PAD,
  background: "var(--lb-menu)",
  border: "1px solid rgb(255 255 255 / 0.14)",
  boxShadow: "inset 0 1px 0 rgb(255 255 255 / 0.16), inset 0 0 0 1px rgb(255 255 255 / 0.03), var(--lb-shadow)",
  backdropFilter: "blur(30px) saturate(170%)",
  WebkitBackdropFilter: "blur(30px) saturate(170%)",
};

/** Lucent "Liquid-Glass Capsule" mark (same design as the app icon, public/favicon.svg): one floating
 *  horizontal glass pill with a bright top rim, a soft inner highlight and a faint warm prism along its lower
 *  edge. Follows the text color, so it turns graphite on the light theme. */
export function BrandGlyph() {
  return (
    <svg viewBox="0 0 24 12" aria-hidden style={{ width: "70%", height: "auto", overflow: "visible" }}>
      <defs>
        <linearGradient id="lb-cap-body" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" style={{ stopColor: "var(--lb-text)", stopOpacity: 0.24 }} />
          <stop offset="100%" style={{ stopColor: "var(--lb-text)", stopOpacity: 0.07 }} />
        </linearGradient>
        <linearGradient id="lb-cap-rim" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" style={{ stopColor: "var(--lb-text)", stopOpacity: 0.95 }} />
          <stop offset="55%" style={{ stopColor: "var(--lb-text)", stopOpacity: 0.32 }} />
          <stop offset="100%" style={{ stopColor: "var(--lb-text)", stopOpacity: 0.6 }} />
        </linearGradient>
        <linearGradient id="lb-cap-prism" x1="0" y1="0" x2="1" y2="0">
          <stop offset="15%" stopColor="#ffb86b" stopOpacity="0" />
          <stop offset="50%" stopColor="#ffd9a0" stopOpacity="0.85" />
          <stop offset="85%" stopColor="#9fdcff" stopOpacity="0" />
        </linearGradient>
      </defs>
      <rect x="0.6" y="0.6" width="22.8" height="10.8" rx="5.4" fill="url(#lb-cap-body)" stroke="url(#lb-cap-rim)" strokeWidth="1.1" />
      <rect x="3" y="2.3" width="18" height="3.6" rx="1.8" fill="#fff" fillOpacity="0.26" />
      <path d="M6.5 11.15H17.5" stroke="url(#lb-cap-prism)" strokeWidth="0.9" strokeLinecap="round" />
    </svg>
  );
}

/** Natural width / height of `url` (null until loaded, or with no url); the decoded picture is dropped at once. */
export function WindowsButton() {
  const { t } = useI18n();
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLButtonElement | null>(null);
  const settings = useSettings();
  const glass = settings ? (THEMES[settings.theme]?.usesGlassShader ?? false) && !settings.clearMode : false;
  const winKey = settings?.winKeyMenu === true && !isExtraDock;
  useEffect(() => (winKey ? acquireWinKey() : undefined), [winKey]);
  useEffect(
    () =>
      winKey
        ? subscribe("winkey:press", () =>
            setOpen((was) => {
              if (was) void ipc.restoreLastForeground().catch(() => undefined);
              return !was;
            }),
          )
        : undefined,
    [winKey],
  );

  const [menu, setMenu] = useState<{ x: number; y: number } | null>(null);
  const [hover, setHover] = useState(false);
  const fileRef = useRef<HTMLInputElement | null>(null);
  const position = useHub((s) => s.position);
  const hidden = useHub((s) => s.fullscreen);
  const image = settings?.startButtonImagePath ?? null;
  const url = image ? convertFileSrc(image, "wgmedia") : null;
  const sideDock = position === "left" || position === "right";
  const iconTheme = APP_ICON_THEMES.includes(settings?.theme as ThemeId) ? settings?.theme : null;
  const shown = url ?? (iconTheme ? appIconUrl(iconTheme) : null);
  const fit = settings?.startButtonFit === "contain" ? "contain" : "cover";
  const iconTile = {
    background: ICON_TILE_BACKGROUND,
    borderColor: "transparent",
    boxShadow: "none",
    borderRadius: "calc((var(--lb-height) - 2 * var(--lb-padding) - 2px) * 0.22)",
  };
  const [dragRatio, setDragRatio] = useState<number | null>(null);
  const ratio = sideDock ? 1 : (dragRatio ?? clamp(settings?.startButtonWidth ?? 1, 1, 4));
  const startDrag = (e: ReactPointerEvent<HTMLSpanElement>) => {
    e.preventDefault();
    e.stopPropagation();
    const handle = e.currentTarget;
    handle.setPointerCapture(e.pointerId);
    const tile = (ref.current?.getBoundingClientRect().width ?? 1) / ratio;
    const x0 = e.clientX;
    const dir = document.dir === "rtl" ? -1 : 1;
    let last = ratio;
    let ended = false;
    let releaseCapture: (() => void) | null = null;
    const move = (ev: PointerEvent) => {
      last = Math.round(clamp(ratio + (dir * (ev.clientX - x0)) / tile, 1, 4) * 20) / 20;
      setDragRatio(last);
    };
    const up = () => {
      if (ended) return;
      ended = true;
      handle.removeEventListener("pointermove", move);
      handle.removeEventListener("pointerup", up);
      handle.removeEventListener("pointercancel", up);
      releaseCapture?.();
      void patchSettings((s) => ({ ...s, startButtonWidth: last })).finally(() => setDragRatio(null));
    };
    releaseCapture = pushDragCapture(up);
    handle.addEventListener("pointermove", move);
    handle.addEventListener("pointerup", up);
    handle.addEventListener("pointercancel", up);
  };
  const eco = settings?.ecoMode === true;

  const fail = (message: string) =>
    void ipc.pushToast({ id: "start-button-image", kind: "system", title: t("startbtn.change"), subtitle: message }).catch(() => undefined);
  const upload = async (file: File) => {
    const ext = EXTENSIONS[file.type];
    if (!ext) return fail(t("frame.badType"));
    try {
      const name = await ipc.mediaFrameSave(new Uint8Array(await file.arrayBuffer()), ext, image);
      await patchSettings((s) => ({ ...s, startButtonImagePath: name }));
    } catch (e) {
      fail(errorMessage(e));
    }
  };
  const reset = () => {
    if (image) void ipc.mediaFrameDelete(image).catch(() => undefined);
    void patchSettings((s) => ({ ...s, startButtonImagePath: null }));
  };
  const menuItems: MenuItem[] = [
    { id: "image", label: t("startbtn.change"), icon: ImagePlus, onSelect: () => fileRef.current?.click() },
    { id: "cover", label: t("frame.cover"), checked: shown !== null && fit === "cover", disabled: !shown, separatorBefore: true, onSelect: () => void patchSettings((s) => ({ ...s, startButtonFit: "cover" })) },
    { id: "contain", label: t("frame.contain"), checked: shown !== null && fit === "contain", disabled: !shown, onSelect: () => void patchSettings((s) => ({ ...s, startButtonFit: "contain" })) },
    ...(url ? [{ id: "reset", label: t("startbtn.reset"), icon: RotateCcw, separatorBefore: true, onSelect: reset }] : []),
  ];

  return (
    <>
      <button
        ref={ref}
        data-testid="windows-button"
        data-no-drag
        className={`lb-winbtn lb-focus flex shrink-0 items-center justify-center${shown ? " overflow-hidden" : ""}`}
        style={{ ...(ratio !== 1 ? { width: `calc((var(--lb-height) - 2 * var(--lb-padding) - 2px) * ${ratio})` } : null), ...(shown && !url ? iconTile : null) }}
        title={t("sysmenu.button")}
        aria-label={t("sysmenu.button")}
        aria-haspopup="dialog"
        aria-expanded={open}
        onClick={() => setOpen((o) => !o)}
        onContextMenu={(e) => {
          e.preventDefault();
          e.stopPropagation();
          setMenu({ x: e.clientX, y: e.clientY });
        }}
        onPointerEnter={() => setHover(true)}
        onPointerLeave={() => setHover(false)}
      >
        {!shown ? (
          <span className="flex aspect-square h-full shrink-0 items-center justify-center">
            <BrandGlyph />
          </span>
        ) : !url ? (
          <img src={appCapsuleUrl(iconTheme ?? undefined)} alt="" draggable={false} className="aspect-square h-full shrink-0" />
        ) : hidden ? null : eco && !hover && mayAnimate(shown) ? (
          <Suspense fallback={null}>
            <StillFrame url={shown} fit={fit} ratio={ratio} />
          </Suspense>
        ) : (
          <img src={shown} alt="" draggable={false} className="absolute inset-0 h-full w-full" style={{ objectFit: fit, padding: fit === "contain" ? 3 : 0 }} />
        )}
        {!sideDock && <span aria-hidden className="lb-winbtn-grip" onPointerDown={startDrag} onClick={(e) => e.stopPropagation()} />}
      </button>
      <input
        ref={fileRef}
        type="file"
        accept="image/gif,image/png,image/jpeg,image/webp"
        className="hidden"
        onChange={(e) => {
          const file = e.target.files?.[0];
          e.target.value = "";
          if (file) void upload(file);
        }}
      />
      {menu && <ContextMenu x={menu.x} y={menu.y} items={menuItems} preferUp={position === "bottom"} onClose={() => setMenu(null)} />}
      <Popover
        anchor={ref}
        open={open}
        onClose={(reason) => {
          setOpen(false);
          // Only restore previous app focus on explicit Escape dismissal — clicking another dock
          // widget or another desktop app must keep focus where the user just clicked.
          if (reason === "escape") void ipc.restoreLastForeground().catch(() => undefined);
        }}
        width={MENU_WIDTH}
        surface={SURFACE}
        testId="system-menu-popover"
      >
        <Suspense fallback={null}>
          <SystemMenuPopoverContent glass={glass} onClose={() => setOpen(false)} />
        </Suspense>
      </Popover>
    </>
  );
}
