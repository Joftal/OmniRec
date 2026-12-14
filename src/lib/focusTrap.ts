import { layerHandlesKey } from "./keyboard.ts";

const FOCUSABLE_SELECTOR = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  '[tabindex]:not([tabindex="-1"])',
  '[contenteditable="true"]',
].join(", ");

export type FocusableElement = {
  focus: (options?: { preventScroll?: boolean }) => void;
  tabIndex?: number;
  getAttribute?: (name: string) => string | null;
  closest?: (selector: string) => Element | null;
  getClientRects?: () => { length: number };
};

export function isFocusableElement(el: FocusableElement): boolean {
  if (typeof el.tabIndex === "number" && el.tabIndex < 0) return false;
  if (el.getAttribute?.("aria-hidden") === "true") return false;
  if (el.closest?.("[inert], [aria-hidden='true']")) return false;
  if (typeof el.getClientRects === "function" && el.getClientRects().length === 0) return false;
  return true;
}

export function getFocusableElements(container: ParentNode): HTMLElement[] {
  return Array.from(container.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR)).filter(
    isFocusableElement,
  );
}

/**
 * Compute the next focus target for a Tab key press inside a modal focus trap.
 * Returns null when the browser's default Tab order should proceed normally.
 */
export function resolveFocusTrapTarget(
  focusables: FocusableElement[],
  active: unknown,
  shiftKey: boolean,
  fallback: FocusableElement,
): FocusableElement | null {
  if (focusables.length === 0) return fallback;
  const first = focusables[0];
  const last = focusables[focusables.length - 1];
  const index = focusables.indexOf(active as FocusableElement);
  if (shiftKey) {
    if (index <= 0) return last;
    return null;
  }
  if (index === -1 || index === focusables.length - 1) return first;
  return null;
}

/**
 * Trap keyboard Tab navigation inside a custom modal container (such as the
 * portaled media theater) and mark `#root` inert while active so background
 * controls cannot receive focus or pointer interaction. Nested Radix dialogs
 * and menus portaled to `document.body` stay interactive via `layerHandlesKey`.
 */
export function activateFocusTrap(
  container: HTMLElement,
  backgroundRoot: HTMLElement | null = document.getElementById("root"),
): () => void {
  const previousInert = backgroundRoot ? backgroundRoot.inert : false;
  if (backgroundRoot && !backgroundRoot.contains(container)) {
    backgroundRoot.inert = true;
  }

  const onKeyDown = (event: KeyboardEvent) => {
    if (event.key !== "Tab") return;
    if (layerHandlesKey(event, container)) return;
    const focusables = getFocusableElements(container);
    const next = resolveFocusTrapTarget(focusables, document.activeElement, event.shiftKey, container);
    if (!next) return;
    event.preventDefault();
    next.focus({ preventScroll: true });
  };

  window.addEventListener("keydown", onKeyDown, true);
  return () => {
    window.removeEventListener("keydown", onKeyDown, true);
    if (backgroundRoot && !backgroundRoot.contains(container)) {
      backgroundRoot.inert = previousInert;
    }
  };
}
