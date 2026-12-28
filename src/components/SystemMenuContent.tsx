// Lazy-loaded Start menu body, Wi-Fi / Bluetooth sub-views, and live glass backdrop.
// Kept separate from `WindowsButton` (`SystemMenu.tsx`) so the dock never parses or loads
// Start menu / WinX / Wi-Fi / Bluetooth / PanelBackdrop code until the user opens a flyout.

import {
  ArrowLeft,
  Bluetooth,
  ChevronRight,
  Droplets,
  EthernetPort,
  Eye,
  EyeOff,
  Gamepad2,
  Headphones,
  Keyboard,
  Laptop,
  LayoutGrid,
  Lock,
  Moon,
  MoonStar,
  Mouse,
  Music2,
  PanelsTopLeft,
  Power,
  RefreshCw,
  RotateCcw,
  ScreenShare,
  Search,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
  Smartphone,
  Trash2,
  User,
  Wifi,
  WifiHigh,
  WifiLow,
  WifiOff,
  WifiZero,
  type LucideIcon,
} from "lucide-react";
import { useCallback, useEffect, useRef, useState, type CSSProperties } from "react";
import { AppIcon } from "./AppIcon";
import { ContextMenu } from "./ContextMenu";
import { LiquidGlassToggle } from "./LiquidGlassToggle";
import { PanelBackdrop, type BackdropState } from "./PanelBackdrop";
import { openSettings } from "./ui";
import { useI18n } from "../i18n";
import { patchSettings, useSettings } from "../lib/hooks";
import { canElevate, errorMessage, ipc, isExtraDock, subscribe } from "../lib/ipc";
import { useRadios } from "../lib/radios";
import { uninstallItem } from "../lib/uninstall";
import type { AppHit, BtDevice, WifiNetwork } from "../types/lucent";

const STROKE = 1.75;
const RADIUS = 24;
const PAD = 14;
const INNER = RADIUS - PAD;
const PINNED_MAX = 12;

const SURFACE: CSSProperties = {
  borderRadius: RADIUS,
  padding: PAD,
  background: "var(--lb-menu)",
  border: "1px solid rgb(255 255 255 / 0.14)",
  boxShadow: "inset 0 1px 0 rgb(255 255 255 / 0.16), inset 0 0 0 1px rgb(255 255 255 / 0.03), var(--lb-shadow)",
  backdropFilter: "blur(30px) saturate(170%)",
  WebkitBackdropFilter: "blur(30px) saturate(170%)",
};

type PowerKind = "lock" | "sleep" | "restart" | "shutdown";

/** One app in the « Épinglé » grid / search results: icon over a two-line-max name, like Start. */
function AppCell({
  name,
  iconKey,
  onClick,
  onContextMenu,
  active,
  testId,
}: {
  name: string;
  iconKey: string;
  onClick: (e: React.MouseEvent) => void;
  onContextMenu: (e: React.MouseEvent) => void;
  active?: boolean;
  testId: string;
}) {
  return (
    <button
      data-testid={testId}
      data-active={active || undefined}
      title={name}
      className="lb-row lb-focus flex min-w-0 flex-col items-center gap-1.5 border-none bg-transparent px-1 pb-1.5 pt-2.5"
      style={{ borderRadius: INNER, color: "var(--lb-text)" }}
      onClick={onClick}
      onContextMenu={onContextMenu}
    >
      <AppIcon iconKey={iconKey} size={30} />
      <span className="line-clamp-2 w-full text-center text-[11px] leading-tight">{name}</span>
    </button>
  );
}

/** One option at the bottom of the Start menu: the ENTIRE row is clickable.
 *  - Pure toggle rows: clicking anywhere on the row toggles the setting; the switch mirrors it.
 *  - Rows with an inline sub-view (`onMore`, e.g. Wi-Fi / Bluetooth): clicking anywhere on the row
 *    opens the inline list (indicated by a chevron), while clicking the switch toggles the radio. */
function OptionRow(props: {
  icon: LucideIcon;
  label: string;
  title: string;
  checked?: boolean | null;
  active?: boolean;
  busy?: boolean;
  onClick: () => void;
  testId: string;
  onMore?: () => void;
  moreLabel?: string;
}) {
  const { icon: Icon, label, title, checked, active, busy, onClick, testId, onMore, moreLabel } = props;
  const isSwitch = checked !== undefined;
  const rowDisabled = !onMore && (busy || checked === null);
  const activateRow = () => {
    if (onMore) onMore();
    else if (!rowDisabled) onClick();
  };
  return (
    <div
      role="button"
      tabIndex={rowDisabled ? -1 : 0}
      aria-label={onMore ? `${label} — ${moreLabel ?? title}` : title}
      aria-disabled={rowDisabled || undefined}
      data-testid={testId}
      onClick={activateRow}
      onKeyDown={(e) => {
        if (e.target !== e.currentTarget) return;
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault();
          activateRow();
        }
      }}
      className={`lb-row lb-focus group flex min-w-0 items-center gap-2 py-1.5 ps-2.5 pe-2 ${rowDisabled ? "cursor-default" : "cursor-pointer"}`}
      style={{
        borderRadius: INNER,
        background: "rgb(255 255 255 / 0.05)",
        boxShadow: "inset 0 0 0 1px rgb(255 255 255 / 0.07)",
        opacity: busy ? 0.6 : 1,
      }}
    >
      <Icon size={16} strokeWidth={STROKE} className="shrink-0" style={{ color: active || checked ? "var(--lb-accent)" : "var(--lb-muted)" }} />
      <span className="min-w-0 flex-1 truncate text-[12px] font-medium">{label}</span>
      {onMore && (
        <ChevronRight
          className="rtl-flip shrink-0 lb-muted opacity-55 transition-opacity group-hover:opacity-100"
          size={14}
          strokeWidth={STROKE}
          aria-hidden="true"
        />
      )}
      {isSwitch ? (
        <span className="flex shrink-0" onClick={(e) => e.stopPropagation()}>
          <LiquidGlassToggle size={20} label={label} onText="" offText="" checked={checked === true} disabled={busy || checked === null} onChange={onClick} />
        </span>
      ) : (
        !onMore && (
          <ChevronRight
            className="rtl-flip me-1 shrink-0 lb-muted opacity-65 transition-opacity group-hover:opacity-100"
            size={15}
            strokeWidth={STROKE}
            aria-hidden="true"
          />
        )
      )}
    </div>
  );
}

/** Footer icon button (Lucent settings, native options, power). */
function FooterButton({ icon: Icon, label, onClick, testId, expanded }: { icon: LucideIcon; label: string; onClick: () => void; testId: string; expanded?: boolean }) {
  return (
    <button data-testid={testId} title={label} aria-label={label} aria-expanded={expanded} className="lb-icon-btn lb-focus h-9 w-9" style={{ borderRadius: INNER }} onClick={onClick}>
      <Icon size={17} strokeWidth={STROKE} />
    </button>
  );
}

const WINX = [
  "apps",
  "power-options",
  "eventvwr",
  "system",
  "devmgmt",
  "network",
  "diskmgmt",
  "compmgmt",
  "terminal",
  "terminal-admin",
  null,
  "taskmgr",
  "settings",
  "explorer",
  "search",
  "run",
  null,
] as const;

