import { useEffect } from "react";
import { listen } from "@tauri-apps/api/event";
import { useAppStore } from "../state/appStore";
import { fvpWindow } from "../ipc";

/** Delay before auto-hiding chrome AFTER no activity. The first
 *  fullscreen-entry uses a faster delay so the transition feels
 *  intentional (paired with the FullscreenTransitionIndicator); any
 *  later "wake on mouse" uses the longer delay so the user has time
 *  to actually use the controls. */
// Matches BUILD_MS in FullscreenTransitionIndicator so the on-screen
// "controls about to hide" rectangle finishes exactly as the chrome hides.
const INITIAL_HIDE_DELAY_MS = 3000;
const WAKE_HIDE_DELAY_MS = 4000;

/**
 * In fullscreen Player Mode, auto-hides all chrome (TitleBar, MenuBar, StatusBar,
 * TransportBar) after 6s of no mouse/keyboard activity. Any activity instantly
 * shows chrome again and restarts the timer.
 *
 * Also wires Esc to exit fullscreen, so you can always get out.
 */
export function useChromeAutoHide() {
  const fullscreen = useAppStore((s) => s.fullscreen);
  const mode = useAppStore((s) => s.mode);
  const playing = useAppStore((s) => s.playing);

  useEffect(() => {
    const inFsPlayer = mode === "player" && fullscreen;

    if (!inFsPlayer) {
      useAppStore.setState({ chromeVisible: true });
      return;
    }

    let timer: ReturnType<typeof setTimeout> | null = null;

    const scheduleHide = (delay: number) => {
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        useAppStore.setState({ chromeVisible: false });
      }, delay);
    };

    const wake = () => {
      useAppStore.setState({ chromeVisible: true });
      scheduleHide(WAKE_HIDE_DELAY_MS);
    };

    useAppStore.setState({ chromeVisible: true });
    // First hide on fullscreen entry uses the SHORTER delay so the
    // chrome doesn't linger awkwardly — paired with the visible
    // transition indicator the user gets clear feedback.
    scheduleHide(INITIAL_HIDE_DELAY_MS);

    window.addEventListener("mousemove", wake);
    window.addEventListener("keydown", wake);

    // Mouse moves over the libmpv surface don't fire DOM events — the Rust
    // WNDPROC forwards them as a Tauri event so the chrome can still wake.
    let unlistenMove: (() => void) | undefined;
    void listen("video-mousemove", wake).then((fn) => {
      unlistenMove = fn;
    });

    return () => {
      if (timer) clearTimeout(timer);
      window.removeEventListener("mousemove", wake);
      window.removeEventListener("keydown", wake);
      unlistenMove?.();
      useAppStore.setState({ chromeVisible: true });
    };
  }, [fullscreen, mode]);

  // Cursor auto-hide over the video surface: on while playing fullscreen,
  // off otherwise. The native side runs the 3s hide timer and reveals the
  // cursor on the next mouse move.
  useEffect(() => {
    const enabled = mode === "player" && fullscreen && playing;
    void fvpWindow.setVideoCursorAutohide(enabled);
    return () => {
      void fvpWindow.setVideoCursorAutohide(false);
    };
  }, [fullscreen, mode, playing]);

  // Esc exits fullscreen — universal escape hatch.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape" && useAppStore.getState().fullscreen) {
        void fvpWindow.setFullscreen(false);
        useAppStore.setState({ fullscreen: false });
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
}
