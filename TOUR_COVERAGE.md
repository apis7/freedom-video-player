# Hotkey tour coverage

Tour: `src/components/HotkeyTour.tsx` (Profile Creator only, mock UI — mode `stage-set`).

| Feature / screen | Tour step (title) | Real code | Mode | Last synced |
|---|---|---|---|---|
| Playback keys (play, seek, frame step, start/end, mute, subs, A/B; M/T/V/F follow Settings → Hotkeys) | Play / Pause … Profile preview (A/B) | `src/hooks/useHotkeys.ts` | stage-set | 2026-12-22 |
| Subtitle sync G / H (remembered per movie) | Subtitle sync | `src/controller/playerAdjust.ts`, `src/hooks/useHotkeys.ts` | stage-set | 2026-12-01 |
| Subtitle editor (double-click / right-click a Subs-row line, whole-file view, Ctrl+drag to move + auto-save, -fvp.srt) | — finish card "Double-click a subtitle line" · "Ctrl + drag a subtitle line" (mouse, not steps) | `src/components/SubtitleEditModal.tsx`, `src/utils/subtitleEdit.ts` | — | 2026-12-01 |
| Markers & flags (drop — Creator only, jump) | Drop a marker · Jump between markers & flags | `src/hooks/useHotkeys.ts`, `src/modes/Creator.tsx` | stage-set | 2026-12-22 |
| Snip jump, select, multi-select, select all, preview | Jump between snips … Preview the selected snip | `src/modes/Creator.tsx` | stage-set | 2026-11-07 |
| Edge activate / nudge / release (held nudge = one undo step) | Activate a snip edge … Release the edge | `src/modes/Creator.tsx`, `src/hooks/useHotkeys.ts` | stage-set | 2026-12-22 |
| Zoom / fit / zoom-to-snip / pan | Zoom in / out … Pan the view | `src/modes/Creator.tsx` | stage-set | 2026-11-07 |
| Delete, undo / redo | Delete · Undo / Redo | `src/state/appStore.ts` | stage-set | 2026-12-22 |
| Work stop | Mark where you stopped | `src/modes/Creator.tsx` (markWorkStop) | stage-set | 2026-11-07 |
| Mark profile complete + summary (rolled back if the save is cancelled) | Mark the profile complete | `src/components/ProfileCompleteButton.tsx` | stage-set | 2026-12-22 |
| Ctrl+drag copy, magnetic edges | — (finish card lists mouse moves; not a step) | `src/modes/Creator.tsx` (startCopyDrag, nearestSnipEdge) | — | 2026-12-22 |
| Shortcut list (shows the user's current bindings) | The shortcut list | `src/components/CheatsheetOverlay.tsx` | stage-set | 2026-12-22 |
| Agenda Notice (toolbar "+ Agenda notice", editor, pre-movie scroll) | — not covered (owner asked 2026-11-28, awaiting answer) | `src/components/AgendaNotice.tsx` | — | 2026-11-28 |
| Library: search history, resizable details panel, Full View | — not covered (tour is Creator-only) | `src/components/library/LibraryFilters.tsx`, `src/modes/Library.tsx` | — | 2026-11-30 |
| Skip snip "Audio at the cut" (Hard cut / Fade out & in / Crossfade, snip detail panel) | — not covered (tour mock has no action-options panel) | `src/modes/Creator.tsx` (SkipFadeSettings) | — | 2026-12-02 |
| Clean subtitles (Subtitle menu toggle, "Review masked words…", status-bar count) | — not covered (owner: no, 2026-12-04) | `src/hooks/useCleanSubtitles.ts`, `src/components/SubtitleReviewModal.tsx` | — | 2026-12-04 |
| FVP Hub in the app: Settings "FVP Hub" sign-in, File → "Find profiles on the FVP Hub…" (+ switcher button, one-time hint by the profile chip), Creator File → "Upload to FVP Hub…", fvp:// "Open in FVP" dialog | — not covered (owner: no, 2026-12-05) | `src/components/hub/*`, `src/state/hubStore.ts`, `src-tauri/src/hub/mod.rs` | — | 2026-12-04 |
| Movie info "Author (pseudonym)" field and "Finished <date>" (Movie info, profile switcher) | — not covered (owner: no, 2026-12-05) | `src/components/MovieInfoPanel.tsx` (ProfileAuthorAndFinished), `src/components/ProfileSwitcher.tsx` | — | 2026-12-04 |
| Player seek bar live scrub (video follows while dragging, exact seek on release) | — not covered (owner: no, 2026-12-08) | `src/components/SeekBar.tsx` | — | 2026-12-08 |
| Waveform build badge: "Waveform … continues when paused (network file)"; build resumes where it stopped | — not covered (owner: no, 2026-12-08) | `src/components/PeaksBuildingBadge.tsx`, `src/hooks/useAudioPeaks.ts`, `src-tauri/src/peaks/mod.rs` | — | 2026-12-08 |
| Library sync-conflict banner ("Another device updated the shared library…") | — not covered (owner: no, 2026-12-22) | `src/components/SyncConflictBanner.tsx`, `src-tauri/src/library/sync.rs` | — | 2026-12-22 |
| Library Settings: "Read-only device key (optional)" (Host) and "Device key" (Client) | — not covered (owner: no, 2026-12-22) | `src/components/library/LibrarySettingsPanel.tsx`, `src-tauri/src/library/host_server.rs` | — | 2026-12-22 |
| Library Settings: "(?) How Family Mode works" link + explainer; Family View PIN lockout | — not covered (tour is Creator-only; owner said no to Library settings items, 2026-12-22) | `src/components/FamilyViewPinSection.tsx`, `src/components/library/FamilyModeExplainerModal.tsx` | — | 2026-12-22 |