function WinxRow({ label, onClick, testId, chevron, expanded }: { label: string; onClick: () => void; testId: string; chevron?: boolean; expanded?: boolean }) {
  return (
    <button
      data-testid={testId}
      aria-expanded={expanded}
      className="lb-row lb-focus flex w-full items-center gap-2.5 border-none bg-transparent px-2 py-[5px] text-start"
      style={{ borderRadius: INNER }}
      onClick={onClick}
    >
      <span className="min-w-0 flex-1 truncate text-[12px] font-medium">{label}</span>
      {chevron && (
        <ChevronRight
          size={14}
          strokeWidth={STROKE}
          className="rtl-flip shrink-0 lb-faint"
          style={{ transform: expanded ? "rotate(90deg)" : undefined, transition: "transform 160ms ease" }}
        />
      )}
    </button>
  );
}

const Separator = () => <div className="mx-1.5 my-1 h-px" style={{ background: "var(--lb-track)" }} />;

/** The radio switch a sub-view shows in its header when it stands alone (Quick Toggles flyout). */
export interface RadioSwitch {
  on: boolean | null;
  busy: boolean;
  onToggle: () => void;
}

/** Header of a sub-view: back arrow + title (title alone without `onBack`), optional action(s) and radio switch. */
function SubHeader({
  title,
  onBack,
  action,
  secondaryAction,
  radio,
}: {
  title: string;
  onBack?: () => void;
  action?: { label: string; icon: LucideIcon; onClick: () => void; spinning?: boolean };
  secondaryAction?: { label: string; icon: LucideIcon; onClick: () => void; testId?: string };
  radio?: RadioSwitch;
}) {
  const Action = action?.icon;
  const Secondary = secondaryAction?.icon;
  return (
    <div className="flex items-center gap-1">
      {onBack ? (
        <button data-testid="sub-back" className="lb-row lb-focus flex min-w-0 flex-1 items-center gap-2 border-none bg-transparent px-2 py-1.5 text-start" style={{ borderRadius: INNER }} onClick={onBack} autoFocus>
          <ArrowLeft size={15} strokeWidth={STROKE} className="rtl-flip shrink-0 lb-muted" />
          <span className="truncate text-[12px] font-semibold">{title}</span>
        </button>
      ) : (
        <span className="min-w-0 flex-1 truncate px-2 py-1.5 text-[13px] font-semibold">{title}</span>
      )}
      {action && Action && (
        <button className="lb-icon-btn lb-focus h-7 w-7 shrink-0" style={{ borderRadius: INNER - 3 }} aria-label={action.label} title={action.label} onClick={action.onClick}>
          <Action size={14} strokeWidth={STROKE} className={action.spinning ? "animate-spin" : undefined} />
        </button>
      )}
      {secondaryAction && Secondary && (
        <button
          data-testid={secondaryAction.testId}
          className="lb-icon-btn lb-focus h-7 w-7 shrink-0 lb-muted"
          style={{ borderRadius: INNER - 3 }}
          aria-label={secondaryAction.label}
          title={secondaryAction.label}
          onClick={secondaryAction.onClick}
        >
          <Secondary size={14} strokeWidth={STROKE} />
        </button>
      )}
      {radio && (
        <span className="ms-1 me-1 flex shrink-0">
          <LiquidGlassToggle size={20} label={title} onText="" offText="" checked={radio.on === true} disabled={radio.busy || radio.on === null} onChange={radio.onToggle} />
        </span>
      )}
    </div>
  );
}

const signalIcon = (signal: number): LucideIcon => (signal >= 75 ? Wifi : signal >= 50 ? WifiHigh : signal >= 25 ? WifiLow : WifiZero);

/** Inline Wi-Fi manager: visible networks, direct connect/disconnect, inline password entry for
 *  unsaved secured networks, and forget saved profiles — zero bounce to Windows Settings. */
