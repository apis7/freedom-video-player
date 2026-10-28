import { useEffect } from "react";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { currentMonitor } from "@tauri-apps/api/window";
import { LogicalPosition, LogicalSize } from "@tauri-apps/api/dpi";

const KEY = "fvp.windowState.v2";
const LEGACY_KEY = "fvp.windowState.v1";
const DEBOUNCE_MS = 500;
const MIN_W = 800; // matches tauri.conf.json minWidth
const MIN_H = 500; // matches tauri.conf.json minHeight

interface WindowState {
  x: number;
  y: number;
  /** INNER (client) size, logical px — what setSize() takes. */
  width: number;
  height: number;
  maximized: boolean;
}

function isSane(s: Partial<WindowState> | null): s is WindowState {
  return (
    !!s &&
    Number.isFinite(s.x) &&
    Number.isFinite(s.y) &&
    Number.isFinite(s.width) &&
    Number.isFinite(s.height) &&
    (s.width as number) >= MIN_W &&
    (s.height as number) >= MIN_H &&
    // Windows parks minimized windows at (-32000,-32000) physical.
    (s.x as number) > -10000 &&
    (s.y as number) > -10000
  );
}

/**
 * Window position + size persistence (localStorage).
 *
 * Bugs fixed vs v1:
 *  - v1 saved while MINIMIZED (Windows reports pos -32000, size 158x26),
 *    and while maximized/fullscreen. Now those states are never saved
 *    as geometry (maximized is stored as a flag instead).
 *  - v1 saved OUTER size but restored it via setSize (INNER size), so
 *    the window grew by the frame size on every launch until it was
 *    bigger than the screen. Now inner size is saved.
 *  - Restore is clamped to the current monitor so the window always
 *    lands fully on-screen.
 *  - After restoring, the window is explicitly unminimized, shown and
 *    focused so it can never start iconified.
 */
export function useWindowStatePersist() {
  useEffect(() => {
    const win = getCurrentWebviewWindow();
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const unlisteners: Array<() => void> = [];

    const restore = async () => {
      let saved: WindowState | null = null;
      try {
        localStorage.removeItem(LEGACY_KEY); // poisoned by the v1 bugs
        const raw = localStorage.getItem(KEY);
        const parsed = raw ? (JSON.parse(raw) as Partial<WindowState>) : null;
        if (isSane(parsed)) saved = parsed;
      } catch {
        /* start with default geometry */
      }

      try {
        if (saved) {
          const mon = await currentMonitor();
          let { x, y, width, height } = saved;
          if (mon) {
            const sf = mon.scaleFactor || 1;
            const mx = mon.position.x / sf;
            const my = mon.position.y / sf;
            const mw = mon.size.width / sf;
            const mh = mon.size.height / sf;
            // Leave room for title bar/borders + taskbar.
            width = Math.min(width, mw - 16);
            height = Math.min(height, mh - 60);
            x = Math.min(Math.max(x, mx), mx + mw - width - 16);
            y = Math.min(Math.max(y, my), my + mh - height - 60);
          }
          await win.setSize(new LogicalSize(width, height)).catch(() => {});
          await win.setPosition(new LogicalPosition(x, y)).catch(() => {});
          if (saved.maximized) await win.maximize().catch(() => {});
        }
      } catch {
        /* ignore — window still shows at default geometry */
      }

      await win.unminimize().catch(() => {});
      await win.show().catch(() => {});
      await win.setFocus().catch(() => {});
    };

    const save = async () => {
      if (cancelled) return;
      try {
        if (await win.isMinimized()) return;
        if (await win.isFullscreen()) return;
        const maximized = await win.isMaximized();
        let prev: Partial<WindowState> | null = null;
        try {
          prev = JSON.parse(localStorage.getItem(KEY) || "null");
        } catch {
          prev = null;
        }
        if (maximized) {
          // Keep the last normal geometry; only flip the flag.
          if (isSane(prev)) {
            localStorage.setItem(KEY, JSON.stringify({ ...prev, maximized: true }));
          }
          return;
        }
        const scale = (await win.scaleFactor()) || 1;
        const pos = await win.outerPosition();
        const sz = await win.innerSize();
        const state: WindowState = {
          x: pos.x / scale,
          y: pos.y / scale,
          width: sz.width / scale,
          height: sz.height / scale,
          maximized: false,
        };
        if (isSane(state)) localStorage.setItem(KEY, JSON.stringify(state));
      } catch {
        /* silent */
      }
    };

    const debounced = () => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => void save(), DEBOUNCE_MS);
    };

    void restore().then(() => {
      if (cancelled) return;
      void win.onResized(debounced).then((fn) => {
        if (cancelled) fn();
        else unlisteners.push(fn);
      });
      void win.onMoved(debounced).then((fn) => {
        if (cancelled) fn();
        else unlisteners.push(fn);
      });
    });

    return () => {
      cancelled = true;
      if (timer) clearTimeout(timer);
      for (const fn of unlisteners) fn();
    };
  }, []);
}
