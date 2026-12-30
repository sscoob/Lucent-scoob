// Native-styled glass context menu with one level of submenus. While open, the whole dock
// window captures the cursor so clicking anywhere outside dismisses it.

import { Check, ChevronRight, type LucideIcon } from "lucide-react";
import { useEffect, useLayoutEffect, useRef, useState, type CSSProperties } from "react";
import { createPortal } from "react-dom";
import { pushEscapeHandler } from "./ui";
import { useCapture } from "../lib/hitRegions";
import { isRtl } from "../lib/rtl";
import { noteAction, safeId } from "../lib/reportErrors";

export interface MenuItem {
  id: string;
  label: string;
  icon?: LucideIcon;
  checked?: boolean;
  danger?: boolean;
  disabled?: boolean;
  separatorBefore?: boolean;
  submenu?: MenuItem[];
  onSelect?: () => void;
}

/** Menu width that fits its longest label (French labels run longer than English ones). */
function menuWidth(items: MenuItem[], min: number): number {
  const longest = items.reduce((n, item) => Math.max(n, item.label.length), 0);
  return Math.min(window.innerWidth - 16, 340, Math.max(min, Math.round(longest * 6.4) + 62));
}

function MenuList(props: { items: MenuItem[]; onClose: () => void; onBack?: () => void; style: CSSProperties; listRef?: React.RefObject<HTMLDivElement | null> }) {
  const { items, onClose, onBack, style, listRef } = props;
  const [openSub, setOpenSub] = useState<string | null>(null);
  const [subStyle, setSubStyle] = useState<CSSProperties>({});
  const rowRefs = useRef(new Map<string, HTMLButtonElement>());
  const internalRef = useRef<HTMLDivElement | null>(null);
  const activeListRef = listRef ?? internalRef;

  const openSubmenu = (item: MenuItem) => {
    const row = rowRefs.current.get(item.id);
    if (!row || !item.submenu) return;
    const r = row.getBoundingClientRect();
    const width = menuWidth(item.submenu, 190);
    const height = item.submenu.reduce((sum, child) => sum + 30 + (child.separatorBefore ? 9 : 0), 14);
    // Opens toward the reading end (left in RTL), on the other side when it would leave the screen.
    const after = isRtl() ? r.left - width - 4 : r.right + 4;
    const before = isRtl() ? r.right + 4 : r.left - width - 4;
    const left = after < 8 || after + width > window.innerWidth - 8 ? Math.max(8, Math.min(before, window.innerWidth - width - 8)) : after;
    const top = Math.max(8, Math.min(r.top - 6, window.innerHeight - height - 8));
    setSubStyle({ left, top, width });
    setOpenSub(item.id);
  };

  useEffect(() => {
    if (!onBack) return;
    return pushEscapeHandler((e) => {
      e.preventDefault();
      e.stopPropagation();
      onBack();
      return true;
    });
  }, [onBack]);

  useEffect(() => {
    const first = items.find((i) => !i.disabled);
    if (first) rowRefs.current.get(first.id)?.focus({ preventScroll: true });
    // Only focus when this list mounts.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const enabledButtons = () => items.filter((i) => !i.disabled).map((i) => rowRefs.current.get(i.id)).filter((b): b is HTMLButtonElement => !!b);

  const onKeyDown = (e: React.KeyboardEvent<HTMLDivElement>) => {
    const btns = enabledButtons();
    if (!btns.length) return;
    const idx = btns.indexOf(document.activeElement as HTMLButtonElement);
    const forwardKey = isRtl() ? "ArrowLeft" : "ArrowRight";
    const backKey = isRtl() ? "ArrowRight" : "ArrowLeft";
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      e.stopPropagation();
      const next = idx < 0 ? 0 : (idx + (e.key === "ArrowDown" ? 1 : -1) + btns.length) % btns.length;
      btns[next].focus({ preventScroll: true });
    } else if (e.key === "Home" || e.key === "End") {
      e.preventDefault();
      e.stopPropagation();
      btns[e.key === "Home" ? 0 : btns.length - 1].focus({ preventScroll: true });
    } else if (e.key === forwardKey) {
      const activeItem = items.find((i) => rowRefs.current.get(i.id) === document.activeElement);
      if (activeItem?.submenu) {
        e.preventDefault();
        e.stopPropagation();
        openSubmenu(activeItem);
      }
    } else if (e.key === backKey && onBack) {
      e.preventDefault();
      e.stopPropagation();
      onBack();
    } else if (e.key === "Escape" && onBack) {
      e.preventDefault();
      e.stopPropagation();
      onBack();
    }
  };

  const closeSubTimer = useRef(0);
  useEffect(() => () => window.clearTimeout(closeSubTimer.current), []);
  const subItems = openSub ? (items.find((i) => i.id === openSub)?.submenu ?? []) : [];

  return (
    <>
      <div
        ref={activeListRef}
        role="menu"
        className="lb-menu lb-pop lb-thin-scroll fixed z-[100] max-h-[calc(100dvh-16px)] overflow-y-auto py-1.5"
        onWheel={(e) => e.stopPropagation()}
        onKeyDown={onKeyDown}
        style={{ ...style, color: "var(--lb-text)" }}
        onContextMenu={(e) => e.preventDefault()}
      >
        {items.map((item) => (
          <div key={item.id}>
            {item.separatorBefore && <div className="mx-2 my-1 h-px" style={{ background: "var(--lb-track)" }} />}
            <button
              ref={(el) => {
                if (el) rowRefs.current.set(item.id, el);
                else rowRefs.current.delete(item.id);
              }}
              role="menuitem"
              disabled={item.disabled}
              className="mx-1.5 flex h-[30px] w-[calc(100%-12px)] items-center gap-2 rounded-[calc(var(--lb-menu-radius)-6px)] border-none bg-transparent px-2 text-start"
              style={{
                color: item.danger ? "var(--lb-red)" : item.disabled ? "var(--lb-faint)" : "inherit",
                background: openSub === item.id ? "var(--lb-card-hover)" : undefined,
              }}
              onMouseEnter={(e) => {
                (e.currentTarget as HTMLButtonElement).style.background = "var(--lb-card-hover)";
                window.clearTimeout(closeSubTimer.current);
                if (item.submenu) openSubmenu(item);
                else if (openSub) {
                  // Brief hover grace lets diagonal pointer movement reach an open submenu safely.
                  closeSubTimer.current = window.setTimeout(() => setOpenSub(null), 150);
                }
              }}
              onMouseLeave={(e) => {
                if (openSub !== item.id) (e.currentTarget as HTMLButtonElement).style.background = "";
              }}
              onClick={() => {
                if (item.submenu) return openSubmenu(item);
                noteAction(`menu ${safeId(item.id)}`);
                item.onSelect?.();
                onClose();
              }}
            >
              <span className="flex w-4 shrink-0 justify-center">
                {item.checked ? <Check size={13} /> : item.icon ? <item.icon size={14} className="opacity-80" /> : null}
              </span>
              <span className="flex-1 truncate">{item.label}</span>
              {item.submenu && <ChevronRight size={13} className="rtl-flip opacity-60" />}
            </button>
          </div>
        ))}
      </div>
      {openSub && subItems.length > 0 && (
        <MenuList
          items={subItems}
          onClose={onClose}
          onBack={() => {
            const id = openSub;
            setOpenSub(null);
            if (id) rowRefs.current.get(id)?.focus({ preventScroll: true });
          }}
          style={subStyle}
        />
      )}
    </>
  );
}

export function ContextMenu(props: { x: number; y: number; items: MenuItem[]; onClose: () => void; preferUp: boolean }) {
  const { x, y, items, onClose, preferUp } = props;
  const ref = useRef<HTMLDivElement | null>(null);
  const width = menuWidth(items, 230);
  const [style, setStyle] = useState<CSSProperties>({ left: x, top: y, width, visibility: "hidden" });
  useCapture(true);

  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    const h = el.offsetHeight;
    const w = width;
    const left = Math.min(Math.max(8, x), window.innerWidth - w - 8);
    const top = Math.max(8, Math.min(window.innerHeight - h - 8, preferUp ? y - h - 4 : y + 4));
    setStyle({ left, top, width: w });
  }, [x, y, preferUp, items, width]);

  useEffect(() => {
    const onDown = (e: PointerEvent) => {
      const target = e.target as HTMLElement;
      if (target.closest('[role="menu"]')) return;
      onClose();
    };
    const offEsc = pushEscapeHandler((e) => {
      e.preventDefault();
      e.stopPropagation();
      onClose();
      return true;
    });
    const onBlur = () => onClose();
    // Defer so the opening right-click doesn't immediately close the menu.
    const t = window.setTimeout(() => {
      document.addEventListener("pointerdown", onDown, true);
      document.addEventListener("contextmenu", onDown as unknown as EventListener, true);
    }, 0);
    window.addEventListener("blur", onBlur);
    return () => {
      window.clearTimeout(t);
      document.removeEventListener("pointerdown", onDown, true);
      document.removeEventListener("contextmenu", onDown as unknown as EventListener, true);
      offEsc();
      window.removeEventListener("blur", onBlur);
    };
  }, [onClose]);

  // Portaled: a transformed / backdrop-filtered ancestor (dock slot, launcher popover) would make `fixed` relative to it.
  return createPortal(<MenuList items={items} onClose={onClose} style={style} listRef={ref} />, document.body);
}
