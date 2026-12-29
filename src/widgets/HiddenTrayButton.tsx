// « Afficher les icônes cachées »: one rounded glass tile with a chevron (^ docked at the bottom, v at
// the top), directly left of the clock tile. The chevron opens a dark frosted card floating 10px above it
// with every notification-area app, lucent included, in a 5-column grid of crisp icons (name tooltip on
// hover). Icons the user keeps on the bar (right click, `trayPinned`) sit next to the chevron instead, live:
// UniKey's V / E, a mute state.
//
// Left click opens / restores the app; on the bar it is the icon's own click, as on the Windows taskbar.
// Right click opens lucent's own glass menu (app icon + name, Ouvrir · Menu de l'application · Garder sur la
// barre · Paramètres · Quitter). Everything acts on the application itself (win32/tray_icons.rs):
// the Windows taskbar, its tray and its overflow flyout are never shown or clicked. lucent's own
// entry opens lucent's Settings modal or runs the restore-taskbar-and-quit path.

import { AppWindow, ChevronDown, ChevronLeft, ChevronRight, ChevronUp, ExternalLink, Menu, Pin, PinOff, Power, Settings, type LucideIcon } from "lucide-react";
import { createPortal } from "react-dom";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type MouseEvent as ReactMouseEvent } from "react";
import { Popover, placeBeside } from "../components/ui";
import { UsbDriveRows, useUsbDrives } from "./UsbEjectWidget";
import { pollSnapshot, samePayload } from "../lib/snapshots";
import { getHub, useHub } from "../engine/DataHub";
import { useI18n } from "../i18n";
import { useCapture } from "../lib/hitRegions";
import { exeKey } from "../lib/dockApps";
import { errorMessage, ipc, subscribe } from "../lib/ipc";
import { patchSettings, usePreview, useSettings } from "../lib/hooks";
import type { TrayAction, TrayIcon, WidgetProps } from "../types/lucent";

const SAMPLE: TrayIcon[] = [
  { id: "s0", name: "Lucent", exe: "", iconPng: null, isHiddenOverflow: true, isSelf: true, hasMenu: false },
  { id: "s1", name: "Riot Client", exe: "", iconPng: null, isHiddenOverflow: true, isSelf: false, hasMenu: false },
  { id: "s2", name: "Discord", exe: "", iconPng: null, isHiddenOverflow: true, isSelf: false, hasMenu: false },
  { id: "s3", name: "AMD Software", exe: "", iconPng: null, isHiddenOverflow: true, isSelf: false, hasMenu: false },
];

/** Card geometry: 5 columns of 16px icons (the size of a Windows tray icon) in 24px cells, 2px gaps, 6px padding. */
const COLUMNS = 5;
const ICON = 16;
const CELL = 24;
const GAP = 2;
const PAD = 6;
const CARD_WIDTH = COLUMNS * CELL + (COLUMNS - 1) * GAP + 2 * PAD + 2;
/** While the card is open the list is refreshed this often. */
const REFRESH_MS = 3000;

const CARD_SURFACE: CSSProperties = {
  borderRadius: 12,
  // The theme's popover finish (clear glossy sheen on the liquid-glass themes).
  background: "var(--lb-menu)",
  backdropFilter: "blur(30px) saturate(160%)",
  WebkitBackdropFilter: "blur(30px) saturate(160%)",
  border: "var(--lb-border)",
  boxShadow: "0 18px 50px rgba(0, 0, 0, 0.45), 0 2px 8px rgba(0, 0, 0, 0.25), inset 0 1px 0 rgb(255 255 255 / 0.14)",
  padding: PAD,
};

/** Last list, so reopening the card is instant. */
let lastIcons: TrayIcon[] = [];

function TrayGlyph({ icon, size }: { icon: TrayIcon; size: number }) {
  return icon.iconPng ? (
    <img src={icon.iconPng} alt="" draggable={false} style={{ width: size, height: size }} />
  ) : (
    <AppWindow size={size - 2} className="lb-muted" />
  );
}