export function WifiView({ radioOn, onBack, openPage, radio }: { radioOn: boolean | null; onBack?: () => void; openPage: (uri: string) => void; radio?: RadioSwitch }) {
  const { t, td } = useI18n();
  const [nets, setNets] = useState<WifiNetwork[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [scanning, setScanning] = useState(false);
  const [pwSsid, setPwSsid] = useState<string | null>(null);
  const [password, setPassword] = useState("");
  const [showPw, setShowPw] = useState(false);
  const [pwError, setPwError] = useState<string | null>(null);
  const [enterpriseSsid, setEnterpriseSsid] = useState<string | null>(null);
  const alive = useRef(true);
  const timers = useRef<number[]>([]);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      timers.current.forEach((id) => window.clearTimeout(id));
      timers.current = [];
    };
  }, []);

  const later = useCallback((fn: () => void, ms: number) => {
    const id = window.setTimeout(() => {
      timers.current = timers.current.filter((x) => x !== id);
      if (alive.current) fn();
    }, ms);
    timers.current.push(id);
  }, []);

  const load = useCallback(
    (rescan: boolean) => {
      if (rescan) setScanning(true);
      ipc
        .wifiNetworks(rescan)
        .then((list) => {
          if (!alive.current) return;
          setNets(list);
          setError(null);
          if (rescan) {
            later(() => {
              setScanning(false);
              load(false);
            }, 3500);
          }
        })
        .catch((e) => {
          if (!alive.current) return;
          setScanning(false);
          setError(errorMessage(e));
        });
    },
    [later],
  );
  useEffect(() => {
    if (radioOn === false) {
      timers.current.forEach((id) => window.clearTimeout(id));
      timers.current = [];
      setPwSsid(null);
      setPassword("");
      setPwError(null);
      setEnterpriseSsid(null);
      setScanning(false);
      return;
    }
    load(true);
  }, [load, radioOn]);

  const connect = (ssid: string, key?: string) => {
    setBusy(ssid);
    setError(null);
    setPwError(null);
    ipc
      .wifiConnect(ssid, key)
      .then(() => {
        if (!alive.current) return;
        setPwSsid(null);
        setPassword("");
        setShowPw(false);
        setBusy(null);
        load(false);
        later(() => load(false), 1800);
      })
      .catch((e) => {
        if (!alive.current) return;
        setBusy(null);
        const msg = errorMessage(e);
        if (msg === "password") {
          setPwSsid(ssid);
          setPwError(null);
          setPassword("");
        } else if (msg === "enterprise") {
          setEnterpriseSsid(ssid);
        } else if (pwSsid === ssid || key !== undefined) {
          setPwSsid(ssid);
          setPwError(msg);
        } else {
          setError(msg);
        }
      });
  };

  const act = (net: WifiNetwork) => {
    if (busy !== null) return;
    setEnterpriseSsid(null);
    if (net.connected) {
      setBusy(net.ssid);
      setError(null);
      ipc
        .wifiDisconnect()
        .then(() => {
          if (!alive.current) return;
          setBusy(null);
          load(false);
          later(() => load(false), 1200);
        })
        .catch((e) => {
          if (!alive.current) return;
          setBusy(null);
          setError(errorMessage(e));
        });
      return;
    }
    if (!net.saved && net.secured && net.security !== "open") {
      if (net.security === "enterprise") {
        setEnterpriseSsid((cur) => (cur === net.ssid ? null : net.ssid));
        return;
      }
      if (pwSsid === net.ssid) {
        setPwSsid(null);
        setPassword("");
        setPwError(null);
      } else {
        setPwSsid(net.ssid);
        setPassword("");
        setShowPw(false);
        setPwError(null);
      }
      return;
    }
    connect(net.ssid);
  };

  const forget = (ssid: string) => {
    if (busy !== null) return;
    setBusy(ssid);
    setError(null);
    ipc
      .wifiForget(ssid)
      .then(() => {
        if (!alive.current) return;
        setBusy(null);
        load(false);
      })
      .catch((e) => {
        if (!alive.current) return;
        setBusy(null);
        setError(errorMessage(e));
      });
  };

  const note = (text: string, link?: { label: string; uri: string }) => (
    <div className="px-2.5 py-5 text-center text-[12px] leading-snug lb-muted">
      {text}
      {link && (
        <button className="lb-focus mt-2 block w-full border-none bg-transparent text-[12px] font-semibold" style={{ color: "var(--lb-accent)" }} onClick={() => openPage(link.uri)}>
          {link.label}
        </button>
      )}
    </div>
  );

  return (
    <div role="dialog" aria-label={t("sysmenu.wifi")} data-testid="wifi-view">
      <SubHeader
        title={t("sysmenu.wifi")}
        onBack={onBack}
        radio={radio}
        action={radioOn === false ? undefined : { label: t("net.rescan"), icon: RefreshCw, onClick: () => load(true), spinning: scanning }}
        secondaryAction={{
          testId: "wifi-settings",
          label: t("sysmenu.openSettings", { label: t("sysmenu.wifi") }),
          icon: Settings,
          onClick: () => openPage("ms-settings:network-wifi"),
        }}
      />
      <Separator />
      {radioOn === false ? (
        note(t("net.wifiOff"))
      ) : error === "location" ? (
        note(t("net.location"), { label: t("net.locationOpen"), uri: "ms-settings:privacy-location" })
      ) : error && !nets ? (
        note(error)
      ) : !nets ? (
        note(t("net.scanning"))
      ) : nets.length === 0 ? (
        note(t("net.empty"))
      ) : (
        <div className="lb-thin-scroll -mx-1 max-h-[304px] overflow-y-auto px-1" role="list" aria-label={t("net.networks")}>
          {nets.map((n) => {
            const Icon = signalIcon(n.signal);
            const state = n.connected ? t("sysmenu.connected") : n.saved ? t("net.saved") : n.secured ? t("net.secured") : t("net.open");
            const expanded = pwSsid === n.ssid;
            const isEnterprise = enterpriseSsid === n.ssid;
            return (
              <div key={n.ssid} role="listitem" data-testid="wifi-net" className="mb-0.5 last:mb-0">
                <div
                  role="button"
                  tabIndex={busy !== null ? -1 : 0}
                  onClick={() => act(n)}
                  onKeyDown={(e) => {
                    if (e.target !== e.currentTarget) return;
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      act(n);
                    }
                  }}
                  className="lb-row lb-focus group flex cursor-pointer items-center gap-2.5 px-2 py-[6px]"
                  style={{
                    borderRadius: INNER,
                    background: expanded ? "var(--lb-card-hover)" : undefined,
                    opacity: busy && busy !== n.ssid ? 0.55 : 1,
                  }}
                >
                  <Icon size={16} strokeWidth={STROKE} className="shrink-0" style={{ color: n.connected ? "var(--lb-accent)" : "var(--lb-muted)" }} />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[12px] font-medium">{n.ssid}</span>
                    <span className="flex items-center gap-1 text-[10.5px] lb-muted">
                      {n.secured && <Lock size={9} strokeWidth={2.2} className="shrink-0" />}
                      {busy === n.ssid ? td("net.working", n.connected ? "Disconnecting…" : "Connecting…") : state}
                    </span>
                  </span>
                  {n.saved && (
                    <button
                      type="button"
                      data-testid="wifi-forget"
                      className="lb-icon-btn lb-focus h-6 w-6 shrink-0 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
                      style={{ borderRadius: INNER - 4, color: "var(--lb-muted)" }}
                      aria-label={td("net.forget", "Forget network")}
                      title={td("net.forget", "Forget network")}
                      disabled={busy !== null}
                      onClick={(e) => {
                        e.stopPropagation();
                        forget(n.ssid);
                      }}
                    >
                      <Trash2 size={12} strokeWidth={2.1} />
                    </button>
                  )}
                  <button
                    type="button"
                    className="lb-focus shrink-0 cursor-pointer border-none px-2.5 py-1 text-[11px] font-semibold"
                    style={{
                      borderRadius: INNER - 4,
                      background: n.connected ? "rgb(255 255 255 / 0.1)" : "var(--lb-accent)",
                      color: n.connected ? "var(--lb-text)" : "#fff",
                    }}
                    disabled={busy !== null}
                    onClick={(e) => {
                      e.stopPropagation();
                      act(n);
                    }}
                  >
                    {busy === n.ssid ? "…" : n.connected ? t("net.disconnect") : t("net.connect")}
                  </button>
                </div>
                {expanded && (
                  <form
                    data-testid="wifi-password-form"
                    className="mt-1 flex flex-col gap-1.5 rounded-[10px] p-2"
                    style={{ background: "rgb(0 0 0 / 0.22)", boxShadow: "inset 0 0 0 1px rgb(255 255 255 / 0.08)" }}
                    onSubmit={(e) => {
                      e.preventDefault();
                      if (password.length < 8) {
                        setPwError(td("net.pwShort", "Password must be at least 8 characters."));
                        return;
                      }
                      connect(n.ssid, password);
                    }}
                  >
                    <div className="flex items-center gap-1 rounded-[8px] px-2 py-1" style={{ background: "rgb(255 255 255 / 0.07)" }}>
                      <input
                        autoFocus
                        data-testid="wifi-password-input"
                        type={showPw ? "text" : "password"}
                        value={password}
                        onChange={(e) => {
                          setPassword(e.target.value);
                          if (pwError) setPwError(null);
                        }}
                        onKeyDown={(e) => {
                          if (e.key === "Escape") {
                            e.preventDefault();
                            e.stopPropagation();
                            setPwSsid(null);
                            setPassword("");
                            setPwError(null);
                          }
                        }}
                        placeholder={td("net.passwordPlaceholder", "Enter Wi-Fi password")}
                        aria-label={td("net.passwordPlaceholder", "Enter Wi-Fi password")}
                        className="min-w-0 flex-1 border-none bg-transparent text-[12px] outline-none placeholder:text-[var(--lb-muted)]"
                        style={{ color: "var(--lb-text)" }}
                        disabled={busy !== null}
                      />
                      <button
                        type="button"
                        className="lb-icon-btn lb-focus h-6 w-6 shrink-0 lb-muted"
                        aria-label={showPw ? td("net.hidePassword", "Hide password") : td("net.showPassword", "Show password")}
                        title={showPw ? td("net.hidePassword", "Hide password") : td("net.showPassword", "Show password")}
                        onClick={() => setShowPw((v) => !v)}
                      >
                        {showPw ? <EyeOff size={13} strokeWidth={2} /> : <Eye size={13} strokeWidth={2} />}
                      </button>
                    </div>
                    {pwError && (
                      <div data-testid="wifi-password-error" className="px-0.5 text-[11px] leading-snug" style={{ color: "var(--lb-red)" }}>
                        {pwError}
                      </div>
                    )}
                    <div className="flex items-center justify-end gap-1.5">
                      <button
                        type="button"
                        className="lb-focus cursor-pointer rounded-[7px] border-none bg-transparent px-2.5 py-1 text-[11px] font-medium lb-muted"
                        disabled={busy !== null}
                        onClick={() => {
                          setPwSsid(null);
                          setPassword("");
                          setPwError(null);
                        }}
                      >
                        {t("sysmenu.cancel")}
                      </button>
                      <button
                        type="submit"
                        data-testid="wifi-password-submit"
                        className="lb-focus cursor-pointer rounded-[7px] border-none px-3 py-1 text-[11px] font-semibold"
                        style={{ background: "var(--lb-accent)", color: "#fff", opacity: busy !== null ? 0.6 : 1 }}
                        disabled={busy !== null}
                      >
                        {busy === n.ssid ? td("net.connecting", "Connecting…") : t("net.connect")}
                      </button>
                    </div>
                  </form>
                )}
                {isEnterprise && (
                  <div className="mt-1 flex items-center gap-2 rounded-[10px] px-2.5 py-2 text-[11px] lb-muted" style={{ background: "rgb(0 0 0 / 0.22)" }}>
                    <span className="min-w-0 flex-1 leading-snug">{td("net.enterpriseHint", "Enterprise (802.1X) networks require Windows sign-in.")}</span>
                    <button
                      type="button"
                      className="lb-focus shrink-0 cursor-pointer rounded-[7px] border-none px-2.5 py-1 text-[11px] font-semibold"
                      style={{ background: "var(--lb-accent)", color: "#fff" }}
                      onClick={() => openPage("ms-settings:network-wifi")}
                    >
                      {t("report.open")}
                    </button>
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}
      {error && nets && error !== "location" && (
        <div className="px-2.5 pt-1.5 text-[11px]" style={{ color: "var(--lb-red)" }}>
          {error}
        </div>
      )}
    </div>
  );
}

const BT_ICONS: Record<string, LucideIcon> = { audio: Headphones, mouse: Mouse, keyboard: Keyboard, phone: Smartphone, controller: Gamepad2, computer: Laptop };

type BtPrompt = { kind: "confirmPin" | "displayPin" | "providePin"; name: string; pin?: string | null };

/** Inline Bluetooth manager: connect/disconnect paired devices, unpair, scan nearby devices, and
 *  pair with inline PIN confirmation/entry — zero automatic bounce to Windows Settings. */
export function BluetoothView({ radioOn, onBack, openPage, radio }: { radioOn: boolean | null; onBack?: () => void; openPage: (uri: string) => void; radio?: RadioSwitch }) {
  const { t, td } = useI18n();
  const [devices, setDevices] = useState<BtDevice[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const [busyAction, setBusyAction] = useState<"connect" | "disconnect" | "unpair" | "pair" | null>(null);
  const [found, setFound] = useState<BtDevice[] | null>([]);
  const [pairPrompt, setPairPrompt] = useState<BtPrompt | null>(null);
  const [pinInput, setPinInput] = useState("");
  const pairPromptRef = useRef<BtPrompt | null>(null);
  pairPromptRef.current = pairPrompt;
  const busyIdRef = useRef<string | null>(null);
  busyIdRef.current = busyId;
  const alive = useRef(true);
  const scan = useRef(0);
  const timers = useRef<number[]>([]);

  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      timers.current.forEach((id) => window.clearTimeout(id));
      timers.current = [];
      // Cancel any active or starting pairing session so the backend deferral never hangs 45 s.
      if (pairPromptRef.current || busyIdRef.current !== null) void ipc.bluetoothPairRespond(false).catch(() => undefined);
    };
  }, []);

  useEffect(
    () =>
      subscribe("bt:pair-prompt", (prompt) => {
        if (!alive.current) return;
        setPinInput("");
        setPairPrompt(prompt);
      }),
    [],
  );

  const later = useCallback((fn: () => void, ms: number) => {
    const id = window.setTimeout(() => {
      timers.current = timers.current.filter((x) => x !== id);
      if (alive.current) fn();
    }, ms);
    timers.current.push(id);
  }, []);

  const loadPaired = useCallback(() => {
    ipc
      .bluetoothDevices()
      .then((list) => {
        if (alive.current) setDevices(list);
      })
      .catch((e) => alive.current && setError(errorMessage(e)));
  }, []);

  const load = useCallback(() => {
    setError(null);
    loadPaired();
    const id = ++scan.current;
    if (radioOn === false) return setFound([]);
    setFound(null);
    ipc
      .bluetoothNearby()
      .then((d) => alive.current && scan.current === id && setFound(d))
      .catch(() => alive.current && scan.current === id && setFound([]));
  }, [radioOn, loadPaired]);

  useEffect(() => {
    load();
    return () => void scan.current++;
  }, [load]);

  const toggleConnect = (d: BtDevice) => {
    if (busyId !== null) return;
    const nextConnect = !d.connected;
    setBusyId(d.id);
    setBusyAction(nextConnect ? "connect" : "disconnect");
    setError(null);
    ipc
      .bluetoothConnect(d.id, nextConnect)
      .then(() => {
        if (!alive.current) return;
        setBusyId(null);
        setBusyAction(null);
        loadPaired();
        later(loadPaired, 1500);
      })
      .catch((e) => {
        if (!alive.current) return;
        setBusyId(null);
        setBusyAction(null);
        setError(errorMessage(e));
      });
  };

  const unpair = (d: BtDevice) => {
    if (busyId !== null) return;
    setBusyId(d.id);
    setBusyAction("unpair");
    setError(null);
    ipc
      .bluetoothUnpair(d.id)
      .then(() => {
        if (!alive.current) return;
        setBusyId(null);
        setBusyAction(null);
        load();
      })
      .catch((e) => {
        if (!alive.current) return;
        setBusyId(null);
        setBusyAction(null);
        setError(errorMessage(e));
      });
  };

  const pair = (d: BtDevice) => {
    if (busyId !== null) return;
    setBusyId(d.id);
    setBusyAction("pair");
    setError(null);
    setPairPrompt(null);
    ipc
      .bluetoothPair(d.id)
      .then(() => {
        if (!alive.current) return;
        setPairPrompt(null);
        load();
      })
      .catch((e) => {
        if (!alive.current) return;
        setPairPrompt(null);
        setError(errorMessage(e));
      })
      .finally(() => {
        if (!alive.current) return;
        setBusyId(null);
        setBusyAction(null);
      });
  };

  const respondPrompt = (accept: boolean, pin?: string) => {
    setPairPrompt(null);
    void ipc.bluetoothPairRespond(accept, pin).catch(() => undefined);
  };

  const paired = devices?.filter((d) => d.paired) ?? [];
  const scanning = found === null && radioOn !== false;
  const nearby = radioOn === false ? [] : (found ?? []);

  const empty = (text: string) => <div className="px-2.5 py-5 text-center text-[12px] lb-muted">{text}</div>;

  return (
    <div role="dialog" aria-label={t("sysmenu.bluetooth")} data-testid="bt-view">
      <SubHeader
        title={t("sysmenu.bluetooth")}
        onBack={
          onBack
            ? () => {
                if (pairPromptRef.current) respondPrompt(false);
                onBack();
              }
            : undefined
        }
        radio={radio}
        action={{ label: t("net.rescan"), icon: RefreshCw, onClick: load, spinning: scanning }}
        secondaryAction={{
          testId: "bt-settings",
          label: t("sysmenu.openSettings", { label: t("sysmenu.bluetooth") }),
          icon: Settings,
          onClick: () => openPage("ms-settings:bluetooth"),
        }}
      />
      <Separator />
      {radioOn === false && <div className="px-2.5 pb-1 pt-1 text-[11px] lb-muted">{t("bt.off")}</div>}
      {pairPrompt && (
        <div
          data-testid="bt-pair-prompt"
          className="mb-1.5 flex flex-col gap-2 rounded-[10px] p-2.5"
          style={{ background: "rgb(0 0 0 / 0.28)", boxShadow: "inset 0 0 0 1px color-mix(in srgb, var(--lb-accent) 45%, transparent)" }}
        >
          {pairPrompt.kind === "confirmPin" ? (
            <>
              <div className="text-[11.5px] leading-snug lb-muted">
                {pairPrompt.name ? `${pairPrompt.name} · ` : ""}
                {td("bt.confirmPin", "Confirm this PIN matches the one on your device:")}
              </div>
              <div className="text-center text-[20px] font-bold tracking-[0.2em] tabular-nums">{pairPrompt.pin ?? ""}</div>
              <div className="flex justify-end gap-1.5">
                <button type="button" className="lb-focus cursor-pointer rounded-[7px] border-none bg-transparent px-2.5 py-1 text-[11px] lb-muted" onClick={() => respondPrompt(false)}>
                  {t("sysmenu.cancel")}
                </button>
                <button
                  type="button"
                  data-testid="bt-pin-confirm"
                  className="lb-focus cursor-pointer rounded-[7px] border-none px-3 py-1 text-[11px] font-semibold"
                  style={{ background: "var(--lb-accent)", color: "#fff" }}
                  onClick={() => respondPrompt(true)}
                  autoFocus
                >
                  {td("bt.confirm", "Confirm")}
                </button>
              </div>
            </>
          ) : pairPrompt.kind === "displayPin" ? (
            <>
              <div className="text-[11.5px] leading-snug lb-muted">
                {pairPrompt.name ? `${pairPrompt.name} · ` : ""}
                {td("bt.displayPin", "Type this PIN on the device, then press Enter:")}
              </div>
              <div className="text-center text-[20px] font-bold tracking-[0.2em] tabular-nums">{pairPrompt.pin ?? ""}</div>
              <div className="flex justify-end">
                <button type="button" className="lb-focus cursor-pointer rounded-[7px] border-none bg-transparent px-2.5 py-1 text-[11px] lb-muted" onClick={() => respondPrompt(false)}>
                  {t("sysmenu.cancel")}
                </button>
              </div>
            </>
          ) : (
            <form
              className="flex flex-col gap-1.5"
              onSubmit={(e) => {
                e.preventDefault();
                if (pinInput.trim()) respondPrompt(true, pinInput.trim());
              }}
            >
              <div className="text-[11.5px] leading-snug lb-muted">{td("bt.enterPin", "Enter the PIN shown on your device:")}</div>
              <input
                autoFocus
                data-testid="bt-pin-input"
                value={pinInput}
                onChange={(e) => setPinInput(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Escape") {
                    e.preventDefault();
                    e.stopPropagation();
                    respondPrompt(false);
                  }
                }}
                placeholder="0000"
                className="lb-focus rounded-[8px] border-none px-2.5 py-1.5 text-[12.5px] tracking-widest tabular-nums outline-none"
                style={{ background: "rgb(255 255 255 / 0.08)", color: "var(--lb-text)" }}
              />
              <div className="flex justify-end gap-1.5">
                <button type="button" className="lb-focus cursor-pointer rounded-[7px] border-none bg-transparent px-2.5 py-1 text-[11px] lb-muted" onClick={() => respondPrompt(false)}>
                  {t("sysmenu.cancel")}
                </button>
                <button
                  type="submit"
                  className="lb-focus cursor-pointer rounded-[7px] border-none px-3 py-1 text-[11px] font-semibold"
                  style={{ background: "var(--lb-accent)", color: "#fff", opacity: pinInput.trim() ? 1 : 0.5 }}
                  disabled={!pinInput.trim()}
                >
                  {t("bt.pair")}
                </button>
              </div>
            </form>
          )}
        </div>
      )}
      {error && !devices ? (
        empty(error)
      ) : !devices ? (
        empty(t("common.loading"))
      ) : paired.length === 0 && nearby.length === 0 && !scanning ? (
        empty(t("bt.empty"))
      ) : (
        <div className="lb-thin-scroll -mx-1 max-h-[304px] overflow-y-auto px-1">
          <div role="list" aria-label={t("bt.devices")}>
            {paired.map((d) => {
              const Icon = BT_ICONS[d.kind] ?? Bluetooth;
              const isBusy = busyId === d.id;
              const statusText = isBusy
                ? busyAction === "unpair"
                  ? td("bt.removing", "Removing…")
                  : busyAction === "disconnect"
                    ? td("bt.disconnecting", "Disconnecting…")
                    : td("bt.connecting", "Connecting…")
                : d.connected
                  ? t("sysmenu.connected")
                  : t("bt.paired");
              return (
                <div
                  key={d.id}
                  role="button"
                  tabIndex={busyId !== null ? -1 : 0}
                  data-testid="bt-device"
                  className="lb-row lb-focus group flex w-full cursor-pointer items-center gap-2.5 px-2 py-[6px] text-start"
                  style={{ borderRadius: INNER, color: "var(--lb-text)", opacity: busyId && !isBusy ? 0.55 : 1 }}
                  onClick={() => toggleConnect(d)}
                  onKeyDown={(e) => {
                    if (e.target !== e.currentTarget) return;
                    if (e.key === "Enter" || e.key === " ") {
                      e.preventDefault();
                      toggleConnect(d);
                    }
                  }}
                >
                  <Icon size={16} strokeWidth={STROKE} className="shrink-0" style={{ color: d.connected ? "var(--lb-accent)" : "var(--lb-muted)" }} />
                  <span className="min-w-0 flex-1">
                    <span className="block truncate text-[12px] font-medium">{d.name}</span>
                    <span className="block text-[10.5px] lb-muted">{statusText}</span>
                  </span>
                  <button
                    type="button"
                    data-testid="bt-unpair"
                    className="lb-icon-btn lb-focus h-6 w-6 shrink-0 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
                    style={{ borderRadius: INNER - 4, color: "var(--lb-muted)" }}
                    aria-label={t("common.remove")}
                    title={t("common.remove")}
                    disabled={busyId !== null}
                    onClick={(e) => {
                      e.stopPropagation();
                      unpair(d);
                    }}
                  >
                    <Trash2 size={12} strokeWidth={2.1} />
                  </button>
                  <button
                    type="button"
                    data-testid="bt-connect-btn"
                    className="lb-focus shrink-0 cursor-pointer border-none px-2.5 py-1 text-[11px] font-semibold"
                    style={{
                      borderRadius: INNER - 4,
                      background: d.connected ? "rgb(255 255 255 / 0.1)" : "var(--lb-accent)",
                      color: d.connected ? "var(--lb-text)" : "#fff",
                    }}
                    disabled={busyId !== null}
                    onClick={(e) => {
                      e.stopPropagation();
                      toggleConnect(d);
                    }}
                  >
                    {isBusy ? "…" : d.connected ? t("net.disconnect") : t("net.connect")}
                  </button>
                </div>
              );
            })}
          </div>
          {(nearby.length > 0 || scanning) && (
            <div role="list" aria-label={t("bt.nearby")} aria-busy={scanning}>
              <div className="px-2 pb-0.5 pt-2 text-[10.5px] font-semibold uppercase tracking-wide lb-muted">{t("bt.nearby")}</div>
              {scanning && <div className="px-2 py-[5px] text-[11px] lb-muted">{t("bt.searching")}</div>}
              {nearby.map((d) => {
                const Icon = BT_ICONS[d.kind] ?? Bluetooth;
                const isBusy = busyId === d.id;
                return (
                  <div
                    key={d.id}
                    role="button"
                    tabIndex={busyId !== null ? -1 : 0}
                    data-testid="bt-nearby"
                    className="lb-row lb-focus flex cursor-pointer items-center gap-2.5 px-2 py-[6px]"
                    style={{ borderRadius: INNER, opacity: busyId && !isBusy ? 0.55 : 1 }}
                    onClick={() => pair(d)}
                    onKeyDown={(e) => {
                      if (e.target !== e.currentTarget) return;
                      if (e.key === "Enter" || e.key === " ") {
                        e.preventDefault();
                        pair(d);
                      }
                    }}
                  >
                    <Icon size={16} strokeWidth={STROKE} className="shrink-0 lb-muted" />
                    <span className="min-w-0 flex-1 truncate text-[12px] font-medium">{d.name}</span>
                    <button
                      type="button"
                      className="lb-focus shrink-0 cursor-pointer border-none px-2.5 py-1 text-[11px] font-semibold"
                      style={{ borderRadius: INNER - 4, background: "var(--lb-accent)", color: "#fff" }}
                      disabled={busyId !== null}
                      onClick={(e) => {
                        e.stopPropagation();
                        pair(d);
                      }}
                    >
                      {isBusy ? "…" : t("bt.pair")}
                    </button>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}
      {error && devices && (
        <div className="px-2.5 pt-1.5 text-[11px] leading-snug" style={{ color: "var(--lb-red)" }}>
          {error}
        </div>
      )}
    </div>
  );
}

export function SystemMenuBody({ onClose }: { onClose: () => void }) {
  const { t } = useI18n();
  const settings = useSettings();
  const { state, toggle, busy, last } = useRadios();
  const [confirm, setConfirm] = useState<"restart" | "shutdown" | null>(null);
  const [view, setView] = useState<"main" | "winx" | "wifi" | "bluetooth">("main");
  const [powerOpen, setPowerOpen] = useState(false);
  const [powerMenu, setPowerMenu] = useState(false);
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState(0);
  const [results, setResults] = useState<AppHit[]>([]);
  const [pinned, setPinned] = useState<{ name: string; path: string; iconKey: string }[]>([]);
  const [userName, setUserName] = useState("");
  const [cellMenu, setCellMenu] = useState<{ x: number; y: number; path: string; name: string } | null>(null);
  const firstRef = useRef<HTMLDivElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);

  useEffect(() => {
    if (view === "main") searchRef.current?.focus({ preventScroll: true });
    else if (view === "winx") firstRef.current?.querySelector<HTMLButtonElement>("button")?.focus({ preventScroll: true });
  }, [view]);

  useEffect(() => {
    void ipc
      .listApps()
      .then((apps) => setPinned(apps.flatMap((a) => (a.pinnedPath ? [{ name: a.name, path: a.pinnedPath, iconKey: a.iconKey }] : [])).slice(0, PINNED_MAX)))
      .catch(() => undefined);
    void ipc.userDisplayName().then(setUserName).catch(() => undefined);
  }, []);

  useEffect(() => {
    const q = query.trim();
    if (!q) return;
    let alive = true;
    const timer = window.setTimeout(() => {
      void ipc
        .searchInstalledApps(q)
        .then((r) => alive && setResults(r))
        .catch(() => alive && setResults([]));
    }, 50);
    return () => {
      alive = false;
      window.clearTimeout(timer);
    };
  }, [query]);

  const winx = (id: string, label: string) => {
    onClose();
    ipc.openWinxItem(id).catch((err) => {
      void ipc.pushToast({ id: `winx-${id}`, kind: "system", title: t("sysmenu.failed", { action: label }), subtitle: errorMessage(err) });
    });
  };

  const settingsPage = (uri: string) => {
    onClose();
    void ipc.openTarget(uri).catch(() => undefined);
  };

  const power = (kind: PowerKind) => {
    onClose();
    ipc.powerAction(kind).catch((err) => {
      void ipc.pushToast({ id: `power-${kind}`, kind: "system", title: t("sysmenu.failed", { action: t(`sysmenu.${kind}`) }), subtitle: errorMessage(err) });
    });
  };

  const networkType = last?.networkType ?? "disconnected";
  const wifi = state("wifi");
  const wifiStatus = wifi === null ? t("sysmenu.unavailable") : networkType === "wifi" ? (last?.networkAdapter ? `${t("sysmenu.connected")} · ${last.networkAdapter}` : t("sysmenu.connected")) : wifi ? t("sysmenu.on") : t("sysmenu.off");
  const ethernet = networkType === "ethernet";
  const bluetooth = state("bluetooth");

  const powerItems: { kind: PowerKind; icon: LucideIcon }[] = [
    { kind: "lock", icon: Lock },
    { kind: "sleep", icon: MoonStar },
    { kind: "restart", icon: RotateCcw },
    { kind: "shutdown", icon: Power },
  ];

  // Layered Escape (bubble phase so inline Wi-Fi password & Bluetooth PIN inputs handle Escape first).
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || e.defaultPrevented || e.isComposing) return;
      if (cellMenu) {
        e.preventDefault();
        e.stopPropagation();
        setCellMenu(null);
      } else if (confirm) {
        e.preventDefault();
        e.stopPropagation();
        setConfirm(null);
      } else if (powerMenu) {
        e.preventDefault();
        e.stopPropagation();
        setPowerMenu(false);
      } else if (view !== "main") {
        e.preventDefault();
        e.stopPropagation();
        setView("main");
      }
    };
    document.addEventListener("keydown", onKey);
    return () => document.removeEventListener("keydown", onKey);
  }, [cellMenu, confirm, powerMenu, view]);

  if (view === "wifi") return <WifiView radioOn={wifi} onBack={() => setView("main")} openPage={settingsPage} radio={{ on: wifi, busy: busy === "wifi", onToggle: () => void toggle("wifi") }} />;
  if (view === "bluetooth") return <BluetoothView radioOn={bluetooth} onBack={() => setView("main")} openPage={settingsPage} radio={{ on: bluetooth, busy: busy === "bluetooth", onToggle: () => void toggle("bluetooth") }} />;

  if (view === "winx") {
    return (
      <div role="dialog" aria-label={t("sysmenu.winx")} data-testid="winx-menu" ref={firstRef}>
        <button data-testid="winx-back" className="lb-row lb-focus flex w-full items-center gap-2 border-none bg-transparent px-2 py-1.5 text-start" style={{ borderRadius: INNER }} onClick={() => setView("main")}>
          <ArrowLeft size={15} strokeWidth={STROKE} className="rtl-flip shrink-0 lb-muted" />
          <span className="text-[12px] font-semibold">{t("sysmenu.winx")}</span>
        </button>
        <Separator />
        {WINX.map((id, i) => (id ? <WinxRow key={id} testId={`winx-${id}`} label={t(`winx.${id}`)} onClick={() => winx(id, t(`winx.${id}`))} /> : <Separator key={`sep-${i}`} />))}
        <WinxRow testId="winx-power" label={t("winx.power")} chevron expanded={powerOpen} onClick={() => setPowerOpen((o) => !o)} />
        {powerOpen && (
          <div className="ps-3" role="group" aria-label={t("winx.power")}>
            {confirm ? (
              <div data-testid="sysmenu-confirm" className="px-1.5 pb-1 pt-1.5" role="alertdialog" aria-label={t(`sysmenu.${confirm}`)}>
                <div className="pb-2.5 text-[12px] leading-snug">{confirm === "restart" ? t("sysmenu.confirmRestart") : t("sysmenu.confirmShutdown")}</div>
                <div className="flex items-center justify-end gap-3">
                  <button className="lb-focus border-none bg-transparent px-1 py-1 text-[12px] lb-muted" onClick={() => setConfirm(null)} autoFocus>
                    {t("sysmenu.cancel")}
                  </button>
                  <button data-testid="sysmenu-confirm-ok" className="lb-focus border-none px-3 py-1.5 text-[12px] font-semibold" style={{ borderRadius: INNER - 2, background: "var(--lb-red)", color: "#fff" }} onClick={() => power(confirm)}>
                    {t(`sysmenu.${confirm}`)}
                  </button>
                </div>
              </div>
            ) : (
              <>
                <WinxRow testId="winx-signout" label={t("winx.signout")} onClick={() => winx("signout", t("winx.signout"))} />
                <WinxRow testId="winx-sleep" label={t("sysmenu.sleep")} onClick={() => power("sleep")} />
                <WinxRow testId="winx-shutdown" label={t("sysmenu.shutdown")} onClick={() => setConfirm("shutdown")} />
                <WinxRow testId="winx-restart" label={t("sysmenu.restart")} onClick={() => setConfirm("restart")} />
              </>
            )}
          </div>
        )}
        <WinxRow testId="winx-desktop" label={t("winx.desktop")} onClick={() => winx("desktop", t("winx.desktop"))} />
      </div>
    );
  }

  const launch = (path: string, admin = false) => {
    onClose();
    (admin && canElevate(path) ? ipc.launchAppAdmin(path) : ipc.launchApp(path)).catch((err) =>
      void ipc.pushToast({ id: `launch-${path}`, kind: "system", title: t("sysmenu.failed", { action: path }), subtitle: errorMessage(err) }),
    );
  };
  const hits = query.trim() ? results : null;
  const cellProps = (path: string, name: string) => ({
    onClick: (e: React.MouseEvent) => launch(path, e.ctrlKey && e.shiftKey),
    onContextMenu: (e: React.MouseEvent) => {
      e.preventDefault();
      e.stopPropagation();
      setCellMenu({ x: e.clientX, y: e.clientY, path, name });
    },
  });

  return (
    <div
      role="dialog"
      aria-label={t("sysmenu.title")}
      data-testid="system-menu"
      className="relative"
      onPointerDown={(e) => {
        if (!powerMenu) return;
        const target = e.target as Element;
        if (!target.closest('[data-testid="sysmenu-power-menu"], [data-testid="sysmenu-power"]')) {
          setPowerMenu(false);
          setConfirm(null);
        }
      }}
    >
      <label className="flex h-10 items-center gap-2.5 rounded-full px-4" style={{ background: "rgb(0 0 0 / 0.22)", boxShadow: "inset 0 1px 2px rgb(0 0 0 / 0.35), inset 0 0 0 1px rgb(255 255 255 / 0.1)" }}>
        <Search size={16} strokeWidth={2.2} className="shrink-0" style={{ color: "var(--lb-accent)" }} />
        <input
          ref={searchRef}
          data-testid="sysmenu-search"
          value={query}
          spellCheck={false}
          placeholder={t("sysmenu.searchPlaceholder")}
          aria-label={t("sysmenu.searchPlaceholder")}
          className="min-w-0 flex-1 border-none bg-transparent text-[13px] outline-none placeholder:text-[var(--lb-muted)]"
          style={{ color: "var(--lb-text)" }}
          onChange={(e) => {
            const v = e.target.value;
            setQuery(v);
            if (!v.trim()) setResults([]);
            setSelected(0);
          }}
          onKeyDown={(e) => {
            if (e.nativeEvent.isComposing) return;
            const count = Math.min(hits?.length ?? 0, PINNED_MAX);
            if (count) {
              if (e.key === "ArrowDown") {
                e.preventDefault();
                setSelected((i) => (i + 6 < count ? i + 6 : i % 6));
              } else if (e.key === "ArrowUp") {
                e.preventDefault();
                setSelected((i) => (i - 6 >= 0 ? i - 6 : Math.min(count - 1, i + Math.floor((count - 1 - i) / 6) * 6)));
              } else if (e.key === "ArrowRight" && e.currentTarget.selectionStart === query.length) {
                e.preventDefault();
                setSelected((i) => (i + 1) % count);
              } else if (e.key === "ArrowLeft" && e.currentTarget.selectionStart === 0) {
                e.preventDefault();
                setSelected((i) => (i - 1 + count) % count);
              }
            }
            if (e.key === "Enter" && hits?.[selected]) launch(hits[selected].path, e.ctrlKey && e.shiftKey);
            if (e.key === "Escape" && query) {
              e.preventDefault();
              e.stopPropagation();
              setQuery("");
            }
          }}
        />
      </label>

      <div className="flex items-baseline px-2 pb-1 pt-4">
        <span className="flex-1 text-[13px] font-semibold">{hits ? t("sysmenu.results") : t("sysmenu.pinned")}</span>
        {hits && <kbd className="lb-muted text-[11px]">↑↓ · Enter · Esc</kbd>}
      </div>
      <div className="grid min-h-[150px] grid-cols-6 content-start gap-1" role="list">
        {hits
          ? hits.slice(0, PINNED_MAX).map((hit, i) => <AppCell key={hit.path} testId="sysmenu-hit" name={hit.name} iconKey={hit.path} active={i === selected} {...cellProps(hit.path, hit.name)} />)
          : pinned.map((app) => <AppCell key={app.path} testId="sysmenu-pin" name={app.name} iconKey={app.iconKey} {...cellProps(app.path, app.name)} />)}
        {(hits ? hits.length === 0 : pinned.length === 0) && (
          <div className="col-span-6 px-2 py-6 text-center text-[12px] lb-muted">{hits ? t("search.noResults") : t("sysmenu.noPins")}</div>
        )}
      </div>
      {cellMenu && (
        <ContextMenu
          x={cellMenu.x}
          y={cellMenu.y}
          preferUp={false}
          onClose={() => setCellMenu(null)}
          items={[
            { id: "admin", label: t("apps.runAsAdmin"), icon: ShieldCheck, disabled: !canElevate(cellMenu.path), onSelect: () => launch(cellMenu.path, true) },
            uninstallItem(cellMenu.path, cellMenu.name, (message) => void ipc.pushToast({ id: `uninstall-${cellMenu.path}`, kind: "system", title: message }), onClose),
          ]}
        />
      )}

      <div className="mt-2 grid grid-cols-2 gap-1.5" role="group" aria-label={t("sysmenu.appearance")}>
        {ethernet ? (
          <OptionRow
            testId="sysmenu-ethernet"
            icon={EthernetPort}
            label={t("sysmenu.ethernet")}
            title={`${t("sysmenu.ethernet")} · ${t("sysmenu.connected")}`}
            active={ethernet}
            onClick={() => (wifi === null ? settingsPage("ms-settings:network-ethernet") : setView("wifi"))}
            onMore={wifi === null ? undefined : () => setView("wifi")}
            moreLabel={t("net.networks")}
          />
        ) : (
          <OptionRow
            testId="sysmenu-wifi"
            icon={wifi === false ? WifiOff : Wifi}
            label={t("sysmenu.wifi")}
            title={`${t("sysmenu.wifi")} · ${wifiStatus}`}
            checked={wifi}
            busy={busy === "wifi"}
            onClick={() => void toggle("wifi")}
            onMore={() => setView("wifi")}
            moreLabel={t("net.networks")}
          />
        )}
        <OptionRow
          testId="sysmenu-bluetooth"
          icon={Bluetooth}
          label={t("sysmenu.bluetooth")}
          title={`${t("sysmenu.bluetooth")} · ${bluetooth === null ? t("sysmenu.unavailable") : bluetooth ? t("sysmenu.on") : t("sysmenu.off")}`}
          checked={bluetooth}
          busy={busy === "bluetooth"}
          onClick={() => void toggle("bluetooth")}
          onMore={() => setView("bluetooth")}
          moreLabel={t("bt.devices")}
        />
        <OptionRow testId="sysmenu-clear" icon={PanelsTopLeft} label={t("sysmenu.clear")} title={t("sysmenu.clearHint")} checked={settings?.clearMode ?? false} onClick={() => void patchSettings((x) => ({ ...x, clearMode: !x.clearMode }))} />
        <OptionRow testId="sysmenu-ambiance" icon={Music2} label={t("sysmenu.ambiance")} title={t("sysmenu.ambianceHint")} checked={settings?.musicAmbiance ?? false} onClick={() => void patchSettings((x) => ({ ...x, musicAmbiance: !x.musicAmbiance }))} />
        <OptionRow testId="sysmenu-dnd" icon={Moon} label={t("sysmenu.dnd")} title={t("sysmenu.dndHint")} checked={settings?.doNotDisturb ?? false} onClick={() => void patchSettings((x) => ({ ...x, doNotDisturb: !x.doNotDisturb }))} />
        <OptionRow testId="sysmenu-bulge" icon={Droplets} label={t("sysmenu.bulge")} title={t("sysmenu.bulgeHint")} checked={settings?.glassBulge ?? true} onClick={() => void patchSettings((x) => ({ ...x, glassBulge: !(x.glassBulge ?? true) }))} />
        <OptionRow testId="sysmenu-capture" icon={ScreenShare} label={t("sysmenu.captureVisible")} title={t("sysmenu.captureVisibleHint")} checked={settings?.captureVisible ?? false} onClick={() => void patchSettings((x) => ({ ...x, captureVisible: !x.captureVisible }))} />
        <OptionRow testId="sysmenu-windows-settings" icon={Settings} label={t("sysmenu.windowsSettings")} title={t("sysmenu.windowsSettings")} onClick={() => settingsPage("ms-settings:")} />
      </div>

      <div className="-mx-[14px] -mb-[14px] mt-3 flex items-center gap-1 px-4 py-2.5" style={{ background: "rgb(0 0 0 / 0.2)", borderTop: "1px solid rgb(255 255 255 / 0.08)", borderRadius: `0 0 ${RADIUS}px ${RADIUS}px` }}>
        <button data-testid="sysmenu-account" className="lb-row lb-focus flex min-w-0 items-center gap-2.5 border-none bg-transparent py-1 ps-1 pe-3" style={{ borderRadius: 999, color: "var(--lb-text)" }} title={t("sysmenu.account")} onClick={() => settingsPage("ms-settings:yourinfo")}>
          <span className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full" style={{ background: "rgb(255 255 255 / 0.85)", color: "#3a3a40" }}>
            <User size={17} strokeWidth={2.2} />
          </span>
          <span className="truncate text-[12.5px] font-medium">{userName}</span>
        </button>
        <span className="flex-1" />
        <FooterButton testId="sysmenu-lucent-settings" icon={SlidersHorizontal} label={t("sysmenu.lucentSettings")} onClick={() => { onClose(); openSettings("general"); }} />
        <FooterButton testId="sysmenu-winx" icon={LayoutGrid} label={t("sysmenu.winx")} onClick={() => setView("winx")} />
        <FooterButton testId="sysmenu-power" icon={Power} label={t("sysmenu.power")} expanded={powerMenu} onClick={() => { setPowerMenu((o) => !o); setConfirm(null); }} />
      </div>

      {powerMenu && (
        <div data-testid="sysmenu-power-menu" role="menu" aria-label={t("sysmenu.power")} className="absolute bottom-[46px] end-0 z-10 w-[220px] p-1.5" style={{ ...SURFACE, padding: 6, borderRadius: 14 }}>
          {confirm ? (
            <div data-testid="sysmenu-confirm" className="px-1.5 pb-1 pt-1.5" role="alertdialog" aria-label={t(`sysmenu.${confirm}`)}>
              <div className="pb-2.5 text-[12px] leading-snug">{confirm === "restart" ? t("sysmenu.confirmRestart") : t("sysmenu.confirmShutdown")}</div>
              <div className="flex items-center justify-end gap-3">
                <button data-testid="sysmenu-confirm-cancel" className="lb-focus border-none bg-transparent px-1 py-1 text-[12px] lb-muted" onClick={() => setConfirm(null)} autoFocus>
                  {t("sysmenu.cancel")}
                </button>
                <button data-testid="sysmenu-confirm-ok" className="lb-focus border-none px-3 py-1.5 text-[12px] font-semibold" style={{ borderRadius: 8, background: "var(--lb-red)", color: "#fff" }} onClick={() => power(confirm)}>
                  {t(`sysmenu.${confirm}`)}
                </button>
              </div>
            </div>
          ) : (
            powerItems.map(({ kind, icon: Icon }) => (
              <button
                key={kind}
                role="menuitem"
                data-testid={`sysmenu-${kind}`}
                className="lb-row lb-focus flex w-full items-center gap-2.5 border-none bg-transparent px-2.5 py-2 text-start"
                style={{ borderRadius: 8, color: kind === "shutdown" ? "var(--lb-red)" : "var(--lb-text)" }}
                onClick={() => (kind === "restart" || kind === "shutdown" ? setConfirm(kind) : power(kind))}
              >
                <Icon size={16} strokeWidth={STROKE} />
                <span className="text-[12.5px]">{kind === "sleep" ? t("sysmenu.sleepFull") : t(`sysmenu.${kind}`)}</span>
              </button>
            ))
          )}
        </div>
      )}
    </div>
  );
}

/** Real glass under the Start menu (glass themes). */
export function MenuGlass() {
  const ref = useRef<HTMLDivElement | null>(null);
  const [state, setState] = useState<BackdropState>("pending");
  useEffect(() => {
    const card = ref.current?.parentElement;
    if (!card) return;
    let timer = 0;
    const send = () => {
      window.clearTimeout(timer);
      timer = window.setTimeout(() => {
        const r = card.getBoundingClientRect();
        if (!isExtraDock) void ipc.setMenuBackdrop([r.left, r.top, r.width, r.height]).catch(() => undefined);
      }, 180);
    };
    const observer = new ResizeObserver(send);
    observer.observe(card);
    send();
    return () => {
      window.clearTimeout(timer);
      observer.disconnect();
      void ipc.setMenuBackdrop(null).catch(() => undefined);
    };
  }, []);
  return (
    <div ref={ref} aria-hidden data-state={state} className="lb-menu-glass lb-glass-rim pointer-events-none overflow-hidden" style={{ position: "absolute", inset: 0, borderRadius: RADIUS }}>
      <PanelBackdrop onState={setState} />
      <div className="lb-menu-glass-veil absolute inset-0" />
    </div>
  );
}

export default function SystemMenuPopoverContent({ glass, onClose }: { glass: boolean; onClose: () => void }) {
  return (
    <>
      {glass && <MenuGlass />}
      <div className="relative">
        <SystemMenuBody onClose={onClose} />
      </div>
    </>
  );
}
