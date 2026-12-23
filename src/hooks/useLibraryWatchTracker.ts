import { useEffect, useRef, useState } from "react";
import { useAppStore } from "../state/appStore";
import { libraryIpc, type LibraryRow } from "../ipc/library";
import { isInResumeRange } from "../components/library/libraryFormat";
import { isFileChangePending, isPositionValid } from "./useMpvEventBridge";

const PROGRESS_WRITE_INTERVAL_MS = 5_000;

export interface ResumePrompt {
  fileId: number;
  progressMs: number;
  durationMs: number;
  title: string;
}

/**
 * Player-mode hook that:
 *   1. Looks up the library file id for the currently-playing path
 *      (silent no-op when the path isn't in any watched folder).
 *   2. If saved progress sits in the resume range (5–90 %), surfaces a
 *      resume prompt via the returned `resumePrompt` value.
 *   3. Throttles writes to `library_set_watch_progress` to once every
 *      ~5 s while playing; also flushes on pause and on file unload.
 *
 * The library is the source of truth for watch state; Player Mode itself
 * doesn't store any per-file progress.
 *
 * Returns the current resume prompt + a `dismiss` callback the modal
 * uses when the user resolves it.
 */
export function useLibraryWatchTracker(): {
  resumePrompt: ResumePrompt | null;
  dismissResume: () => void;
} {
  const currentFile = useAppStore((s) => s.currentFile);
  const playing = useAppStore((s) => s.playing);
  const mode = useAppStore((s) => s.mode);
  const [resumePrompt, setResumePrompt] = useState<ResumePrompt | null>(null);
  const [fileIdTick, setFileIdTick] = useState(0);
  const fileIdRef = useRef<number | null>(null);
  const lastWrittenMsRef = useRef<number>(0);
  const promptShownForRef = useRef<string | null>(null);
  /** Last real playhead (ms) of the tracked file. Opening a new file zeroes
   *  `state.position` before `currentFile` changes, so the old file's final
   *  progress is taken from here, not from the store. */
  const lastPosMsRef = useRef<number | null>(null);

  useEffect(
    () =>
      useAppStore.subscribe((s, p) => {
        if (s.currentFile !== p.currentFile) {
          // File changed: flush the previous file's progress BEFORE
          // forgetting its id (synchronously, so no position of the new
          // file can be mistaken for the old one's). A file change used to
          // drop everything since the last 5 s write.
          const prevId = fileIdRef.current;
          const prevPos = lastPosMsRef.current;
          if (prevId != null && prevPos != null && prevPos !== lastWrittenMsRef.current) {
            void libraryIpc.setWatchProgress(prevId, prevPos).catch(() => {});
          }
          fileIdRef.current = null;
          lastPosMsRef.current = null;
          return;
        }
        if (s.position === p.position || !isPositionValid() || isFileChangePending()) return;
        if (s.agendaPlaying) return; // Agenda music plays from elsewhere in the film
        lastPosMsRef.current = Math.round(s.position * 1000);
      }),
    [],
  );

  // 1. On every file change, look up the library row. If found AND
  //    there's saved progress in the resume range, schedule the prompt.
  useEffect(() => {
    fileIdRef.current = null;
    lastWrittenMsRef.current = 0;
    setResumePrompt(null);
    if (!currentFile) return;
    let cancelled = false;
    void (async () => {
      try {
        const fileId = await libraryIpc.findFileByPath(currentFile);
        if (cancelled || useAppStore.getState().currentFile !== currentFile) return;
        if (fileId == null) return;
        fileIdRef.current = fileId;
        // Re-run the progress-writer effect: on a fresh open `playing`
        // is already true before this lookup returns, so without this
        // the interval never started and progress was only saved on
        // pause.
        setFileIdTick((n) => n + 1);
        // Record an "opened" event regardless of how long it ends up
        // being watched. Per directive's separate "opened history".
        void libraryIpc.logOpen(fileId).catch(() => {});
        // Need the row to know saved progress + duration + title.
        const row: LibraryRow | null = await libraryIpc.getRow(fileId);
        if (cancelled || useAppStore.getState().currentFile !== currentFile) return;
        if (!row) return;
        const progressMs = row.file.watch_progress_ms;
        const durMs = row.identity.duration_ms;
        if (
          isInResumeRange(progressMs, durMs) &&
          promptShownForRef.current !== currentFile
        ) {
          promptShownForRef.current = currentFile;
          setResumePrompt({
            fileId,
            progressMs,
            durationMs: durMs,
            title:
              row.identity.movie_title ??
              currentFile.split(/[\\/]/).pop() ??
              "this movie",
          });
        }
      } catch {
        // Soft fail — library tracking is opportunistic, never required.
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [currentFile]);

  // 2. Periodic progress writer. Throttled per PROGRESS_WRITE_INTERVAL_MS.
  //    Only runs while playing AND we have an associated file id.
  useEffect(() => {
    if (!playing) return;
    if (fileIdRef.current == null) return;
    if (mode !== "player") return;
    const interval = window.setInterval(() => {
      const id = fileIdRef.current;
      if (id == null) return;
      // Agenda Notice music plays from elsewhere in the film — not progress.
      if (useAppStore.getState().agendaPlaying) return;
      const posMs = Math.round(useAppStore.getState().position * 1000);
      if (posMs === lastWrittenMsRef.current) return;
      lastWrittenMsRef.current = posMs;
      void libraryIpc.setWatchProgress(id, posMs).catch(() => {});
    }, PROGRESS_WRITE_INTERVAL_MS);
    return () => window.clearInterval(interval);
  }, [playing, mode, fileIdTick]);

  // 3. Flush a write on pause + on unmount / file change. The position
  //    grabbed here is the latest the store knows about (which the
  //    mpv-event bridge updates continuously).
  useEffect(() => {
    return () => {
      const id = fileIdRef.current;
      const posMs = lastPosMsRef.current;
      if (id == null || posMs == null) return;
      void libraryIpc.setWatchProgress(id, posMs).catch(() => {});
    };
  }, []);
  useEffect(() => {
    if (playing) return; // only fire the flush when transitioning to paused
    const id = fileIdRef.current;
    if (id == null) return;
    if (useAppStore.getState().agendaPlaying) return;
    const posMs = Math.round(useAppStore.getState().position * 1000);
    if (posMs === lastWrittenMsRef.current) return;
    lastWrittenMsRef.current = posMs;
    void libraryIpc.setWatchProgress(id, posMs).catch(() => {});
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [playing]);

  return {
    resumePrompt,
    dismissResume: () => setResumePrompt(null),
  };
}
