// Interactive-region bookkeeping for click-through overlay windows (dock + toast).
// Every registered element's bounding box (physical px) is sent to the backend, which toggles
// set_ignore_cursor_events as the cursor enters/leaves them. "Capture" mode makes the entire
// window interactive (drags, open context menus). "Hold" tells the auto-hide engine to keep the dock
// shown: a flyout / preview / menu is open or a text field has focus.

import { useEffect, type RefObject } from "react";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { ipc, subscribe, type HitRect } from "./ipc";

const elements = new Set<HTMLElement>();
const holdElements = new Set<HTMLElement>();
let captureCount = 0;
let lastRects: HitRect[] = [];
let lastCapture = false;
let lastHold = false;
let lastCssWidth = -1;
let hasSent = false;
let frame = 0;
let started = false;

function sameRects(a: HitRect[], b: HitRect[]): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) {
    const x = a[i];
    const y = b[i];
    if (x[0] !== y[0] || x[1] !== y[1] || x[2] !== y[2] || x[3] !== y[3]) return false;
  }
  return true;
}

function flush(): void {
  frame = 0;
  // CSS px: the backend maps them with the window's real client width, so a stale or zoomed
  // devicePixelRatio (dock moved to a screen with another scale) can no longer shift the right side.
  const rects: HitRect[] = [];
  for (const el of elements) {
    if (!el.isConnected) continue;
    const r = el.getBoundingClientRect();
    if (r.width <= 0 || r.height <= 0) continue;
    rects.push([r.left, r.top, r.width, r.height]);
  }
  const capture = captureCount > 0;
  const active = document.activeElement;
  // Only fields you type in hold the dock: a file / checkbox / colour input keeps focus after use (the image
  // frame's file picker did) and would keep an auto-hiding dock shown forever.
  const textInput = active instanceof HTMLInputElement && !["file", "checkbox", "radio", "button", "submit", "range", "color"].includes(active.type);
  const typing = document.hasFocus() && (textInput || active instanceof HTMLTextAreaElement);
  let hold = capture || typing;
  if (!hold) {
    for (const el of holdElements) {
      if (el.isConnected) {
        hold = true;
        break;
      }
    }
  }
  const cssWidth = window.innerWidth;
  if (hasSent && capture === lastCapture && hold === lastHold && cssWidth === lastCssWidth && sameRects(rects, lastRects)) return;
  hasSent = true;
  lastRects = rects;
  lastCapture = capture;
  lastHold = hold;
  lastCssWidth = cssWidth;
  void ipc.setHitRegions(rects, capture, hold, cssWidth).catch(() => {
    hasSent = false;
  });
}

export function scheduleHitFlush(): void {
  if (!frame) frame = requestAnimationFrame(flush);
}

let sharedRo: ResizeObserver | null = null;
const LAYOUT_TRANSITION_PROPS = new Set(["transform", "width", "height", "top", "bottom", "left", "right", "padding", "margin"]);

function ensureStarted(): void {
  if (started) return;
  started = true;
  // Event-driven updates + 15 s safety net while visible (ResizeObserver/transitionend/dock:layout handle live updates).
  window.setInterval(() => document.documentElement.dataset.hidden !== "true" && scheduleHitFlush(), 15_000);
  window.addEventListener("resize", scheduleHitFlush);
  window.addEventListener("transitionend", (e) => {
    if (LAYOUT_TRANSITION_PROPS.has(e.propertyName)) scheduleHitFlush();
  });
  window.addEventListener("animationend", scheduleHitFlush);
  window.addEventListener("focusin", scheduleHitFlush);
  window.addEventListener("focusout", scheduleHitFlush);
  window.addEventListener("blur", scheduleHitFlush);
  // Backend watchdog (window_manager `StaleHold`): a hold outlived the pointer, the buttons and focus. A synthetic
  // blur closes everything that listens for it: popovers, menus, the tray overflow, previews, magnification, drags.
  const label = getCurrentWindow().label;
  subscribe("dock:release-holds", (target) => {
    if (target === label) window.dispatchEvent(new Event("blur"));
  });
  subscribe("dock:layout", scheduleHitFlush);
}

/** `hold`: while registered, the element keeps an auto-hiding dock shown (flyouts, previews). */
export function registerHitElement(el: HTMLElement, hold = false): () => void {
  ensureStarted();
  elements.add(el);
  if (hold) holdElements.add(el);
  sharedRo ??= new ResizeObserver(scheduleHitFlush);
  sharedRo.observe(el);
  scheduleHitFlush();
  return () => {
    sharedRo?.unobserve(el);
    elements.delete(el);
    holdElements.delete(el);
    scheduleHitFlush();
  };
}

/** Make the whole window interactive until the returned release function is called. */
export function pushCapture(): () => void {
  ensureStarted();
  captureCount += 1;
  scheduleHitFlush();
  let released = false;
  return () => {
    if (released) return;
    released = true;
    captureCount = Math.max(0, captureCount - 1);
    scheduleHitFlush();
  };
}

/**
 * `pushCapture` for a pointer drag: `end` also runs on a window-level pointerup / pointercancel / blur, so a drag
 * whose element lost its pointer capture or unmounted still ends. Otherwise the whole dock window stayed
 * interactive (clicks on the desktop under it lost) and auto-hide stayed held. `end` must be idempotent.
 */
export function pushDragCapture(end: (e: Event) => void): () => void {
  const release = pushCapture();
  // A move with no button down means the release was lost: cancel (not a drop) instead of keeping the whole window
  // eating clicks (#35, half the screen dead until the dock lost focus).
  const move = (e: PointerEvent) => {
    if ((e.buttons & 1) === 0) end(new Event("pointercancel"));
  };
  window.addEventListener("pointerup", end);
  window.addEventListener("pointercancel", end);
  window.addEventListener("blur", end);
  window.addEventListener("pointermove", move);
  return () => {
    window.removeEventListener("pointerup", end);
    window.removeEventListener("pointercancel", end);
    window.removeEventListener("blur", end);
    window.removeEventListener("pointermove", move);
    release();
  };
}

export function useHitRegion(ref: RefObject<HTMLElement | null>, enabled = true, hold = false): void {
  useEffect(() => {
    const el = ref.current;
    if (!el || !enabled) return;
    return registerHitElement(el, hold);
  }, [ref, enabled, hold]);
}

export function useCapture(active: boolean): void {
  useEffect(() => {
    if (!active) return;
    return pushCapture();
  }, [active]);
}
