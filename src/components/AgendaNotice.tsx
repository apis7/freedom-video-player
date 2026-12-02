import { useEffect, useLayoutEffect, useRef, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../state/appStore";
import { playback } from "../ipc/playback";
import { MAX_AGENDA_NOTICE_LEN, type AgendaNotice } from "../ipc/types";
import type { AppState } from "../state/types";

/**
 * Agenda Notice — a preface stored in the `.free` profile
 * (`metadata.agenda_notice`) that scrolls on screen before the movie
 * plays from the start, optionally over music taken from the movie
 * itself (usually the credits score). At the end, text and music fade
 * out together and the movie starts from 0.
 *
 * Mechanics: the notice uses libmpv for its music — it seeks to
 * `music_start_ms` and plays the movie's own audio while an opaque
 * overlay hides the picture. `agendaPlaying` tells the Apply Engine and
 * watch tracker to stand down meanwhile.
 */

/** The notice stays up this long per word of text (owner, 2026-12-02). */
const MS_PER_WORD = 500;
const MIN_SHOW_MS = 4000;
/** Pace multiplier range. ↑/↓ change it while the notice plays. */
const DEFAULT_SPEED = 1;
const MIN_SPEED = 0.25;
const MAX_SPEED = 4;
const FADE_IN_MS = 2000;
const TEXT_FADE_IN_MS = 1000;
const FADE_OUT_MS = 3000;
/** Top/bottom margin, px, when the text is taller than the screen. */
const PAD_PX = 48;
/** A notice only starts if the movie is still within this many seconds
 *  of the start (the profile scan finishes ~1-2 s after the file opens). */
const START_WINDOW_S = 6;
/** Hard limit for a notice that arrives late with a slow profile scan. */
const LATE_LIMIT_S = 30;

function noticeFor(s: AppState): AgendaNotice | null {
  if (s.mode !== "player") return null;
  const fromProfile = s.detectedProfiles.find(
    (p) => p.active && p.profile.payload.metadata.agenda_notice?.text?.trim(),
  )?.profile.payload.metadata.agenda_notice;
  const n = fromProfile ?? s.agendaNotice;
  return n && n.text.trim().length > 0 ? n : null;
}

function fmtTime(ms: number): string {
  const t = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const sec = t % 60;
  const mm = String(m).padStart(h > 0 ? 2 : 1, "0");
  return `${h > 0 ? `${h}:` : ""}${mm}:${String(sec).padStart(2, "0")}`;
}

/** "1:23:45", "83:20", "95" (seconds) → ms. null if unparseable. */
function parseTime(v: string): number | null {
  const parts = v.trim().split(":").map((p) => p.trim());
  if (parts.length === 0 || parts.length > 3 || parts.some((p) => !/^\d+(\.\d+)?$/.test(p))) return null;
  let secs = 0;
  for (const p of parts) secs = secs * 60 + Number(p);
  return Math.round(secs * 1000);
}

function sleep(ms: number) {
  return new Promise((r) => setTimeout(r, ms));
}

async function rampVolume(from: number, to: number, ms: number, alive: () => boolean) {
  const steps = Math.max(1, Math.round(ms / 50));
  for (let i = 1; i <= steps; i++) {
    if (!alive()) return;
    await playback.setVolume(from + ((to - from) * i) / steps).catch(() => {});
    await sleep(ms / steps);
  }
}

/* ───────────────────────────── Player overlay ───────────────────────────── */

export function AgendaNoticeOverlay() {
  const [notice, setNotice] = useState<AgendaNotice | null>(null);
  const [speed, setSpeed] = useState(DEFAULT_SPEED);
  const [paused, setPaused] = useState(false);
  const [fading, setFading] = useState(false);
  const [shown, setShown] = useState(false);
  const [centered, setCentered] = useState(true);
  const [offset, setOffset] = useState(0);
  const boxRef = useRef<HTMLDivElement>(null);
  const textRef = useRef<HTMLDivElement>(null);
  // Per-run state that the rAF loop reads without re-rendering.
  const run = useRef({ id: 0, volume: 100, musicMs: null as number | null, speed: DEFAULT_SPEED, paused: false });
  const armedFor = useRef<string | null>(null);
  const suppressRearmUntil = useRef(0);

  run.current.speed = speed;
  run.current.paused = paused;

  // Trigger: fresh file (or a play-from-start) + a notice + setting on.
  useEffect(() => {
    let prevFile: string | null = null;
    let prevPlaying = false;
    let prevPos = 0;
    const check = (s: AppState) => {
      if (s.currentFile !== prevFile) {
        prevFile = s.currentFile;
        armedFor.current = s.currentFile;
      }
      const startedPlaying = s.playing && !prevPlaying;
      const jumpedToStart = prevPos > 1.5 && s.position < 1;
      prevPlaying = s.playing;
      prevPos = s.position;
      if (s.agendaPlaying || !s.currentFile) return;
      // Play-from-the-beginning (or a seek back to the start, e.g. the
      // resume prompt's "Start over") re-arms — but not the movie start
      // we trigger ourselves at the end of a notice.
      if ((startedPlaying || jumpedToStart) && s.position < 1 && Date.now() > suppressRearmUntil.current) {
        armedFor.current = s.currentFile;
      }
      if (armedFor.current !== s.currentFile) return;
      // Past the opening seconds → no notice. But on a slow NAS the
      // profile scan can take ~10 s, so wait for it before giving up;
      // a late notice still restarts the movie from 0 when it ends.
      const late = s.position > START_WINDOW_S;
      if (s.position > LATE_LIMIT_S || (late && !s.profileScanPending && !noticeFor(s))) {
        armedFor.current = null;
        return;
      }
      if (!s.playerShowAgendaNotice || !s.playing || s.loading || s.openModalCount > 0) return;
      const n = noticeFor(s);
      if (!n) return;
      armedFor.current = null;
      void start(n, s);
    };
    check(useAppStore.getState());
    return useAppStore.subscribe(check);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const start = async (n: AgendaNotice, s: AppState) => {
    const id = ++run.current.id;
    run.current.volume = s.volume;
    run.current.musicMs = n.music_start_ms ?? null;
    console.log(`[fvp:agenda] start (music=${n.music_start_ms ?? "none"}, ${n.text.length} chars)`);
    useAppStore.setState({ agendaPlaying: true });
    setNotice(n);
    setOffset(0);
    setShown(false);
    setCentered(true);
    setSpeed(DEFAULT_SPEED);
    setPaused(false);
    setFading(false);
    await playback.pause().catch(() => {});
    if (n.music_start_ms != null) {
      await playback.setVolume(0).catch(() => {});
      await playback.seek(n.music_start_ms / 1000).catch(() => {});
      await playback.play().catch(() => {});
      void rampVolume(0, run.current.volume, FADE_IN_MS, () => run.current.id === id);
    }
  };

  const finish = async (fade: boolean) => {
    const id = run.current.id;
    const hasMusic = run.current.musicMs != null;
    setFading(true);
    if (fade && hasMusic) {
      await rampVolume(run.current.volume, 0, FADE_OUT_MS, () => run.current.id === id);
    } else if (fade) {
      await sleep(FADE_OUT_MS);
    }
    if (run.current.id !== id) return;
    run.current.id++;
    suppressRearmUntil.current = Date.now() + 3000;
    await playback.pause().catch(() => {});
    await playback.seek(0).catch(() => {});
    if (hasMusic) await playback.setVolume(run.current.volume).catch(() => {});
    setNotice(null);
    setFading(false);
    useAppStore.setState({ agendaPlaying: false });
    await playback.play().catch(() => {});
    console.log("[fvp:agenda] done — movie starting");
  };

  // Scroll loop.
  useEffect(() => {
    if (!notice) return;
    const id = run.current.id;
    let last = performance.now();
    // The text fades in already on screen and stays for half a second per
    // word. If it's taller than the screen it scrolls, paced so the last
    // line arrives as the time runs out.
    const words = notice.text.trim().split(/\s+/).filter(Boolean).length;
    const totalMs = Math.max(MIN_SHOW_MS, words * MS_PER_WORD);
    let elapsed = 0;
    let raf = 0;
    setShown(true);
    const tick = (now: number) => {
      const dt = Math.min(100, now - last);
      last = now;
      if (run.current.id !== id) return;
      const box = boxRef.current;
      const text = textRef.current;
      if (box && text) {
        const overflow = Math.max(0, text.offsetHeight + PAD_PX * 2 - box.clientHeight);
        setCentered(overflow === 0);
        if (!run.current.paused) elapsed += dt * run.current.speed;
        setOffset(overflow * Math.min(1, elapsed / totalMs));
        if (elapsed >= totalMs) {
          void finish(true);
          return;
        }
      }
      // Keep the music inside the film: if it runs into the end of the
      // file, loop it back to the cue point (EOF would end playback).
      const st = useAppStore.getState();
      const musicMs = run.current.musicMs;
      if (musicMs != null && st.duration > 0 && st.position > st.duration - 1.5) {
        void playback.seek(musicMs / 1000).catch(() => {});
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [notice]);

  // Keys while the notice plays: Esc/Enter skip, Space pause, ↑/↓ speed.
  // Capture phase so the global player hotkeys don't also fire.
  useEffect(() => {
    if (!notice) return;
    const onKey = (e: KeyboardEvent) => {
      const k = e.key;
      if (k === "Escape" || k === "Enter" || k === "ArrowRight" || k === "n" || k === "N") void finish(false);
      else if (k === " ") togglePause();
      else if (k === "ArrowUp") setSpeed((v) => Math.min(MAX_SPEED, v * 1.25));
      else if (k === "ArrowDown") setSpeed((v) => Math.max(MIN_SPEED, v / 1.25));
      // Seeking would drag the music cue around — swallow it.
      else if (k === "ArrowLeft") {
        /* ignored during the notice */
      } else return;
      e.preventDefault();
      e.stopPropagation();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [notice]);

  // Drop the notice if the file changes or the user leaves Player mode.
  // If a dialog opens over it (e.g. the resume prompt, which can arrive
  // a moment after the notice starts), put the movie back at 0 and
  // re-arm, so "Start over" replays the notice and "Resume" skips it.
  useEffect(
    () =>
      useAppStore.subscribe((s, prev) => {
        if (!s.agendaPlaying) return;
        const fileChanged = s.currentFile !== prev.currentFile || s.mode !== "player";
        const modalOpened = s.openModalCount > prev.openModalCount;
        if (!fileChanged && !modalOpened) return;
        console.log(`[fvp:agenda] aborted (${fileChanged ? "file/mode change" : "dialog opened"})`);
        run.current.id++;
        const hadMusic = run.current.musicMs != null;
        if (hadMusic) void playback.setVolume(run.current.volume).catch(() => {});
        setNotice(null);
        useAppStore.setState({ agendaPlaying: false });
        if (!fileChanged) {
          suppressRearmUntil.current = Date.now() + 1500;
          armedFor.current = s.currentFile;
          if (hadMusic) void playback.seek(0).catch(() => {});
          void playback.play().catch(() => {});
        }
      }),
    [],
  );

  // Transport controls while the notice is up (playerController and the
  // queue route here): Play/Pause pauses the notice and its music, Next
  // skips to the movie, Stop ends the notice (the caller then stops the
  // movie as usual).
  useEffect(() => {
    const onControl = (e: Event) => {
      if (!useAppStore.getState().agendaPlaying) return;
      const action = (e as CustomEvent<string>).detail;
      if (action === "pause") togglePause();
      else if (action === "skip") void finish(false);
      else if (action === "stop") {
        console.log("[fvp:agenda] stopped");
        run.current.id++;
        suppressRearmUntil.current = Date.now() + 3000;
        if (run.current.musicMs != null) void playback.setVolume(run.current.volume).catch(() => {});
        setNotice(null);
        useAppStore.setState({ agendaPlaying: false });
      }
    };
    window.addEventListener("fvp:agenda-control", onControl);
    return () => window.removeEventListener("fvp:agenda-control", onControl);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const togglePause = () => {
    setPaused((p) => {
      const next = !p;
      if (run.current.musicMs != null) void (next ? playback.pause() : playback.play()).catch(() => {});
      return next;
    });
  };

  if (!notice) return null;
  return (
    <div
      ref={boxRef}
      className="absolute inset-0 z-30 bg-black overflow-hidden select-none"
      onWheel={(e) => {
        e.stopPropagation();
        setSpeed((v) => Math.max(MIN_SPEED, Math.min(MAX_SPEED, v * (e.deltaY < 0 ? 1.15 : 1 / 1.15))));
      }}
      onClick={(e) => e.stopPropagation()}
    >
      {/* Only the text fades — the black backdrop stays so the music cue's
          picture never shows through. */}
      <div
        ref={textRef}
        className={clsx(
          "absolute left-1/2 w-[min(46rem,86%)] text-center transition-opacity",
          fading || !shown ? "opacity-0" : "opacity-100",
        )}
        style={{
          top: centered ? "50%" : PAD_PX,
          transform: centered ? "translate(-50%, -50%)" : `translate(-50%, ${-offset}px)`,
          transitionDuration: `${fading ? FADE_OUT_MS : TEXT_FADE_IN_MS}ms`,
        }}
      >
        <div className="text-fvp-accent text-sm uppercase tracking-[0.35em] mb-6">Agenda Notice</div>
        <div className="text-white/90 text-[22px] leading-[1.65] whitespace-pre-wrap font-serif">
          {notice.text}
        </div>
        {notice.author?.trim() && (
          <div className="mt-8 text-white/60 text-base italic">— {notice.author.trim()}</div>
        )}
      </div>
      <div className="absolute bottom-3 right-3 flex items-center gap-2 text-[11px] text-white/50">
        <span>
          {paused ? "Paused · " : ""}
          {Math.abs(speed - 1) > 0.01 ? `${speed.toFixed(2)}× · ` : ""}Space pause · ↑/↓ pace · Esc or → skip
        </span>
        <button
          onClick={() => void finish(false)}
          className="px-3 py-1 rounded border border-white/30 text-white/80 hover:bg-white/10 cursor-pointer"
        >
          Skip ›
        </button>
      </div>
    </div>
  );
}

/* ───────────────────────────── Creator editor ───────────────────────────── */

const AGENDA_PLACEHOLDER = `Agenda notice:
(1) Is the film inconspicuously normalizing behavior that's not normal, especially immoral behavior?
(2) Is the film presenting something bad as "not that bad" relative to something grotesquely evil?
(3) Is the film presenting a "typology" or framework that is meant to form young minds to think in certain paradigms (e.g. about things like love, relationships, good and evil, morality, religion, etc.)?
(4) Is the film intentionally inaccurate or warped about historical-cultural details, such as race, religion, or history?
(Note: Blank lines start a new paragraph)`;

export function AgendaNoticeModal({ onClose }: { onClose: () => void }) {
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const saved = useAppStore((s) => s.agendaNotice);
  const [text, setText] = useState(saved?.text ?? "");
  const [author, setAuthor] = useState(saved?.author ?? "");
  const [musicOn, setMusicOn] = useState(saved?.music_start_ms != null);
  const [musicStr, setMusicStr] = useState(saved?.music_start_ms != null ? fmtTime(saved.music_start_ms) : "");
  const [previewing, setPreviewing] = useState(false);
  const preview = useRef<{ pos: number; wasPlaying: boolean } | null>(null);

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);

  const musicMs = musicOn ? parseTime(musicStr) : null;
  const musicInvalid = musicOn && musicStr.trim().length > 0 && musicMs == null;

  const stopPreview = async () => {
    const p = preview.current;
    preview.current = null;
    setPreviewing(false);
    if (!p) return;
    await playback.pause().catch(() => {});
    await playback.seek(p.pos).catch(() => {});
    if (p.wasPlaying) await playback.play().catch(() => {});
  };

  const startPreview = async () => {
    if (musicMs == null) return;
    const s = useAppStore.getState();
    if (!preview.current) preview.current = { pos: s.position, wasPlaying: s.playing };
    setPreviewing(true);
    await playback.seek(musicMs / 1000).catch(() => {});
    await playback.play().catch(() => {});
  };

  // Restore the playhead if the dialog closes mid-preview.
  useLayoutEffect(() => () => void stopPreview(), []);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.stopPropagation();
      onClose();
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [onClose]);

  const save = () => {
    const t = text.trim();
    useAppStore.setState({
      agendaNotice:
        t.length === 0
          ? null
          : {
              text: t.slice(0, MAX_AGENDA_NOTICE_LEN),
              author: author.trim() ? author.trim().slice(0, 200) : null,
              music_start_ms: musicMs,
            },
    });
    onClose();
  };

  return (
    <div className="fixed inset-0 bg-black/60 z-[55] flex items-center justify-center p-6" onClick={onClose}>
      <div
        className="bg-fvp-surface border border-fvp-border rounded-lg shadow-xl w-[44rem] max-w-full max-h-full overflow-y-auto p-5 space-y-4 text-xs text-fvp-text"
        onClick={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.stopPropagation()}
      >
        <div>
          <div className="text-base font-semibold">Agenda Notice</div>
          <div className="text-fvp-muted mt-1">
            A preface that scrolls before the movie when it's played from the start, so viewers know
            what the film is arguing for and can watch on guard. Saved in this profile.
          </div>
        </div>

        <label className="block space-y-1">
          <span className="text-fvp-muted">Notice</span>
          <textarea
            value={text}
            onChange={(e) => setText(e.target.value)}
            rows={12}
            maxLength={MAX_AGENDA_NOTICE_LEN}
            placeholder={AGENDA_PLACEHOLDER}
            className="w-full bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2 py-1.5 outline-none resize-y leading-relaxed font-serif text-sm"
            autoFocus
          />
          <span className="block text-right text-fvp-muted">
            {text.length.toLocaleString()} / {MAX_AGENDA_NOTICE_LEN.toLocaleString()}
          </span>
        </label>

        <label className="block space-y-1">
          <span className="text-fvp-muted">Written by (name, credentials)</span>
          <input
            value={author}
            onChange={(e) => setAuthor(e.target.value)}
            maxLength={200}
            placeholder="e.g. Jane Doe, PhD Philosophy"
            className="w-full bg-fvp-bg border border-fvp-border focus:border-fvp-accent rounded px-2 py-1 outline-none"
          />
        </label>

        <div className="space-y-2 pt-2 border-t border-fvp-border/40">
          <label className="flex items-center gap-2 cursor-pointer">
            <input type="checkbox" checked={musicOn} onChange={(e) => setMusicOn(e.target.checked)} />
            <span>Play music from the movie under the notice</span>
          </label>
          <div className="text-fvp-muted">
            Recommended: the credits music. Find where it starts, then use the current playhead or type the time.
            It fades in, and fades out with the text before the movie begins.
          </div>
          <div className={clsx("flex flex-wrap items-center gap-2", !musicOn && "opacity-40 pointer-events-none")}>
            <span className="text-fvp-muted">Starts at</span>
            <input
              value={musicStr}
              onChange={(e) => setMusicStr(e.target.value)}
              placeholder="h:mm:ss"
              className={clsx(
                "w-24 bg-fvp-bg border rounded px-2 py-1 outline-none font-mono",
                musicInvalid ? "border-red-500" : "border-fvp-border focus:border-fvp-accent",
              )}
            />
            <button
              onClick={() => setMusicStr(fmtTime(useAppStore.getState().position * 1000))}
              className="px-2 py-1 rounded border border-fvp-border hover:bg-fvp-surface2 cursor-pointer"
              title="Use the current playhead position"
            >
              Use playhead
            </button>
            <button
              onClick={() => void startPreview()}
              disabled={musicMs == null}
              className="px-2 py-1 rounded border border-fvp-border hover:bg-fvp-surface2 cursor-pointer disabled:opacity-40"
            >
              ▶ Preview
            </button>
            {previewing && (
              <button
                onClick={() => void stopPreview()}
                className="px-2 py-1 rounded border border-fvp-border hover:bg-fvp-surface2 cursor-pointer"
              >
                ■ Stop
              </button>
            )}
          </div>
        </div>

        <div className="flex items-center justify-between pt-2 border-t border-fvp-border/40">
          <button
            onClick={() => {
              setText("");
              setAuthor("");
              setMusicOn(false);
              setMusicStr("");
            }}
            className="px-3 py-1.5 rounded text-fvp-muted hover:text-fvp-text cursor-pointer"
            disabled={!text && !author && !musicStr}
          >
            Clear
          </button>
          <div className="flex gap-2">
            <button
              onClick={onClose}
              className="px-3 py-1.5 rounded border border-fvp-border hover:bg-fvp-surface2 cursor-pointer"
            >
              Cancel
            </button>
            <button
              onClick={save}
              disabled={musicInvalid}
              className="px-3 py-1.5 rounded bg-fvp-accent text-white hover:opacity-90 cursor-pointer disabled:opacity-40"
            >
              Save
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}
