// Overlay windows (dock, toast): no native tooltips. WebView2 shows a `title` in its own top-most window, which
// flashed as a dark box at the screen edge each time the dock re-rendered or slid away under it (#32). Every
// `title` is moved to `data-tip` (and an accessible name / description), and shown by this label, drawn inside
// the page: it goes away with the dock and never opens a window.

const DELAY_MS = 600;
const GAP = 8;

/** Name from the title when the element has none, else a description (title's own accessibility mapping). */
function moveTitle(el: Element): void {
  const title = el.getAttribute("title");
  if (title === null) return;
  el.removeAttribute("title");
  if (!title) return el.removeAttribute("data-tip");
  el.setAttribute("data-tip", title);
  if (!el.hasAttribute("aria-label") && !el.textContent?.trim()) el.setAttribute("aria-label", title);
  else if (el.getAttribute("aria-label") !== title) el.setAttribute("aria-description", title);
}

export function installTooltips(): () => void {
  const scan = (root: Element) => {
    moveTitle(root);
    root.querySelectorAll("[title]").forEach(moveTitle);
  };
  scan(document.body);
  const observer = new MutationObserver((records) => {
    for (const r of records) {
      if (r.type === "attributes") {
        const el = r.target as Element;
        if (el.hasAttribute("title")) moveTitle(el);
      } else {
        r.addedNodes.forEach((n) => n instanceof Element && scan(n));
      }
    }
  });
  observer.observe(document.body, { subtree: true, childList: true, attributes: true, attributeFilter: ["title"] });

  const tip = document.createElement("div");
  tip.className = "lb-tip";
  tip.setAttribute("role", "tooltip");
  tip.hidden = true;
  document.body.append(tip);
  let timer = 0;
  let current: HTMLElement | null = null;

  const hide = () => {
    window.clearTimeout(timer);
    current = null;
    tip.hidden = true;
  };
  const shouldSkip = (el: HTMLElement): boolean => {
    // Horizontal dock icons already show their name in the magnifier's label; vertical docks rely on tooltips.
    if (el.closest("[data-mag]") && !el.closest('.lb-pill[data-orient="vertical"]')) return true;
    // Active popover trigger: never float a tooltip over an open menu/flyout.
    if (el.getAttribute("aria-expanded") === "true") return true;
    // Don't show dock-bar tooltips behind an open popover or hover window preview card.
    if (el.closest(".lb-pill") && document.querySelector(".lb-pop:not([inert]), .lb-preview-card")) return true;
    // Inside popovers & context menus, skip redundant tooltips on elements that already display
    // their full non-truncated text (keep tooltips for icon-only buttons and truncated labels).
    if (el.closest('.lb-pop, [role="menu"]')) {
      const text = el.textContent?.trim() ?? "";
      if (text && el.scrollWidth <= el.clientWidth + 1 && (el.dataset.tip === text || el.matches(".lb-row"))) return true;
    }
    return false;
  };
  const show = (el: HTMLElement) => {
    // Gone, hidden, or suppressed while an overlay opened meanwhile.
    if (!el.isConnected || document.documentElement.dataset.hidden === "true" || shouldSkip(el)) return;
    tip.textContent = el.dataset.tip ?? "";
    if (!tip.textContent) return;
    tip.hidden = false;
    const r = el.getBoundingClientRect();
    const t = tip.getBoundingClientRect();
    // Above the element (toward the screen centre for a bottom dock), below when there is no room.
    const top = r.top - t.height - GAP >= 0 ? r.top - t.height - GAP : r.bottom + GAP;
    const left = Math.min(Math.max(4, r.left + r.width / 2 - t.width / 2), window.innerWidth - t.width - 4);
    tip.style.transform = `translate(${Math.round(left)}px, ${Math.round(top)}px)`;
  };
  const over = (e: PointerEvent) => {
    const el = (e.target as Element | null)?.closest?.<HTMLElement>("[data-tip]") ?? null;
    if (el === current) return;
    hide();
    if (!el || shouldSkip(el)) return;
    current = el;
    timer = window.setTimeout(() => show(el), DELAY_MS);
  };
  document.addEventListener("pointerover", over, true);
  document.addEventListener("pointerdown", hide, true);
  document.addEventListener("keydown", hide, true);
  document.addEventListener("wheel", hide, { capture: true, passive: true });
  document.documentElement.addEventListener("pointerleave", hide);
  window.addEventListener("blur", hide);
  return () => {
    observer.disconnect();
    hide();
    tip.remove();
    document.removeEventListener("pointerover", over, true);
    document.removeEventListener("pointerdown", hide, true);
    document.removeEventListener("keydown", hide, true);
    document.removeEventListener("wheel", hide, { capture: true });
    document.documentElement.removeEventListener("pointerleave", hide);
    window.removeEventListener("blur", hide);
  };
}
