/**
 * Recently-opened files, in two independent lists:
 *   - "player"  — every file open (File → Open recent, Player "Recents")
 *   - "creator" — files worked on in the Profile Creator ("Recents" there)
 */
export type RecentsList = "player" | "creator";

const KEYS: Record<RecentsList, string> = {
  player: "fvp.recentFiles.v2",
  creator: "fvp.recentFiles.creator.v1",
};
const LEGACY_KEY = "fvp.recentFiles.v1";
const MAX_RECENT = 30;

export interface RecentEntry {
  path: string;
  /** Epoch ms of the last time this file was opened. 0 = unknown
   *  (migrated from v1, which stored no timestamps). */
  ts: number;
}

function readEntries(list: RecentsList = "player"): RecentEntry[] {
  try {
    const raw = window.localStorage.getItem(KEYS[list]);
    if (raw) {
      const parsed = JSON.parse(raw);
      if (Array.isArray(parsed)) {
        return parsed
          .filter(
            (e): e is RecentEntry =>
              !!e && typeof e.path === "string" && typeof e.ts === "number",
          )
          .slice(0, MAX_RECENT);
      }
    }
    // One-time migration from v1 (plain path list, no timestamps).
    if (list === "player") {
      const legacy = window.localStorage.getItem(LEGACY_KEY);
      if (legacy) {
        const parsed = JSON.parse(legacy);
        if (Array.isArray(parsed)) {
          const migrated = parsed
            .filter((s): s is string => typeof s === "string")
            .map((path) => ({ path, ts: 0 }));
          window.localStorage.setItem(KEYS.player, JSON.stringify(migrated));
          window.localStorage.removeItem(LEGACY_KEY);
          return migrated;
        }
      }
    }
  } catch {
    /* fall through */
  }
  return [];
}

/** Recently-opened video file paths, newest first (File → Open recent). */
export function getRecentFiles(): string[] {
  return readEntries("player").map((e) => e.path);
}

/** Files opened within the last `maxAgeDays`, newest first, up to `limit`. */
export function getRecentEntries(
  maxAgeDays: number,
  limit: number,
  list: RecentsList = "player",
): RecentEntry[] {
  const cutoff = Date.now() - maxAgeDays * 24 * 60 * 60 * 1000;
  return readEntries(list)
    .filter((e) => e.ts >= cutoff)
    .slice(0, limit);
}

export function pushRecentFile(path: string, list: RecentsList = "player"): void {
  if (!path) return;
  try {
    const entries = readEntries(list).filter((e) => e.path !== path);
    entries.unshift({ path, ts: Date.now() });
    window.localStorage.setItem(KEYS[list], JSON.stringify(entries.slice(0, MAX_RECENT)));
  } catch {
    // localStorage full / disabled — silent fail.
  }
}

/** Clears the Player / File-menu list (the Creator list is separate). */
export function clearRecentFiles(): void {
  try {
    window.localStorage.removeItem(KEYS.player);
    window.localStorage.removeItem(LEGACY_KEY);
  } catch {}
}
