/**
 * Keyboard shortcut guards & reduced-motion utilities for `panel-web`.
 *
 * Ensures bare-key shortcuts (`j`, `k`, `1`–`9`, `Enter`, `?`) never hijack typing inside inputs,
 * textareas, selects, contenteditable nodes, or while any modal `<dialog>` is open.
 */

/** Whether `target` (or an open `<dialog>`) should suppress bare-key navigation shortcuts. */
export function shouldSuppressKeyboardShortcut(target: EventTarget | null): boolean {
  if (typeof document !== "undefined" && document.querySelector("dialog[open]") !== null) {
    return true;
  }
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  if (target.isContentEditable) return true;
  if (target.closest("dialog[open]") !== null) return true;
  return false;
}

/** Whether a KeyboardEvent carries Ctrl, Meta, or Alt modifiers. */
export function hasModifierKey(event: KeyboardEvent): boolean {
  return event.ctrlKey || event.metaKey || event.altKey;
}

/** Whether the user prefers reduced motion. */
export function prefersReducedMotion(): boolean {
  try {
    if (typeof globalThis.matchMedia === "function") {
      return globalThis.matchMedia("(prefers-reduced-motion: reduce)").matches;
    }
  } catch {
    // Ignore restricted matchMedia environments.
  }
  return false;
}
