import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../state/appStore";
import { isCleanSubtitlePath } from "../ipc/subtitles";
import { ContextMenu, type MenuItem } from "./ContextMenu";
import { playerController } from "../controller/playerController";
import { openFileFlow } from "../utils/openFileFlow";
import { actlog } from "../utils/actlog";
import { addSubtitleFlow, refreshSubtitleTracks, refreshTracks, rememberSubtitle, subtitleEntriesSource } from "../utils/addSubtitleFlow";
import { subtitlesIpc, tracksIpc, playback } from "../ipc";
import * as adj from "../controller/playerAdjust";
import { queueNext, queuePrev } from "../utils/queue";
import { ASPECT_RATIO_PRESETS } from "../ipc/types";
import { getRecentFiles, clearRecentFiles } from "../utils/recentFiles";
import { openVideoPath } from "../utils/openFileFlow";
import { guardUnsavedBeforeOpen } from "../utils/unsavedWork";
import {
  STEREO_LAYOUTS,
  STEREO_MODES,
  setStereoLayout,
  setStereoMode,
  stereoState,
} from "../utils/stereo";

/**
 * Top menu bar. Clicking a label opens the corresponding dropdown anchored
 * below the button. Hovering another label while a menu is open switches
 * the dropdown (Win/Mac-style). Items invoke real handlers — entries that
 * don't have backing yet are shown as disabled.
 */