interface MenuState {
  icon: TrayIcon;
  /** Anchor: the icon's rect at the time of the right click. */
  rect: DOMRect;
}

function TrayMenu(props: {
  menu: MenuState;
  pinned: boolean;
  onAction: (icon: TrayIcon, action: TrayAction) => void;
  onPin: (icon: TrayIcon) => void;
  onClose: () => void;
}) {
  const { menu, pinned, onAction, onPin, onClose } = props;
  const { t } = useI18n();
  const position = useHub((s) => s.position);
  const ref = useRef<HTMLDivElement | null>(null);
  const width = 228;
  const [style, setStyle] = useState<CSSProperties>({ visibility: "hidden", width });
  useCapture(true);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const h = el.offsetHeight;
    const r = menu.rect;
    const left = Math.min(Math.max(8, r.left + r.width / 2 - width / 2), window.innerWidth - width - 8);
    if (position === "left" || position === "right") {
      setStyle({ ...placeBeside(r, width, h, position), width });
      return;
    }
    const top = position === "bottom" ? Math.max(8, r.top - h - 10) : Math.min(window.innerHeight - h - 8, r.bottom + 10);
    setStyle({ left, top, width });
  }, [menu, position]);

  useEffect(() => {
    const onDown = (e: PointerEvent) => {
      if (ref.current?.contains(e.target as Node)) return;
      onClose();
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      onClose();
    };
    const t0 = window.setTimeout(() => {
      document.addEventListener("pointerdown", onDown, true);
      document.addEventListener("contextmenu", onDown as unknown as EventListener, true);
    }, 0);
    document.addEventListener("keydown", onKey, true);
    window.addEventListener("blur", onClose);
    return () => {
      window.clearTimeout(t0);
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("contextmenu", onDown as unknown as EventListener, true);
      document.removeEventListener("keydown", onKey, true);
      window.removeEventListener("blur", onClose);
    };
  }, [onClose]);

  const items: { action: TrayAction | "pin"; label: string; icon: LucideIcon; danger?: boolean }[] = [
    { action: "open", label: t("tray.open"), icon: ExternalLink },
    ...(menu.icon.hasMenu && !menu.icon.isSelf ? [{ action: "menu" as const, label: t("tray.appMenu"), icon: Menu }] : []),
    { action: "pin", label: t(pinned ? "tray.unpin" : "tray.pin"), icon: pinned ? PinOff : Pin },
    { action: "settings", label: t("tray.settings"), icon: Settings },
    { action: "quit", label: t("tray.quit"), icon: Power, danger: true },
  ];

  return createPortal(
    <div
      ref={ref}
      role="menu"
      data-testid="tray-menu"
      className="lb-menu lb-pop fixed z-[100] p-1.5"
      style={{ ...style, borderRadius: 14, color: "var(--lb-text)" }}
      onContextMenu={(e) => e.preventDefault()}
      onPointerDown={(e) => e.stopPropagation()}
    >
      <div data-testid="tray-menu-header" className="flex items-center gap-2.5 px-2.5 pb-2 pt-1.5">
        <span className="flex h-6 w-6 shrink-0 items-center justify-center">
          <TrayGlyph icon={menu.icon} size={22} />
        </span>
        <span className="min-w-0 flex-1 truncate font-semibold" title={menu.icon.name}>
          {menu.icon.name}
        </span>
      </div>
      <div className="mx-2 mb-1 h-px" style={{ background: "var(--lb-track)" }} />
      {items.map((item) => (
        <button
          key={item.action}
          role="menuitem"
          data-testid={`tray-menu-${item.action}`}
          className="lb-menu-row flex h-[30px] w-full items-center gap-2.5 rounded-[8px] border-none bg-transparent px-2.5 text-start"
          style={{ color: item.danger ? "var(--lb-red)" : "inherit" }}
          onClick={() => {
            onClose();
            if (item.action === "pin") onPin(menu.icon);
            else onAction(menu.icon, item.action);
          }}
        >
          <item.icon size={14} className="shrink-0 opacity-80" />
          <span className="flex-1 truncate">{item.label}</span>
        </button>
      ))}
    </div>,
    document.body,
  );
}

