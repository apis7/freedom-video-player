import { useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { useAppStore } from "../state/appStore";
import { isEditableTarget } from "../utils/domTargets";
import { TransportBar } from "../components/TransportBar";
import { ContextMenu, type MenuItem } from "../components/ContextMenu";
import { ProfileChip } from "../components/ProfileChip";
import { ProfileActiveIcon, MoviePathOverlay, BackgroundInfoOverlay } from "../components/PlayerOverlays";
import { PlayerOsd } from "../components/PlayerOsd";
import { GoToTimeModal } from "../components/GoToTimeModal";
import { ColorAdjustPanel } from "../components/ColorAdjustPanel";
import { ProfileSwitcher } from "../components/ProfileSwitcher";
import { SkipThatTray } from "../components/SkipThatTray";
import { openFileFlow } from "../utils/openFileFlow";
import { RecentsButton } from "../components/RecentsButton";
import { addSubtitleFlow } from "../utils/addSubtitleFlow";
import { subtitlesIpc } from "../ipc";
import { playerController } from "../controller/playerController";
import { useVideoAreaReporter } from "../hooks/useVideoAreaReporter";
import { RateMovieModal } from "../components/RateMovieModal";
import { LoadingOverlay } from "../components/LoadingOverlay";
import { ResumeOrStartOverModal } from "../components/ResumeOrStartOverModal";
import { useLibraryWatchTracker } from "../hooks/useLibraryWatchTracker";
import { AgendaNoticeOverlay } from "../components/AgendaNotice";

export function PlayerMode() {
  const currentFile = useAppStore((s) => s.currentFile);
  const loading = useAppStore((s) => s.loading);
  const playing = useAppStore((s) => s.playing);
  const muted = useAppStore((s) => s.muted);
  const fullscreen = useAppStore((s) => s.fullscreen);
  const chromeVisible = useAppStore((s) => s.chromeVisible);
  const subtitleVisible = useAppStore((s) => s.subtitleVisible);
  const videoReady = useAppStore((s) => s.videoReady);
  const filtergraphReloading = useAppStore((s) => s.mpvFiltergraphReloading);

  const [ctx, setCtx] = useState<{ x: number; y: number } | null>(null);
  const [rating, setRating] = useState(false);
  const videoAreaRef = useRef<HTMLDivElement>(null);
  useVideoAreaReporter(videoAreaRef);
  const { resumePrompt, dismissResume } = useLibraryWatchTracker();

  // Document-level contextmenu handler (capture phase) — catches every right
  // click that produces a DOM event, regardless of which element it lands on
  // or what stops its propagation. Suppressed while a modal is open so menus
  // don't appear under the modal backdrop.
  useEffect(() => {
    const handler = (e: MouseEvent) => {
      // Text fields keep the native menu so copy / paste work.
      if (isEditableTarget(e.target)) return;
      e.preventDefault();
      if (useAppStore.getState().openModalCount > 0) return;
      setCtx({ x: e.clientX, y: e.clientY });
    };
    document.addEventListener("contextmenu", handler, true);
    return () => document.removeEventListener("contextmenu", handler, true);
  }, []);

  // Right-clicks that land on libmpv's HWND don't produce a DOM contextmenu
  // event at all (the OS routes them to libmpv's child window before they
  // reach the webview). The Rust WNDPROC subclass forwards those as a Tauri
  // event with intermediate-local PHYSICAL pixel coords. Convert to page
  // coords (CSS pixels, offset by the video area's position in the viewport).
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    listen<{ x: number; y: number }>("video-context-menu", (e) => {
      const rect = videoAreaRef.current?.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      const offsetX = rect ? rect.left : 0;
      const offsetY = rect ? rect.top : 0;
      setCtx({
        x: offsetX + e.payload.x / dpr,
        y: offsetY + e.payload.y / dpr,
      });
    }).then((fn) => {
      unlisten = fn;
    });
    return () => unlisten?.();
  }, []);

  // Left-click on the libmpv HWND. Single → toggle pause/play (instant);
  // double → toggle fullscreen. The backend does the single-vs-double
  // discrimination against the OS double-click interval and emits either
  // "video-click" or "video-dblclick" — so single-click pause stays snappy
  // (no artificial delay) and double-click reliably reaches fullscreen.
  //
  // A double-click also fired one "video-click" first (for the leading
  // click), so the dblclick handler toggles pause once more to undo that
  // stray pause before going fullscreen — net play-state is preserved with
  // only a brief blip that the fullscreen transition masks.
  useEffect(() => {
    const unlisteners: Array<() => void> = [];
    const guarded = (fn: () => void) => () => {
      if (useAppStore.getState().openModalCount > 0) return;
      if (!useAppStore.getState().currentFile) return;
      fn();
    };
    listen("video-click", guarded(() => void playerController.togglePause())).then(
      (fn) => unlisteners.push(fn),
    );
    listen(
      "video-dblclick",
      guarded(() => {
        void playerController.togglePause();
        void playerController.toggleFullscreen();
      }),
    ).then((fn) => unlisteners.push(fn));
    return () => unlisteners.forEach((u) => u());
  }, []);

  // Mouse wheel over the video (forwarded from the libmpv HWND by the Rust
  // WNDPROC). Wheel = volume ±5%; Shift+wheel = seek ±5s.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    listen<{ delta: number; shift: boolean }>("video-wheel", (e) => {
      if (useAppStore.getState().openModalCount > 0) return;
      if (!useAppStore.getState().currentFile) return;
      const up = e.payload.delta > 0;
      if (e.payload.shift) {
        void playerController.seekRelative(up ? 5 : -5);
      } else {
        void playerController.setVolume(useAppStore.getState().volume + (up ? 5 : -5));
      }
    }).then((fn) => {
      unlisten = fn;
    });
    return () => unlisten?.();
  }, []);

  const showTransport = !fullscreen || chromeVisible;

  const buildMenuItems = (): MenuItem[] => [
    { kind: "item", label: "Open file…", hotkey: "Ctrl+O", onClick: () => void openFileFlow() },
    { kind: "separator" },
    {
      kind: "item",
      label: playing ? "Pause" : "Play",
      hotkey: "Space",
      disabled: !currentFile,
      onClick: () => void playerController.togglePause(),
    },
    {
      kind: "item",
      label: "Stop",
      disabled: !currentFile,
      onClick: () => void playerController.stop(),
    },
    { kind: "separator" },
    {
      kind: "item",
      label: muted ? "Unmute" : "Mute",
      hotkey: "M",
      disabled: !currentFile,
      onClick: () => void playerController.toggleMute(),
    },
    {
      kind: "item",
      label: fullscreen ? "Exit fullscreen" : "Fullscreen",
      hotkey: "F",
      onClick: () => void playerController.toggleFullscreen(),
    },
    { kind: "separator" },
    {
      kind: "item",
      label: "Seek −10s",
      hotkey: "Ctrl + ←",
      disabled: !currentFile,
      onClick: () => void playerController.seekRelative(-10),
    },
    {
      kind: "item",
      label: "Seek +10s",
      hotkey: "Ctrl + →",
      disabled: !currentFile,
      onClick: () => void playerController.seekRelative(10),
    },
    { kind: "separator" },
    {
      kind: "item",
      label: "Profile switcher…",
      disabled: !currentFile,
      onClick: () => useAppStore.setState({ switcherOpen: true }),
    },
    {
      kind: "item",
      label: "Rate this movie…",
      disabled: !currentFile,
      onClick: () => setRating(true),
    },
    {
      kind: "item",
      label: "Hotkey cheatsheet…",
      hotkey: "?",
      onClick: () => useAppStore.setState({ cheatsheetVisible: true }),
    },
    { kind: "separator" },
    {
      kind: "item",
      label: "Add subtitle file…",
      disabled: !currentFile,
      onClick: () => void addSubtitleFlow(),
    },
    {
      kind: "item",
      label: `${subtitleVisible ? "✓ " : "    "}Enable subtitles`,
      disabled: !currentFile,
      onClick: () => {
        const v = !subtitleVisible;
        void subtitlesIpc.setVisibility(v).then(() =>
          useAppStore.setState({ subtitleVisible: v }),
        );
      },
    },
    { kind: "separator" },
    {
      kind: "item",
      label: "Edit profile…",
      title: "Switch to Profile Creator with the current file loaded",
      disabled: !currentFile,
      onClick: () => useAppStore.setState({ mode: "creator" }),
    },
    {
      kind: "item",
      label: "Save Now Playing as .m3u…",
      disabled: !currentFile,
      onClick: () => void import("../utils/savePlaylist").then((m) => m.savePlaylistFlow()),
    },
  ];

  return (
    <div className="h-full flex flex-col">
      <div
        ref={videoAreaRef}
        className="flex-1 min-h-0 relative"
        style={{
          background: "transparent",
          // Hide the cursor over the video once fullscreen chrome auto-hides.
          cursor: fullscreen && !chromeVisible ? "none" : undefined,
        }}
        // The (transparent) webview sits ABOVE libmpv's native window, so
        // mouse input over the video arrives here as DOM events — the native
        // WNDPROC hook never sees it. Only react to clicks on the bare video
        // area itself, not on overlays/buttons inside it.
        onClick={(e) => {
          if (e.target !== e.currentTarget) return;
          const s = useAppStore.getState();
          if (!s.currentFile || s.openModalCount > 0) return;
          if (e.detail === 1) {
            void playerController.togglePause();
          } else if (e.detail === 2) {
            // Second click of a double: undo the first click's pause
            // toggle, then toggle fullscreen.
            void playerController.togglePause();
            void playerController.toggleFullscreen();
          }
        }}
        onWheel={(e) => {
          const s = useAppStore.getState();
          if (!s.currentFile || s.openModalCount > 0) return;
          const up = e.deltaY < 0;
          if (e.shiftKey) void playerController.seekRelative(up ? 5 : -5);
          else void playerController.setVolume(s.volume + (up ? 5 : -5));
        }}
      >
        <FreezeFrameOverlay />
        {/* Same cover the Creator uses while a filter graph reloads. */}
        {filtergraphReloading && (
          <div className="absolute inset-0 bg-black pointer-events-none z-[5]" aria-hidden />
        )}
        {/* Loading takes precedence over no-file (a fresh load wants to
            show the spinner, not the empty-state pitch). The spinner
            overlay is opaque black, so it also hides the libmpv HWND
            during the brief render gap when a new file is attaching —
            this is what kills the white flash on file open. */}
        {loading || (currentFile && !videoReady) ? (
          <LoadingOverlay />
        ) : (
          !currentFile && (
            <div className="absolute inset-0 bg-fvp-bg flex items-center justify-center text-fvp-muted text-sm">
              <div className="text-center">
                <FlagLogo />
                <div className="text-fvp-text text-lg mb-2">No file loaded</div>
                <div className="text-xs mb-6">Pick a video or audio file to begin</div>
                <button
                  onClick={() => void openFileFlow()}
                  className="px-4 py-2 bg-fvp-accent text-white text-sm rounded hover:opacity-90"
                  title="Open a file (Ctrl+O)"
                >
                  Open file…
                </button>
                <RecentsButton />
              </div>
            </div>
          )
        )}
        {/* In fullscreen the chip is part of the chrome — it hides with the
            transport bar so playback is pure video, and reappears on mouse
            move along with the controls. */}
        {showTransport && <ProfileChip />}
        <ProfileActiveIcon />
        <MoviePathOverlay />
        <BackgroundInfoOverlay />
        <PlayerOsd />
        <AgendaNoticeOverlay />
      </div>
      <SkipThatTray onViewDraft={() => useAppStore.setState({ mode: "creator" })} />
      {showTransport && <TransportBar onOpenFile={() => void openFileFlow()} />}
      {ctx && <ContextMenu x={ctx.x} y={ctx.y} items={buildMenuItems()} onClose={() => setCtx(null)} />}
      <ProfileSwitcher />
      <GoToTimeModal />
      <ColorAdjustPanel />
      {rating && currentFile && (
        <RateMovieModal
          movieTitle={currentFile.split(/[\\/]/).pop() ?? currentFile}
          onClose={() => setRating(false)}
        />
      )}
      {resumePrompt && (
        <ResumeOrStartOverModal
          progressMs={resumePrompt.progressMs}
          durationMs={resumePrompt.durationMs}
          title={resumePrompt.title}
          onResolved={dismissResume}
        />
      )}
    </div>
  );
}

function FreezeFrameOverlay() {
  const src = useAppStore((s) => s.freezeFrameSrc);
  if (!src) return null;
  return (
    <img
      src={src}
      alt=""
      draggable={false}
      className="absolute inset-0 w-full h-full object-contain bg-black pointer-events-none z-10"
    />
  );
}

/** Plays the waving-flag logo once per app launch, then holds on its flat
 *  final frame. Later visits (same session) show the still frame. */
let flagLogoPlayed = false;
function FlagLogo() {
  const [done, setDone] = useState(flagLogoPlayed);
  const style = { width: 180, height: 200 } as const;
  if (done) {
    return (
      <img src="/flag_logo_still.png" alt="Freedom Video Player" draggable={false}
        className="mx-auto mb-2 select-none" style={style} />
    );
  }
  return (
    <video
      src="/flag_logo.webm"
      poster="/flag_logo_still.png"
      autoPlay
      muted
      playsInline
      className="mx-auto mb-2 select-none pointer-events-none"
      style={style}
      onEnded={() => {
        flagLogoPlayed = true;
        setDone(true);
      }}
      onError={() => setDone(true)}
    />
  );
}
