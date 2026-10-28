const KEY = "fvp.recentFiles.v2";
const LEGACY_KEY = "fvp.recentFiles.v1";
const MAX_RECENT = 20;

export interface RecentEntry {
  path: string;
  /** Epoch ms of the last time this file was opened. 0 = unknown
   *  (migrated from v1, which stored no timestamps). */
  ts: number;
}

function readEntries(): RecentEntry[] {
  try {
    const raw = window.localStorage.getItem(KEY);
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
    const legacy = window.localStorage.getItem(LEGACY_KEY);
    if (legacy) {
      const parsed = JSON.parse(legacy);
      if (Array.isArray(parsed)) {
        const migrated = parsed
          .filter((s): s is string => typeof s === "string")
          .map((path) => ({ path, ts: 0 }));
        window.localStorage.setItem(KEY, JSON.stringify(migrated));
        window.localStorage.removeItem(LEGACY_KEY);
        return migrated;
      }
    }
  } catch {
    /* fall through */
  }
  return [];
}

/** Recently-opened video file paths, newest first (File → Open recent). */
export function getRecentFiles(): string[] {
  return readEntries().map((e) => e.path);
}

/** Files opened within the last `maxAgeDays`, newest first, up to `limit`. */
export function getRecentEntries(maxAgeDays: number, limit: number): RecentEntry[] {
  const cutoff = Date.now() - maxAgeDays * 24 * 60 * 60 * 1000;
  return readEntries()
    .filter((e) => e.ts >= cutoff)
    .slice(0, limit);
}

export function pushRecentFile(path: string): void {
  if (!path) return;
  try {
    const list = readEntries().filter((e) => e.path !== path);
    list.unshift({ path, ts: Date.now() });
    window.localStorage.setItem(KEY, JSON.stringify(list.slice(0, MAX_RECENT)));
  } catch {
    // localStorage full / disabled — silent fail.
  }
}

export function clearRecentFiles(): void {
  try {
    window.localStorage.removeItem(KEY);
    window.localStorage.removeItem(LEGACY_KEY);
  } catch {}
}