export function HiddenTrayButton({ preview: previewProp }: WidgetProps) {
  const { t } = useI18n();
  const preview = usePreview() || Boolean(previewProp);
  const position = useHub((s) => s.position);
  const hidden = useHub((s) => s.fullscreen);
  const anchor = useRef<HTMLButtonElement | null>(null);
  const gridRef = useRef<HTMLDivElement | null>(null);
  const [open, setOpen] = useState(false);
  const [icons, setIcons] = useState<TrayIcon[]>(lastIcons);
  const [loaded, setLoaded] = useState(lastIcons.length > 0);
  const [error, setError] = useState<string | null>(null);
  // Viewport coordinates: the name lives in a portal above the card, so the card never clips it (a single row
  // of icons left no room below a top-row icon) and never scrolls sideways under a long one.
  const [tip, setTip] = useState<{ name: string; x: number; y: number; below: boolean } | null>(null);
  const tipRef = useRef<HTMLDivElement | null>(null);
  useLayoutEffect(() => {
    const el = tipRef.current;
    if (!el || !tip) return;
    const max = Math.max(8, window.innerWidth - el.offsetWidth - 8);
    el.style.left = `${Math.min(max, Math.max(8, tip.x - el.offsetWidth / 2))}px`;
  }, [tip]);
  const [menu, setMenu] = useState<MenuState | null>(null);
  const pinnedKeys = (useSettings()?.trayPinned ?? []).filter(Boolean);
  const isPinned = (icon: TrayIcon) => {
    const key = exeKey(icon.exe);
    return key !== "" && pinnedKeys.includes(key);
  };

  const poll = useMemo(() => pollSnapshot(ipc.getTrayIcons, (list) => {
    lastIcons = list;
    setIcons((prev) => samePayload(prev, list) ? prev : list);
    setLoaded(true);
  }, (e) => setError(errorMessage(e))), []);
  const load = useCallback(() => getHub().fullscreen ? Promise.resolve() : poll.load(), [poll]);

  // Warm on mount ONLY when pinned tray icons need to render on the bar; otherwise defer heavy
  // CreateToolhelp32Snapshot / registry / icon enumeration until the chevron popover actually opens.
  const hasPinned = pinnedKeys.length > 0;
  useEffect(() => {
    if (preview || !hasPinned) return;
    void load();
  }, [preview, hasPinned, load]);
  useEffect(() => {
    if (preview || !open || hidden) return;
    void load();
    const timer = window.setInterval(() => void load(), REFRESH_MS);
    return () => window.clearInterval(timer);
  }, [preview, open, hidden, load]);
  // Release unpinned tray base64 PNG strings once the popover closes and no pins live on the bar.
  useEffect(() => {
    if (!open && !hasPinned && lastIcons.length > 0) {
      lastIcons = [];
      setIcons([]);
    }
  }, [open, hasPinned]);

  // Live icons (UniKey's V / E): the new picture is drawn at once while visible; when hidden, mark dirty
  // and refresh on reveal/open instead of churning React state off-screen.
  const iconsRef = useRef(icons);
  iconsRef.current = icons;
  const dirtyWhileHidden = useRef(false);
  useEffect(() => {
    if (!preview && (!hidden || open) && dirtyWhileHidden.current) {
      dirtyWhileHidden.current = false;
      void load();
    }
  }, [preview, hidden, open, load]);
  useEffect(() => {
    if (preview) return;
    let timer = 0;
    const off = subscribe("tray:icon", ({ exe, iconPng, gone }) => {
      if (getHub().fullscreen) {
        dirtyWhileHidden.current = true;
        return;
      }
      const known = iconsRef.current.some((i) => i.exe.toLowerCase() === exe);
      if (known && !gone) {
        poll.invalidate();
        lastIcons = iconsRef.current.map((i) => (i.exe.toLowerCase() === exe ? { ...i, iconPng: iconPng ?? i.iconPng, hasMenu: true } : i));
        iconsRef.current = lastIcons;
        setIcons(lastIcons);
      } else {
        // Grouped: every app answers at once when Lucent starts. The delay also lets a quitting app end.
        window.clearTimeout(timer);
        timer = window.setTimeout(() => void load(), 2500);
      }
    });
    return () => {
      window.clearTimeout(timer);
      poll.invalidate();
      off();
    };
  }, [preview, load]);

  const closeCard = useCallback(() => {
    setOpen(false);
    setTip(null);
    setError(null);
  }, []);
  const closeMenu = useCallback(() => setMenu(null), []);
  // Quitting an app shifts focus as its windows close, which would blur the dock and fold the card:
  // keep it open for a moment so the user can quit several apps in a row.
  const holdOpenUntil = useRef(0);
  // USB drives live in this card too: listed under the icons while open (deferred until card opens).
  const usb = useUsbDrives(preview, open);
  const closeCardUnlessQuitting = useCallback(() => Date.now() > holdOpenUntil.current && closeCard(), [closeCard]);

  const run = (icon: TrayIcon, action: TrayAction) => {
    if (preview) return;
    setError(null);
    // Held until the quit is done (it can wait QUIT_GRACE = 3 s for the windows), then a little longer.
    if (action === "quit") holdOpenUntil.current = Number.POSITIVE_INFINITY;
    if (icon.isSelf) {
      if (action === "quit") void ipc.restoreTaskbarAndQuit();
      else void ipc.openWindow("settings").catch((e) => setError(errorMessage(e)));
      return;
    }
    ipc
      .trayIconAction(icon.id, action)
      .then((outcome) => {
        if (outcome === "stillOpen") setError(t("tray.stillOpen", { name: icon.name }));
      })
      .catch((e) => setError(`${icon.name} : ${errorMessage(e)}`))
      .finally(() => {
        if (action === "quit") {
          holdOpenUntil.current = Date.now() + 1500;
          void load();
        }
      });
  };

  const togglePin = (icon: TrayIcon) => {
    const key = exeKey(icon.exe);
    if (!key) return;
    closeCard();
    void patchSettings((s) => {
      const cleaned = s.trayPinned.filter(Boolean);
      return {
        ...s,
        trayPinned: cleaned.includes(key) ? cleaned.filter((k) => k !== key) : [...cleaned, key],
      };
    }).catch((e) => setError(errorMessage(e)));
  };
  const openMenu = (e: ReactMouseEvent<HTMLButtonElement>, icon: TrayIcon) => {
    // lucent's own menu for the app, never the Windows tray.
    e.preventDefault();
    e.stopPropagation();
    const rect = e.currentTarget.getBoundingClientRect();
    setTip(null);
    setMenu({ icon, rect });
  };

  const list = preview ? SAMPLE : icons.filter((i) => !isPinned(i));
  const onBar = preview ? [] : pinnedKeys.flatMap((key) => icons.find((i) => exeKey(i.exe) === key) ?? []);
  // A side dock stacks them in fixed-height rows (a share of the square tile would leave the chevron no height).
  const stacked = position === "left" || position === "right";
  const row = stacked ? CELL : undefined;
  // Points where the hidden icons open: toward the screen centre.
  const Chevron = { bottom: ChevronUp, top: ChevronDown, left: ChevronRight, right: ChevronLeft }[position];
  const label = t("tray.showHidden");

  return (
    <div className={`flex shrink-0 items-center ${stacked ? "w-full flex-col" : "h-full"}`} style={{ gap: 4 }}>
      {onBar.map((icon) => (
        <button
          key={icon.id}
          data-testid="tray-pinned"
          className="lb-card lb-focus flex h-full shrink-0 items-center justify-center border-none p-0"
          style={{ width: "calc(var(--lb-icon) + 2px)", height: row }}
          title={icon.name}
          aria-label={icon.name}
          onClick={(e) => {
            e.stopPropagation();
            // The icon's own clicks: the second press of a double click is sent as such.
            run(icon, e.detail % 2 === 0 && e.detail > 0 ? "doubleClick" : "click");
          }}
          onContextMenu={(e) => openMenu(e, icon)}
        >
          <TrayGlyph icon={icon} size={ICON} />
        </button>
      ))}
      <button
        ref={anchor}
        data-testid="tray-chevron"
        className="lb-card lb-tray-chevron lb-focus relative flex h-full shrink-0 items-center justify-center border-none"
        style={{ width: "calc(var(--lb-icon) + 10px)", height: row, ["--lb-chevron-nudge" as string]: position === "bottom" ? "-1px" : "1px" }}
        title={error ?? label}
        aria-label={label}
        aria-expanded={open}
        onClick={(e) => {
          e.stopPropagation();
          if (preview) return;
          setMenu(null);
          setError(null);
          setOpen((v) => !v);
        }}
      >
        <Chevron size={17} strokeWidth={2.2} className="lb-muted" />
        {error && <span className="absolute end-[5px] top-[6px] h-1.5 w-1.5 rounded-full" style={{ background: "var(--lb-amber)" }} aria-hidden />}
      </button>
      <Popover anchor={anchor} open={open} onClose={closeCardUnlessQuitting} width={CARD_WIDTH} surface={CARD_SURFACE} testId="tray-card">
        <div data-testid="tray-panel" className="relative">
          {list.length > 0 ? (
            <div
              ref={gridRef}
              data-testid="tray-grid"
              className="grid justify-items-center"
              style={{ gridTemplateColumns: `repeat(${COLUMNS}, 1fr)`, gap: GAP }}
            >
              {list.map((icon) => (
                <button
                  key={icon.id}
                  data-testid="tray-icon"
                  data-self={icon.isSelf ? "" : undefined}
                  className="lb-tray-cell lb-focus flex items-center justify-center border-none bg-transparent p-0"
                  style={{ width: CELL, height: CELL }}
                  aria-label={icon.name}
                  onPointerEnter={(e) => {
                    if (menu) return;
                    const r = e.currentTarget.getBoundingClientRect();
                    // Above the icon, unless the window's top edge is too close (36 px = the name + its 9 px gap).
                    const below = r.top < 36;
                    setTip({ name: icon.name, x: r.left + r.width / 2, y: below ? r.bottom : r.top, below });
                  }}
                  onPointerLeave={() => setTip(null)}
                  onClick={(e) => {
                    e.stopPropagation();
                    closeCard();
                    run(icon, "open");
                  }}
                  // The card stays open under the menu: quitting several apps in a row.
                  onContextMenu={(e) => openMenu(e, icon)}
                >
                  <TrayGlyph icon={icon} size={ICON} />
                </button>
              ))}
            </div>
          ) : (
            <div className="py-1 text-center lb-muted" style={{ fontSize: "var(--lb-small)" }}>
              {loaded ? t("tray.none") : t("tray.loading")}
            </div>
          )}
          {tip && !menu &&
            createPortal(
              <div ref={tipRef} data-testid="tray-tooltip" className="lb-tray-tip" data-below={tip.below ? "" : undefined} style={{ top: tip.y }}>
                {tip.name}
              </div>,
              document.body,
            )}
        </div>
        {usb.drives && usb.drives.length > 0 && (
          <div data-testid="tray-usb" className="mt-3">
            <div className="mb-1.5 text-[11px] font-semibold lb-muted">{t("widget.usb.name")}</div>
            {usb.error && <div className="mb-1.5 text-[11.5px]" style={{ color: "var(--lb-red)" }}>{usb.error}</div>}
            <UsbDriveRows drives={usb.drives} busy={usb.busy} onEject={usb.eject} />
          </div>
        )}
      </Popover>
      {menu && <TrayMenu menu={menu} pinned={isPinned(menu.icon)} onAction={run} onPin={togglePin} onClose={closeMenu} />}
    </div>
  );
}
