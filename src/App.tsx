import { useEffect } from "react";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { useAppStore } from "./state/appStore";
import { TitleBar } from "./components/TitleBar";
import { MenuBar } from "./components/MenuBar";
import { StatusBar } from "./components/StatusBar";
import { CheatsheetOverlay } from "./components/CheatsheetOverlay";
import { HotkeyTourHost } from "./components/HotkeyTour";
import { ToastOverlay } from "./components/Toast";
import { DialogHost } from "./components/DialogHost";
import { SubtitleReviewModal } from "./components/SubtitleReviewModal";
import { BulkProgressBar } from "./components/BulkProgressBar";
import { FullscreenTransitionIndicator } from "./components/FullscreenTransitionIndicator";
import { LoadTimeoutModal } from "./components/LoadTimeoutModal";
import { AboutModal } from "./components/AboutModal";
import { ReportErrorModal } from "./components/ReportErrorModal";
import { FeatureRequestModal } from "./components/FeatureRequestModal";
import { SafetyBanner } from "./components/SafetyBanner";
import { SyncConflictBanner } from "./components/SyncConflictBanner";
import { HubHost } from "./components/hub/HubHost";
import { PlayerMode } from "./modes/Player";
import { CreatorMode } from "./modes/Creator";
import { LibraryMode } from "./modes/Library";
import { SettingsMode } from "./modes/Settings";
import { useChromeAutoHide } from "./hooks/useChromeAutoHide";
import { useHotkeys } from "./hooks/useHotkeys";
import { useProfileApplication } from "./hooks/useProfileApplication";
import { useMpvEventBridge } from "./hooks/useMpvEventBridge";
import { useAutosaveDraft } from "./hooks/useAutosaveDraft";
import { useLibraryMetadataPrefill } from "./hooks/useLibraryMetadataPrefill";
import { useAudioReplaceOverlay } from "./hooks/useAudioReplaceOverlay";
import { useAudioReplaceEngine } from "./hooks/useAudioReplaceEngine";
import { useSkipXfade } from "./hooks/useSkipXfade";
import { useCleanSubtitles } from "./hooks/useCleanSubtitles";
import { useDimensionsProbe } from "./hooks/useDimensionsProbe";
import { useFileDropTarget } from "./hooks/useFileDropTarget";
import { useWindowStatePersist } from "./hooks/useWindowStatePersist";
import { useSettingsPersist } from "./hooks/useSettingsPersist";
import { hasUnsavedWork, confirmDiscardUnsaved, guardUnsavedBeforeOpen } from "./utils/unsavedWork";
import { useSavedStatusTracker } from "./hooks/useSavedStatusTracker";
import { isEditableTarget } from "./utils/domTargets";
import { openVideoPath, openFreeFile } from "./utils/openFileFlow";
import {
  libraryIpc,
  readHomeDiscovery,
  resetHostHealth,
  setHostEndpoint,
  setLibraryMode,
} from "./ipc/library";
import { useState } from "react";
import { FirstRunWizard } from "./components/library/FirstRunWizard";

