import { useAppStore } from "../state/appStore";
import { askConfirm } from "./confirmDialog";

/**
 * True when Creator has work that would be lost on close/file-switch:
 * autosave is OFF, a file is loaded, and the profile state differs from
 * what was last saved / exported.
 *
 * "Differs" comes from `unsavedSinceExport` (useSavedStatusTracker), which
 * compares every field written to a `.free` — snips, markers, flags,
 * groups, categories, work stop, completion and the movie metadata — with
 * the last saved snapshot (or, before any save, with an empty profile).
 * So work that was already saved doesn't prompt.
 */
export function hasUnsavedWork(): boolean {
  const s = useAppStore.getState();
  if (s.autosaveDraft) return false;
  if (!s.currentFile) return false;
  return s.unsavedSinceExport;
}

/** Ask whether to discard unsaved work. Resolves true if the user wants
 *  to continue (discard), false to abort. ALWAYS await. */
export async function confirmDiscardUnsaved(actionDescription: string): Promise<boolean> {
  const s = useAppStore.getState();
  const plural = (n: number, w: string) => `${n} ${w}${n === 1 ? "" : "s"}`;
  const counts: string[] = [];
  if (s.snips.length > 0) counts.push(plural(s.snips.length, "snip"));
  if (s.markers.length > 0) counts.push(plural(s.markers.length, "marker"));
  if (s.flags.length > 0) counts.push(plural(s.flags.length, "flag"));
  if (s.groups.length > 0) counts.push(plural(s.groups.length, "group"));
  const what = counts.length > 0 ? ` (${counts.join(", ")}, plus any profile details)` : "";
  return askConfirm(
    `Autosave is OFF and you have unsaved changes${what}.\n\n` +
      `${actionDescription} will discard them.`,
    { title: "Discard unsaved changes?", okLabel: "Discard", cancelLabel: "Keep editing", destructive: true },
  );
}

/**
 * The unsaved-work guard every "open another file" path goes through.
 * Resolves true to go ahead. Re-opening the file that's already loaded
 * never prompts.
 */
export async function guardUnsavedBeforeOpen(
  path: string | null,
  actionDescription = "Opening another file",
): Promise<boolean> {
  const cur = useAppStore.getState().currentFile;
  if (path && cur && path === cur) return true;
  if (!hasUnsavedWork()) return true;
  return confirmDiscardUnsaved(actionDescription);
}
