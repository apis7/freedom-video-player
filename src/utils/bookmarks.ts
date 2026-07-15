import type { Bookmark } from "../state/types";

/** Player-mode bookmarks, persisted to localStorage keyed by absolute file
 *  path so saved timestamps survive across sessions. Kept intentionally
 *  simple — a flat map of { path → Bookmark[] }. */
const KEY = "fvp.bookmarks.v1";
const MAX_FILES = 200; // cap the map so it can't grow unbounded

type BookmarkMap = Record<string, Bookmark[]>;

function readMap(): BookmarkMap {
  try {
    const raw = window.localStorage.getItem(KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw);
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
      return parsed as BookmarkMap;
    }
  } catch {
    // corrupt / disabled — start fresh
  }
  return {};
}

function writeMap(map: BookmarkMap): void {
  try {
    // Trim to the most-recent MAX_FILES keys if we've blown past the cap.
    const keys = Object.keys(map);
    if (keys.length > MAX_FILES) {
      for (const k of keys.slice(0, keys.length - MAX_FILES)) delete map[k];
    }
    window.localStorage.setItem(KEY, JSON.stringify(map));
  } catch {
    // localStorage full / disabled — silent fail.
  }
}

export function loadBookmarks(path: string): Bookmark[] {
  if (!path) return [];
  const list = readMap()[path];
  if (!Array.isArray(list)) return [];
  return [...list].sort((a, b) => a.ms - b.ms);
}

export function saveBookmarks(path: string, bookmarks: Bookmark[]): void {
  if (!path) return;
  const map = readMap();
  if (bookmarks.length === 0) {
    delete map[path];
  } else {
    map[path] = [...bookmarks].sort((a, b) => a.ms - b.ms);
  }
  writeMap(map);
}
