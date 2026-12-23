import { useAppStore } from "../state/appStore";

/** Text-editable element (input, textarea, select, contenteditable). */
export function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") return true;
  return target.isContentEditable;
}

/** A focusable control that Enter / Tab / Space should reach natively:
 *  buttons, links, form fields, contenteditable. */
export function isInteractiveTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  if (isEditableTarget(target)) return true;
  return !!target.closest("button, a[href], summary, [role='button'], [role='link'], [role='menuitem']");
}

/** Drop focus from a button / link (not a text field) — used by timeline
 *  presses that preventDefault (so focus wouldn't move by itself), so that
 *  Enter / Tab then reach the timeline hotkeys instead of the last-clicked
 *  toolbar button. */
export function releaseButtonFocus(): void {
  const el = document.activeElement;
  if (el instanceof HTMLElement && !isEditableTarget(el) && isInteractiveTarget(el)) el.blur();
}

const DIALOG_SELECTOR = "[role='dialog'], [role='alertdialog'], [aria-modal='true'], [data-modal]";

/**
 * True while any modal is open: the openModalCount registry OR any dialog
 * element in the DOM (covers modals that don't register a count).
 * `ignoreCheatsheet` leaves the shortcut cheatsheet out of the DOM check.
 */
export function isAnyModalOpen(ignoreCheatsheet = false): boolean {
  if (useAppStore.getState().openModalCount > 0) return true;
  const nodes = document.querySelectorAll(DIALOG_SELECTOR);
  for (const n of Array.from(nodes)) {
    if (ignoreCheatsheet && (n as HTMLElement).closest("[data-cheatsheet]")) continue;
    return true;
  }
  return false;
}