export function App() {
  const mode = useAppStore((s) => s.mode);
  const fullscreen = useAppStore((s) => s.fullscreen);
  const chromeVisible = useAppStore((s) => s.chromeVisible);
  const libraryEnabled = useAppStore((s) => s.libraryEnabled);
  const [showFirstRunWizard, setShowFirstRunWizard] = useState(false);

  useMpvEventBridge();
  useDimensionsProbe();
  useChromeAutoHide();
  useHotkeys();
  useProfileApplication();
  useAudioReplaceOverlay();
  useAudioReplaceEngine();
  useSkipXfade();
  useCleanSubtitles();
  useAutosaveDraft();
  useSavedStatusTracker();
  useLibraryMetadataPrefill();
  useFileDropTarget();
  useWindowStatePersist();
  useSettingsPersist();

  // Auto-pause when leaving Player Mode while a video is playing.
  // Position stays in libmpv → user can jump back to Player and hit
  // Space to resume from where they were. Covers ALL setMode call
  // sites (action + raw setState) by subscribing to the store.
  useEffect(() => {
    let prevMode = useAppStore.getState().mode;
    const unsub = useAppStore.subscribe((state) => {
      if (prevMode === "player" && state.mode !== "player" && state.playing) {
        void import("./ipc").then(({ playback }) => {
          void playback.pause();
        });
      }
      prevMode = state.mode;
    });
    return unsub;
  }, []);

  // Suppress the native WebView2 right-click menu globally. Without
  // this, right-clicking on an image, link, or any non-interactive
  // element exposes the browser's "Save image as / Inspect /
  // Reload" menu — wrong UX for a desktop app and a real "leaked
  // browser chrome" tell. Per-element onContextMenu handlers can
  // still trigger their own custom menus (preventDefault on this
  // listener doesn't stop propagation, it just kills the default
  // browser action).
  useEffect(() => {
    const swallow = (e: MouseEvent) => {
      // Text fields keep the native menu (copy / paste / select all).
      if (isEditableTarget(e.target)) return;
      e.preventDefault();
    };
    document.addEventListener("contextmenu", swallow);
    return () => document.removeEventListener("contextmenu", swallow);
  }, []);

  // Library Networking boot: read the current mode + endpoint
  // configuration once at startup so every libraryIpc.* call routes
  // correctly. Falls back to manual host_address/host_auth_token if the
  // home folder's discovery files aren't readable. Errors are
  // swallowed — networking failure here just means Client mode won't
  // work; the Settings UI will show the issue.
  useEffect(() => {
    void (async () => {
      try {
        const snap = await libraryIpc.getSettings();
        // Fresh session — clear any cached "last success" from a
        // previous run so the lockout overlay only flips green AFTER
        // we actually round-trip the Host this session.
        resetHostHealth();
        setLibraryMode(snap.library_mode);
        if (snap.library_mode === "client") {
          // Prefer auto-discovery from home folder; fall back to manual
          // settings if discovery file is absent/unreadable.
          let endpoint: { url: string; token: string } | null = null;
          if (snap.home_folder_path && snap.home_folder_exists) {
            try {
              const d = await readHomeDiscovery();
              if (d) endpoint = { url: d.host_url, token: d.token };
            } catch (e) {
              console.log(`[fvp] auto-discovery failed: ${e}`);
            }
          }
          // A manually entered device key (e.g. a read-only key) wins.
          const manualToken = snap.client_device_key || snap.host_auth_token;
          if (!endpoint && snap.host_address && manualToken) {
            endpoint = {
              url: snap.host_address,
              token: manualToken,
            };
          }
          setHostEndpoint(endpoint);
          console.log(
            `[fvp] Library Networking: mode=client endpoint=${
              endpoint ? endpoint.url : "(none)"
            }`,
          );
        } else {
          setHostEndpoint(null);
          console.log(
            `[fvp] Library Networking: mode=${snap.library_mode}`,
          );
        }
      } catch (e) {
        console.log(`[fvp] Library Networking boot failed: ${e}`);
      }
      // First-run wizard gate. Show only when:
      //   (a) the wizard hasn't been marked complete yet, AND
      //   (b) Library Mode is enabled (the wizard is library-flavored)
      // The user can skip the wizard from inside it; skipping still
      // marks it complete so it doesn't re-pop every launch.
      try {
        const done = await libraryIpc.firstRunStatus();
        if (!done && useAppStore.getState().libraryEnabled) {
          setShowFirstRunWizard(true);
        }
      } catch (e) {
        console.log(`[fvp] firstRunStatus boot failed: ${e}`);
      }
    })();
  }, []);

  // Guard window close when autosave is off and Creator has unsaved work.
  // Only preventDefault in that case — let Tauri's wrapper handle the
  // normal close path via its built-in destroy(). Always-preventing-and-
  // explicitly-destroying was failing silently in some build states.
  // Listen for `cli-open-file` events emitted by the Rust side. Two
  // sources fire this event with the same payload (a file path string):
  //   1. First-launch argv: user double-clicked a video in Explorer and
  //      FVP wasn't already running. Backend parses argv in setup() and
  //      emits after a short delay.
  //   2. Second-launch argv via single-instance plugin: FVP was already
  //      running, the user double-clicked another video. The second
  //      process forwards the path to the first via the plugin callback,
  //      then exits.
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    void import("@tauri-apps/api/event").then(({ listen }) => {
      void listen<string>("cli-open-file", (event) => {
        const path = event.payload;
        if (!path) return;
        console.log(`[fvp] cli-open-file event: ${path}`);
        // Route .free files through the profile-resolver flow so they
        // can find their associated video (or prompt for one). Anything
        // else goes straight to the video opener.
        // Same unsaved-work guard as File → Open (Explorer double-click
        // must not silently discard Creator work when autosave is off).
        void guardUnsavedBeforeOpen(path).then((ok) => {
          if (!ok) return;
          if (path.toLowerCase().endsWith(".free")) {
            void openFreeFile(path);
          } else {
            void openVideoPath(path);
          }
        });
      }).then((fn) => {
        unlisten = fn;
      });
    });
    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  useEffect(() => {
    const win = getCurrentWebviewWindow();
    let unlisten: (() => void) | null = null;
    win
      .onCloseRequested((event) => {
        try {
          if (!hasUnsavedWork()) return; // wrapper destroys normally
          // Unsaved work — ask. If user cancels, keep window open.
          event.preventDefault();
          void confirmDiscardUnsaved("Closing the app").then((ok) => {
            if (!ok) return;
            void win.destroy().catch((err) => {
              // eslint-disable-next-line no-console
              console.error("destroy failed:", err);
            });
          });
        } catch (err) {
          // eslint-disable-next-line no-console
          console.error("close-guard error, allowing close:", err);
          // Don't preventDefault here either — let close proceed.
        }
      })
      .then((fn) => {
        unlisten = fn;
      })
      .catch((err) => {
        // eslint-disable-next-line no-console
        console.error("onCloseRequested registration failed:", err);
      });
    return () => {
      if (unlisten) unlisten();
    };
  }, []);

  const inFsPlayer = mode === "player" && fullscreen;
  const showChrome = !inFsPlayer || chromeVisible;
  const showMenuBar = showChrome && (mode === "player" || mode === "creator");
  const showStatusBar = mode === "player" && (!fullscreen || chromeVisible);

  return (
    <div
      className={
        "flex flex-col h-screen text-fvp-text font-sans" +
        (inFsPlayer && !chromeVisible ? " cursor-none" : "")
      }
    >
      {showChrome && <TitleBar />}
      {showMenuBar && <MenuBar />}
      <main className="flex-1 min-h-0 overflow-hidden">
        {mode === "player" && <PlayerMode />}
        {mode === "creator" && <CreatorMode />}
        {mode === "library" && libraryEnabled && <LibraryMode />}
        {mode === "settings" && <SettingsMode />}
      </main>
      {showStatusBar && <StatusBar />}
      <CheatsheetOverlay />
      <HotkeyTourHost />
      <ToastOverlay />
      <DialogHost />
      <SubtitleReviewModal />
      <BulkProgressBar />
      <FullscreenTransitionIndicator />
      <LoadTimeoutModal />
      <AboutModalIfVisible />
      <ReportErrorModal />
      <FeatureRequestModal />
      <SafetyBanner />
      <SyncConflictBanner />
      <HubHost />
      {showFirstRunWizard && (
        <FirstRunWizard onDismiss={() => setShowFirstRunWizard(false)} />
      )}
    </div>
  );
}

function AboutModalIfVisible() {
  const visible = useAppStore((s) => s.aboutVisible);
  if (!visible) return null;
  return <AboutModal onClose={() => useAppStore.setState({ aboutVisible: false })} />;
}