export function MenuBar() {
  const [openMenu, setOpenMenu] = useState<string | null>(null);
  const [anchor, setAnchor] = useState<{ x: number; y: number } | null>(null);
  const refs = useRef<Record<string, HTMLButtonElement | null>>({});

  const openAt = (name: string) => {
    const btn = refs.current[name];
    if (!btn) return;
    const r = btn.getBoundingClientRect();
    setAnchor({ x: r.left, y: r.bottom });
    setOpenMenu(name);
  };

  const close = () => {
    setOpenMenu(null);
    setAnchor(null);
  };

  // Close on Escape (also handled by ContextMenu, but belt-and-suspenders).
  useEffect(() => {
    if (!openMenu) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [openMenu]);

  const items = openMenu ? buildItemsFor(openMenu) : [];

  return (
    <div className="flex items-center h-7 px-1 bg-fvp-surface border-b border-fvp-border text-xs select-none">
      {MENUS.map((m) => (
        <button
          key={m}
          ref={(el) => {
            refs.current[m] = el;
          }}
          onClick={(e) => {
            e.currentTarget.blur();
            if (openMenu === m) close();
            else openAt(m);
          }}
          onMouseEnter={() => {
            if (openMenu && openMenu !== m) openAt(m);
          }}
          className={
            "px-2 py-1 text-fvp-text hover:bg-fvp-surface2 rounded-sm " +
            (openMenu === m ? "bg-fvp-surface2" : "")
          }
        >
          {m}
        </button>
      ))}
      {openMenu && anchor && items.length > 0 && (
        <ContextMenu x={anchor.x} y={anchor.y} items={items} onClose={close} />
      )}
    </div>
  );
}

// "Tools" was redundant with the top-tab mode switcher (Player / Profile
// Creator / Settings live there), so it's been removed from the menu bar.
const MENUS = ["File", "Video Playback", "Video", "Audio", "Subtitle", "View", "Help"];

function buildItemsFor(menu: string): MenuItem[] {
  const state = useAppStore.getState();
  const hasFile = state.currentFile !== null;
  const mode = state.mode;

  switch (menu) {
    case "File": {
      const items: MenuItem[] = [
        {
          kind: "item",
          label: "Open file…",
          hotkey: "Ctrl+O",
          onClick: () => void openFileFlow(),
        },
        {
          kind: "item",
          label: "Open folder…",
          title: "Library Mode: scan a folder for videos and detect their profiles",
          onClick: () => {
            // Enable + switch to Library mode; Library handles the picker UI.
            useAppStore.setState({ libraryEnabled: true, mode: "library" });
          },
        },
      ];
      // Open recent — flatten to top level (ContextMenu doesn't support submenus).
      const recent = getRecentFiles();
      if (recent.length > 0) {
        items.push({ kind: "separator" });
        for (const path of recent.slice(0, 8)) {
          const label = path.split(/[\\/]/).pop() ?? path;
          items.push({
            kind: "item",
            label: `↻ ${label}`,
            title: path,
            onClick: () =>
              void guardUnsavedBeforeOpen(path).then((ok) => {
                if (ok) void openVideoPath(path);
              }),
          });
        }
        items.push({
          kind: "item",
          label: "Clear recent files",
          onClick: () => {
            clearRecentFiles();
            useAppStore.getState().showToast("Recent files cleared.", "info");
          },
        });
      }
      items.push({ kind: "separator" });
      // Creator-only save entries. Both fire the same event channel
      // Creator listens on; "Save As" passes a different event so Creator
      // knows to always open the filename dialog (versioning).
      if (mode === "creator") {
        items.push({
          kind: "item",
          label: "Save .free profile",
          hotkey: "Ctrl+S",
          disabled: !hasFile,
          onClick: () =>
            window.dispatchEvent(new CustomEvent("fvp:request-export")),
        });
        items.push({
          kind: "item",
          label: "Save profile as…",
          hotkey: "Ctrl+Shift+S",
          disabled: !hasFile,
          onClick: () =>
            window.dispatchEvent(new CustomEvent("fvp:request-export-as")),
        });
      }
      items.push({
        kind: "item",
        label: "Find profiles on the FVP Hub…",
        title: "Look for shared profiles that fit this video (sends only its fingerprint)",
        disabled: !hasFile,
        onClick: () => void import("../state/hubStore").then((m) => m.useHubStore.getState().openFind()),
      });
      if (mode === "creator") {
        items.push({
          kind: "item",
          label: "Upload to FVP Hub…",
          title: "Share this profile on the FVP Hub (public)",
          disabled: !hasFile,
          onClick: () => void import("../state/hubStore").then((m) => m.useHubStore.getState().openUpload()),
        });
      }
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        label: "Save Now Playing as .m3u…",
        disabled: !hasFile,
        onClick: () => void import("../utils/savePlaylist").then((m) => m.savePlaylistFlow()),
      });
      items.push({
        kind: "item",
        label: "Settings",
        onClick: () => useAppStore.setState({ mode: "settings" }),
      });
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        label: "Exit",
        onClick: () => {
          void import("@tauri-apps/api/webviewWindow").then(({ getCurrentWebviewWindow }) => {
            void getCurrentWebviewWindow().close();
          });
        },
      });
      return items;
    }

    case "Video Playback": {
      const items: MenuItem[] = [
        {
          kind: "item",
          label: state.playing ? "Pause" : "Play",
          hotkey: "Space",
          disabled: !hasFile,
          onClick: () => void playerController.togglePause(),
        },
        {
          kind: "item",
          label: "Stop",
          disabled: !hasFile,
          onClick: () => void playerController.stop(),
        },
        { kind: "separator" },
        {
          kind: "item",
          label: "Jump to start",
          hotkey: "Home",
          disabled: !hasFile,
          onClick: () => void playerController.seekTo(0),
        },
        {
          kind: "item",
          label: "Jump to end",
          hotkey: "End",
          disabled: !hasFile || state.duration <= 0,
          onClick: () => void playerController.seekTo(state.duration),
        },
        {
          kind: "item",
          label: "Go to time…",
          hotkey: "Ctrl+G",
          disabled: !hasFile,
          onClick: () => window.dispatchEvent(new CustomEvent("fvp:open-goto")),
        },
      ];
      // Chapters (only meaningful when the container has them).
      if (state.chapters.length > 0) {
        items.push({ kind: "separator" });
        items.push({
          kind: "item",
          label: "Previous chapter",
          hotkey: "PgUp",
          onClick: () => adj.chapterSeek(-1),
        });
        items.push({
          kind: "item",
          label: "Next chapter",
          hotkey: "PgDn",
          onClick: () => adj.chapterSeek(1),
        });
        items.push({
          kind: "submenu",
          label: `Chapters  (${state.chapters.length})`,
          items: state.chapters.map((c) => ({
            kind: "item" as const,
            label: `${c.current ? "✓ " : "    "}${adj.fmtTime(c.time * 1000)}  ${
              c.title || `Chapter ${c.index + 1}`
            }`,
            onClick: () => void playback.seek(c.time).catch(() => {}),
          })),
        });
      }
      // Bookmarks.
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        label: "Add bookmark",
        hotkey: "Ctrl+B",
        disabled: !hasFile,
        onClick: () => adj.addBookmarkAtPlayhead(),
      });
      if (state.bookmarks.length > 0) {
        items.push({
          kind: "submenu",
          label: `Bookmarks  (${state.bookmarks.length})`,
          items: [
            ...state.bookmarks.map((b) => ({
              kind: "item" as const,
              label: `↦ ${b.label}`,
              onClick: () => adj.jumpBookmark(b.id),
            })),
            { kind: "separator" as const },
            {
              kind: "item" as const,
              label: "Clear bookmarks",
              onClick: () => adj.clearBookmarks(),
            },
          ],
        });
      }
      // Queue (folder-derived): Previous / Next + shuffle + repeat.
      items.push({ kind: "separator" });
      const multi = state.queue.length > 1;
      items.push({
        kind: "item",
        label: "Previous in folder",
        hotkey: "P",
        disabled: !multi,
        onClick: () => void queuePrev(),
      });
      items.push({
        kind: "item",
        label: "Next in folder",
        hotkey: "N",
        disabled: !multi,
        onClick: () => void queueNext(),
      });
      items.push({
        kind: "item",
        label: `${state.shuffle ? "✓ " : "    "}Shuffle`,
        disabled: !hasFile,
        onClick: () => adj.toggleShuffle(),
      });
      items.push({
        kind: "item",
        label: `Repeat: ${state.repeatMode === "off" ? "Off" : state.repeatMode === "one" ? "One" : "All"}`,
        disabled: !hasFile,
        onClick: () => adj.cycleRepeat(),
      });
      return items;
    }

    case "Video": {
      // Fullscreen is intentionally Player-only — Profile Creator has no
      // sensible fullscreen UX (the timeline / rails / panels need chrome).
      const items: MenuItem[] = [];
      if (mode !== "creator") {
        items.push({
          kind: "item",
          label: state.fullscreen ? "Exit fullscreen" : "Fullscreen",
          hotkey: "F",
          disabled: !hasFile,
          onClick: () => void playerController.toggleFullscreen(),
        });
        items.push({ kind: "separator" });
      }
      // Video tracks list
      const videoTracks = state.videoTracks;
      if (videoTracks.length > 1) {
        items.push({ kind: "separator" });
        for (const t of videoTracks) {
          items.push({
            kind: "item",
            label: `${t.selected ? "✓ " : "    "}Video: ${subtitleLabel(t)}`,
            onClick: () =>
              tracksIpc
                .setVideo(t.id)
                .then(() => refreshTracks())
                .catch((err) =>
                  useAppStore.getState().showToast(`Set video failed: ${err}`, "error"),
                ),
          });
        }
      }
      // Aspect ratio presets in a hover-submenu (compact, one parent row
      // in the Video menu). The currently-applied preset gets a ✓ on its
      // submenu entry so the user can see at a glance what's active.
      items.push({ kind: "separator" });
      const currentAspect = state.aspectRatio;
      const currentAspectLabel =
        ASPECT_RATIO_PRESETS.find((p) => p.value === currentAspect)?.label ??
        "Custom";
      items.push({
        kind: "submenu",
        label: `Aspect ratio  (${currentAspectLabel})`,
        disabled: !hasFile,
        items: ASPECT_RATIO_PRESETS.map((preset) => ({
          kind: "item" as const,
          label: `${preset.value === currentAspect ? "✓ " : "    "}${preset.label}`,
          onClick: () => {
            useAppStore.setState({ aspectRatio: preset.value });
            void playback.setAspectRatio(preset.value).catch((err) =>
              useAppStore
                .getState()
                .showToast(`Set aspect ratio failed: ${err}`, "error"),
            );
          },
        })),
      });
      // 3D (stereo) — viewing mode + layout override.
      {
        const is3d = stereoState.path === state.currentFile && stereoState.layout !== "none";
        const modeLabel = STEREO_MODES.find((m) => m.value === stereoState.mode)?.label;
        items.push({
          kind: "submenu",
          label: is3d ? `3D  (${modeLabel})` : "3D  (not detected)",
          disabled: !hasFile,
          items: [
            ...STEREO_MODES.map((m) => ({
              kind: "item" as const,
              label: `${is3d && m.value === stereoState.mode ? "✓ " : "    "}${m.label}`,
              title: m.help,
              hotkey: m.value === "anaglyph" ? "D cycles" : undefined,
              disabled: !is3d,
              onClick: () => void setStereoMode(m.value),
            })),
            { kind: "separator" as const },
            ...STEREO_LAYOUTS.map((l) => ({
              kind: "item" as const,
              label: `${stereoState.path === state.currentFile && l.value === stereoState.layout ? "✓ " : "    "}Layout: ${l.label}`,
              title: "Override the detected 3D layout for this file (saved to the library)",
              onClick: () => void setStereoLayout(l.value),
            })),
          ],
        });
      }
      // Deinterlace toggle
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        label: `${state.deinterlaceOn ? "✓ " : "    "}Deinterlace`,
        disabled: !hasFile,
        onClick: () => {
          const next = !state.deinterlaceOn;
          void tracksIpc
            .setDeinterlace(next)
            .then(() => useAppStore.setState({ deinterlaceOn: next }))
            .catch((err) =>
              useAppStore.getState().showToast(`Deinterlace failed: ${err}`, "error"),
            );
        },
      });
      // Rotate + colour adjustments.
      items.push({ kind: "separator" });
      items.push({
        kind: "item",
        label: `Rotate right${state.videoRotate ? `  (${state.videoRotate}°)` : ""}`,
        hotkey: "Alt+→",
        disabled: !hasFile,
        onClick: () => adj.rotate(90),
      });
      items.push({
        kind: "item",
        label: "Rotate left",
        hotkey: "Alt+←",
        disabled: !hasFile,
        onClick: () => adj.rotate(-90),
      });
      items.push({
        kind: "item",
        label: "Colour adjustments…",
        title: "Brightness / contrast / gamma / saturation sliders",
        disabled: !hasFile,
        onClick: () => window.dispatchEvent(new CustomEvent("fvp:open-color")),
      });
      return items;
    }

    case "Audio": {
      const items: MenuItem[] = [
        {
          kind: "item",
          label: state.muted ? "Unmute" : "Mute",
          hotkey: "M",
          disabled: !hasFile,
          onClick: () => void playerController.toggleMute(),
        },
        {
          kind: "item",
          label: `${state.nightMode ? "✓ " : "    "}Night mode`,
          title:
            "Levels out loud effects and quiet dialogue (dynamic-range compression) " +
            "so you don't ride the volume — great for late-night family viewing.",
          disabled: !hasFile,
          onClick: () => adj.toggleNightMode(),
        },
        {
          kind: "submenu",
          label: `Audio delay${state.audioDelayMs ? `  (${state.audioDelayMs > 0 ? "+" : ""}${state.audioDelayMs}ms)` : ""}`,
          disabled: !hasFile,
          items: [
            { kind: "item", label: "Audio earlier  (−50ms)", hotkey: "J", onClick: () => adj.audioDelayEarlier() },
            { kind: "item", label: "Audio later  (+50ms)", hotkey: "K", onClick: () => adj.audioDelayLater() },
            { kind: "separator" },
            { kind: "item", label: "Reset", onClick: () => adj.adjustAudioDelay(-state.audioDelayMs) },
          ],
        },
      ];
      const audioTracks = state.audioTracks;
      if (audioTracks.length > 1) {
        items.push({ kind: "separator" });
        items.push({
          kind: "item",
          label: `${audioTracks.every((t) => !t.selected) ? "✓ " : "    "}Off — no audio`,
          onClick: () =>
            tracksIpc
              .setAudio(null)
              .then(() => refreshTracks())
              .catch((err) =>
                useAppStore.getState().showToast(`Set audio failed: ${err}`, "error"),
              ),
        });
        for (const t of audioTracks) {
          items.push({
            kind: "item",
            label: `${t.selected ? "✓ " : "    "}Audio: ${subtitleLabel(t)}`,
            onClick: () =>
              tracksIpc
                .setAudio(t.id)
                .then(() => refreshTracks())
                .catch((err) =>
                  useAppStore.getState().showToast(`Set audio failed: ${err}`, "error"),
                ),
          });
        }
      }
      // Audio device picker (mpv's audio-device-list).
      const devices = state.audioDevices;
      if (devices.length > 0) {
        items.push({ kind: "separator" });
        for (const d of devices) {
          // Cap label length so the menu doesn't go off-screen with long
          // Windows device names ("Speakers (4-USB Audio Device) [...]").
          const label = d.description || d.name;
          const truncated = label.length > 60 ? label.slice(0, 57) + "…" : label;
          items.push({
            kind: "item",
            label: `${d.selected ? "✓ " : "    "}Device: ${truncated}`,
            title: d.name,
            onClick: () =>
              tracksIpc
                .setAudioDevice(d.name)
                .then(() => refreshTracks())
                .catch((err) =>
                  useAppStore
                    .getState()
                    .showToast(`Set audio device failed: ${err}`, "error"),
                ),
          });
        }
      }
      return items;
    }

    case "Subtitle": {
      const tracks = state.subtitleTracks;
      const visible = state.subtitleVisible;
      const items: MenuItem[] = [
        {
          kind: "item",
          label: "Add subtitle file…",
          disabled: !hasFile,
          onClick: () => void addSubtitleFlow(),
        },
        {
          kind: "item",
          label: `${visible ? "✓ " : "    "}Enable subtitles`,
          disabled: !hasFile,
          title: "Toggles whether subtitles are rendered without unselecting the track.",
          onClick: () =>
            subtitlesIpc
              .setVisibility(!visible)
              .then(() => useAppStore.setState({ subtitleVisible: !visible }))
              .catch((err) =>
                useAppStore.getState().showToast(`Toggle sub failed: ${err}`, "error"),
              ),
        },
        {
          kind: "item",
          label: `${state.cleanSubtitles ? "✓ " : "    "}Clean subtitles${state.cleanSubtitles && state.cleanSubsMasked > 0 ? `  (${state.cleanSubsMasked} masked)` : ""}`,
          title: "Masks listed words, and words spoken while the audio is muted by a snip, in the subtitles shown. The original subtitle file is never changed.",
          onClick: () => useAppStore.setState({ cleanSubtitles: !state.cleanSubtitles }),
        },
        {
          kind: "item",
          label: "Review masked words…",
          disabled: !state.cleanSubtitles || state.cleanSubsFlags.length === 0,
          title: "See each masked word and choose Mask or Allow. Your choices are saved in the profile.",
          onClick: () => window.dispatchEvent(new CustomEvent("fvp:open-subtitle-review")),
        },
        {
          kind: "item",
          label: "Refresh subtitle track list",
          disabled: !hasFile,
          onClick: () => void refreshSubtitleTracks(),
        },
        {
          kind: "submenu",
          label: `Subtitle delay${state.subDelayMs ? `  (${state.subDelayMs > 0 ? "+" : ""}${state.subDelayMs}ms)` : ""}`,
          disabled: !hasFile,
          items: [
            { kind: "item", label: "Subtitles earlier  (−50ms)", hotkey: "G", onClick: () => adj.subDelayEarlier() },
            { kind: "item", label: "Subtitles later  (+50ms)", hotkey: "H", onClick: () => adj.subDelayLater() },
            { kind: "separator" },
            { kind: "item", label: "Reset", onClick: () => adj.adjustSubDelay(-state.subDelayMs) },
          ],
        },
        {
          kind: "submenu",
          label: "Subtitle size & position",
          disabled: !hasFile,
          items: [
            { kind: "item", label: "Bigger", onClick: () => adj.adjustSubScale(0.1) },
            { kind: "item", label: "Smaller", onClick: () => adj.adjustSubScale(-0.1) },
            { kind: "separator" },
            { kind: "item", label: "Move up", onClick: () => adj.adjustSubPos(-5) },
            { kind: "item", label: "Move down", onClick: () => adj.adjustSubPos(5) },
          ],
        },
      ];
      if (tracks.length > 0) {
        items.push({ kind: "separator" });
        const anySelected = tracks.some((t) => t.selected);
        items.push({
          kind: "item",
          label: `${anySelected ? "    " : "✓ "}Off — no subtitles`,
          onClick: () =>
            subtitlesIpc
              .setTrack(null)
              .then(() => refreshSubtitleTracks())
              .catch((err) =>
                useAppStore.getState().showToast(`Set sub failed: ${err}`, "error"),
              ),
        });
        // The cleaned copy stands in for its source track: list the source
        // (ticked) and hide the copy itself.
        const cleanShown = tracks.some((t) => t.selected && isCleanSubtitlePath(t.external_filename));
        const source = subtitleEntriesSource();
        const isSource = (t: (typeof tracks)[number]) =>
          source != null && (source === `embedded:${t.id}` ? !t.external : t.external_filename === source);
        for (const t of tracks) {
          if (isCleanSubtitlePath(t.external_filename)) continue;
          const label = subtitleLabel(t);
          const ticked = t.selected || (cleanShown && isSource(t));
          items.push({
            kind: "item",
            label: `${ticked ? "✓ " : "    "}${label}${cleanShown && isSource(t) ? "  (cleaned)" : ""}`,
            onClick: () =>
              subtitlesIpc
                .setTrack(t.id)
                .then(() => {
                  // Remember an external-file pick for next time this video opens.
                  const cf = useAppStore.getState().currentFile;
                  if (cf && t.external && t.external_filename) rememberSubtitle(cf, t.external_filename);
                  return refreshSubtitleTracks();
                })
                .catch((err) =>
                  useAppStore.getState().showToast(`Set sub failed: ${err}`, "error"),
                ),
          });
        }
      } else if (hasFile) {
        items.push({ kind: "separator" });
        items.push({
          kind: "item",
          label: "(no subtitle tracks detected — try Add subtitle file…)",
          disabled: true,
          onClick: () => {},
        });
      }
      return items;
    }

    case "View":
      return [
        {
          kind: "item",
          label: "Player Mode",
          disabled: mode === "player",
          onClick: () => {
            actlog("mode", `switch ${mode} → player`);
            useAppStore.setState({ mode: "player" });
          },
        },
        {
          kind: "item",
          label: "Profile Creator",
          disabled: mode === "creator",
          onClick: () => {
            actlog("mode", `switch ${mode} → creator`);
            useAppStore.setState({ mode: "creator" });
          },
        },
        {
          kind: "item",
          label: "Library",
          disabled: !state.libraryEnabled || mode === "library",
          title: state.libraryEnabled
            ? undefined
            : "Library mode is off — enable in Settings",
          onClick: () => {
            actlog("mode", `switch ${mode} → library`);
            useAppStore.setState({ mode: "library" });
          },
        },
        { kind: "separator" },
        {
          kind: "item",
          label: state.abToggleOn ? "Turn profile preview OFF" : "Turn profile preview ON",
          hotkey: "T",
          disabled: !hasFile,
          onClick: () => useAppStore.setState({ abToggleOn: !state.abToggleOn }),
        },
        { kind: "separator" },
        {
          kind: "item",
          label: `${state.osdVisible ? "✓ " : "    "}On-screen display`,
          hotkey: "I",
          title: "Show filename, time, and playback status over the video.",
          disabled: !hasFile,
          onClick: () => adj.toggleOsd(),
        },
      ];

    case "Help":
      return [
        {
          kind: "item",
          label: "Keyboard shortcuts…",
          hotkey: "?",
          onClick: () => useAppStore.setState({ cheatsheetVisible: true }),
        },
        { kind: "separator" },
        {
          kind: "item",
          label: "Report error…",
          title:
            "Send a description of an error you hit. Includes the last 200 lines of terminal output (you can opt out).",
          onClick: () =>
            useAppStore.setState({
              reportErrorVisible: true,
              reportErrorPrefill: null,
            }),
        },
        {
          kind: "item",
          label: "Feature request…",
          title: "Suggest a feature or improvement.",
          onClick: () => useAppStore.setState({ featureRequestVisible: true }),
        },
        { kind: "separator" },
        {
          kind: "item",
          label: "About FVP",
          onClick: () => useAppStore.setState({ aboutVisible: true }),
        },
      ];

    default:
      return [];
  }
}

function subtitleLabel(t: { id: number; title: string | null; lang: string | null; external: boolean }): string {
  const parts: string[] = [`Track ${t.id}`];
  if (t.title) parts.push(t.title);
  if (t.lang) parts.push(`[${t.lang}]`);
  if (t.external) parts.push("(external)");
  return parts.join(" ");
}
