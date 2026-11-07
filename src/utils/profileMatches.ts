import type { MatchResult } from "../ipc/types";

/** `<video>.fvp-autosave.free` — the Creator's working-copy sidecar. */
export function isAutosaveProfile(path: string): boolean {
  return /\.fvp-autosave\.free$/i.test(path);
}

/**
 * Which detected profiles auto-activate. Exact matches do — except the
 * autosave, when a real (saved) exact-match profile exists: the saved
 * profile wins, so two versions of the same profile never filter at once.
 * The autosave still shows in the list and can be switched on by hand.
 */
export function withAutoActive<T extends MatchResult>(matches: T[]): (T & { active: boolean })[] {
  const savedExact = matches.some((m) => m.score.quality === "exact" && !isAutosaveProfile(m.path));
  return matches.map((m) => ({
    ...m,
    active: m.score.quality === "exact" && !(savedExact && isAutosaveProfile(m.path)),
  }));
}

/** Best single profile: saved exact > autosave exact > anything. */
export function bestProfileMatch<T extends MatchResult>(matches: T[]): T | undefined {
  return (
    matches.find((m) => m.score.quality === "exact" && !isAutosaveProfile(m.path)) ??
    matches.find((m) => m.score.quality === "exact") ??
    matches[0]
  );
}
