import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import clsx from "clsx";
import { useAppStore } from "../state/appStore";
import { keyFor, matchesHotkey } from "../state/hotkeys";

/**
 * Hands-on hotkey refresher for the Profile Creator.
 *
 * A self-contained MOCK Creator (fake video, transport, timeline with a
 * few sample snips + markers). Each step pulses an outline around the
 * thing the hotkey affects and waits for the user to press it; the mock
 * reacts, then the tour moves on. Every keypress is captured here, so
 * nothing reaches the real project. Back / Skip / Exit at any time.
 *
 * Start it from anywhere with:  window.dispatchEvent(new CustomEvent("fvp:start-hotkey-tour"))
 */

// ── Mock model ──────────────────────────────────────────────────────────

const DUR = 120_000;
const FRAME = 33;

interface MockSnip {
  id: string;
  start: number;
  end: number;
  action: string;
}
interface Snapshot {
  snips: MockSnip[];
  markers: number[];
}
interface S {
  ms: number;
  playing: boolean;
  muted: boolean;
  subs: boolean;
  /** Mock subtitle sync shift, ms (G / H). */
  subDelay: number;
  ab: boolean;
  snips: MockSnip[];
  selected: string[];
  edge: { id: string; edge: "start" | "end" } | null;
  markers: number[];
  view: { s: number; e: number };
  workStop: number | null;
  complete: boolean;
  past: Snapshot[];
  future: Snapshot[];
}

const START_SNIPS: MockSnip[] = [
  { id: "s1", start: 20_000, end: 28_000, action: "Skip" },
  { id: "s2", start: 52_000, end: 60_000, action: "Silence" },
  { id: "s3", start: 85_000, end: 92_000, action: "Freeze" },
];

const initial = (): S => ({
  ms: 30_000,
  playing: false,
  muted: false,
  subs: true,
  subDelay: 0,
  ab: true,
  snips: START_SNIPS.map((s) => ({ ...s })),
  selected: [],
  edge: null,
  markers: [40_000, 70_000],
  view: { s: 0, e: DUR },
  workStop: null,
  complete: false,
  past: [],
  future: [],
});

const clamp = (v: number, lo: number, hi: number) => Math.max(lo, Math.min(hi, v));
const seek = (s: S, d: number): S => ({ ...s, ms: clamp(s.ms + d, 0, DUR) });
const snap = (s: S): Snapshot => ({ snips: s.snips.map((x) => ({ ...x })), markers: [...s.markers] });
const withHistory = (s: S, next: Partial<S>): S => ({ ...s, ...next, past: [...s.past, snap(s)], future: [] });

function nudge(s: S, d: number): S {
  if (!s.edge) return s;
  const { id, edge } = s.edge;
  return withHistory(s, {
    snips: s.snips.map((sn) => {
      if (sn.id !== id) return sn;
      return edge === "start"
        ? { ...sn, start: clamp(sn.start + d, 0, sn.end - 500) }
        : { ...sn, end: clamp(sn.end + d, sn.start + 500, DUR) };
    }),
  });
}
function zoomAround(s: S, factor: number): S {
  const span = clamp((s.view.e - s.view.s) * factor, 5_000, DUR);
  const start = clamp(s.ms - span / 2, 0, DUR - span);
  return { ...s, view: { s: start, e: start + span } };
}

// ── Keys ────────────────────────────────────────────────────────────────

type K = KeyboardEvent;
const plain = (e: K) => !e.ctrlKey && !e.shiftKey && !e.altKey && !e.metaKey;
const isArrow = (e: K) => e.key === "ArrowLeft" || e.key === "ArrowRight";
const dir = (e: K) => (e.key === "ArrowLeft" || e.key === "," || e.key === "Home" || e.key === "PageUp" ? -1 : 1);

function keyCap(k: string): string {
  if (k === " " || k.toLowerCase() === "space") return "Space";
  if (k.length === 1) return k.toUpperCase();
  return k;
}

// ── Steps ───────────────────────────────────────────────────────────────

interface Step {
  title: string;
  body: string;
  keys: string[][]; // alternatives; each is a key-cap sequence for one combo
  target: string; // data-tour id to pulse
  setup?: (s: S) => S;
  accept?: (e: K, s: S) => boolean;
  apply?: (s: S, e: K) => S;
  /** Mouse step: click the target (optionally with Ctrl, or a right-click). */
  click?: { ctrl?: boolean; right?: boolean; apply: (s: S) => S };
  done: (s: S) => string;
}

function buildSteps(hk: Record<string, string>): Step[] {
  const k = (id: string) => keyCap(keyFor(id, hk));
  /** Key combo as separate caps: "Shift+{" → ["Shift", "{"]. */
  const ks = (id: string) => keyFor(id, hk).split(/\+(?=.)/).map(keyCap);
  const m = (id: string) => (e: K) => matchesHotkey(id, e, hk);
  const fmt = (ms: number) => `${Math.floor(ms / 60000)}:${String(Math.floor((ms % 60000) / 1000)).padStart(2, "0")}`;
  const noEdge = (s: S): S => ({ ...s, edge: null, playing: false });
  const edgeOn = (s: S): S => ({ ...s, playing: false, selected: ["s2"], edge: { id: "s2", edge: "start" } });
  return [
    {
      title: "Play / Pause",
      body: "Starts and stops playback.",
      keys: [[k("play-pause")]],
      target: "video",
      accept: m("play-pause"),
      apply: (s) => ({ ...s, playing: !s.playing }),
      done: (s) => (s.playing ? "Playing. (Press it again any time to pause.)" : "Paused."),
    },
    {
      title: "Seek 5 seconds",
      body: "Left / Right arrow moves the playhead back or forward 5 seconds.",
      keys: [["←"], ["→"]],
      target: "playhead",
      setup: noEdge,
      accept: (e) => isArrow(e) && plain(e),
      apply: (s, e) => seek(s, dir(e) * 5_000),
      done: (s) => `Playhead at ${fmt(s.ms)}.`,
    },
    {
      title: "Seek 10 seconds",
      body: "Hold Ctrl with the arrows for bigger 10-second jumps.",
      keys: [["Ctrl", "←"], ["Ctrl", "→"]],
      target: "playhead",
      setup: noEdge,
      accept: (e) => isArrow(e) && e.ctrlKey && !e.shiftKey,
      apply: (s, e) => seek(s, dir(e) * 10_000),
      done: (s) => `Playhead at ${fmt(s.ms)}.`,
    },
    {
      title: "Seek 1 minute",
      body: "Shift + arrows jumps a whole minute.",
      keys: [["Shift", "←"], ["Shift", "→"]],
      target: "playhead",
      setup: noEdge,
      accept: (e) => isArrow(e) && e.shiftKey && !e.ctrlKey,
      apply: (s, e) => seek(s, dir(e) * 60_000),
      done: (s) => `Playhead at ${fmt(s.ms)}.`,
    },
    {
      title: "Step one frame",
      body: "Comma / period step back or forward a single frame — for finding the exact cut point.",
      keys: [[","], ["."]],
      target: "playhead",
      setup: noEdge,
      accept: (e) => (e.key === "," || e.key === ".") && plain(e),
      apply: (s, e) => seek(s, dir(e) * FRAME),
      done: () => "One frame. Tiny, precise moves.",
    },
    {
      title: "Jump to start / end",
      body: "Home and End send the playhead to the very beginning or end.",
      keys: [["Home"], ["End"]],
      target: "playhead",
      setup: noEdge,
      accept: (e) => e.key === "Home" || e.key === "End",
      apply: (s, e) => ({ ...s, ms: e.key === "Home" ? 0 : DUR }),
      done: (s) => (s.ms === 0 ? "At the start." : "At the end."),
    },
    {
      title: "Mute",
      body: "Toggles the sound on and off.",
      keys: [[k("mute")]],
      target: "mute",
      setup: (s) => ({ ...s, ms: 30_000 }),
      accept: m("mute"),
      apply: (s) => ({ ...s, muted: !s.muted }),
      done: (s) => (s.muted ? "Muted." : "Sound back on."),
    },
    {
      title: "Subtitles",
      body: "Shows or hides the subtitles on the video.",
      keys: [[k("sub-visibility")]],
      target: "subtitle",
      accept: m("sub-visibility"),
      apply: (s) => ({ ...s, subs: !s.subs }),
      done: (s) => (s.subs ? "Subtitles shown." : "Subtitles hidden."),
    },
    {
      title: "Subtitle sync",
      body: "Subtitles out of step with the speech? G shows them earlier, H later (50 ms a press). FVP remembers the shift for this movie, in both modes.",
      keys: [["G"], ["H"]],
      target: "subtitle",
      setup: (s) => ({ ...s, subs: true }),
      accept: (e) => !e.ctrlKey && !e.altKey && !e.metaKey && /^[gh]$/i.test(e.key),
      apply: (s, e) => ({ ...s, subDelay: s.subDelay + (e.key.toLowerCase() === "g" ? -50 : 50) }),
      done: (s) => `Subtitles shifted ${s.subDelay > 0 ? "+" : ""}${s.subDelay} ms.`,
    },
    {
      title: "Profile preview (A/B)",
      body: "Turns your snips' effects on/off so you can compare the edited and original versions.",
      keys: [[k("ab-toggle")]],
      target: "ab",
      accept: m("ab-toggle"),
      apply: (s) => ({ ...s, ab: !s.ab }),
      done: (s) => (s.ab ? "Preview ON — snips are applied." : "Preview OFF — you see the original."),
    },
    {
      title: "Drop a marker",
      body: "Drops a marker at the playhead — a bookmark for a spot you want to come back to. (Profile Creator only.)",
      keys: [[k("marker-drop")]],
      target: "ruler",
      setup: (s) => ({ ...noEdge(s), ab: true, ms: 100_000 }),
      accept: m("marker-drop"),
      apply: (s) => withHistory(s, { markers: [...s.markers.filter((x) => Math.abs(x - s.ms) > 500), s.ms].sort((a, b) => a - b) }),
      done: () => "Marker dropped (the little flag on the ruler).",
    },
    {
      title: "Jump between markers & flags",
      body: "Hop to the previous / next marker or AutoSnip flag. (Tab / Shift+Tab do the same.)",
      keys: [[k("marker-prev")], [k("marker-next")]],
      target: "ruler",
      setup: (s) => ({ ...noEdge(s), ms: 55_000 }),
      accept: (e) => m("marker-prev")(e) || m("marker-next")(e),
      apply: (s, e) => {
        const next = m("marker-next")(e);
        const list = [...s.markers].sort((a, b) => a - b);
        const t = next ? list.find((x) => x > s.ms + 10) : [...list].reverse().find((x) => x < s.ms - 10);
        return t == null ? s : { ...s, ms: t };
      },
      done: (s) => `Jumped to the marker at ${fmt(s.ms)}.`,
    },
    {
      title: "Jump between snips",
      body:
        "{ / } (Shift + [ / ]) jump to the previous / next snip's start AND select it — so Enter previews it " +
        "straight away. (Ctrl+Tab jumps only to snips that still need a category.)",
      keys: [ks("snip-prev"), ks("snip-next")],
      target: "lane",
      setup: (s) => ({ ...noEdge(s), ms: 40_000, selected: [] }),
      accept: (e) => m("snip-prev")(e) || m("snip-next")(e),
      apply: (s, e) => {
        const sorted = [...s.snips].sort((a, b) => a.start - b.start);
        const t = m("snip-next")(e)
          ? sorted.find((x) => x.start > s.ms + 100)
          : [...sorted].reverse().find((x) => x.start < s.ms - 100);
        return t ? { ...s, ms: t.start, selected: [t.id] } : s;
      },
      done: (s) => `On the ${s.snips.find((x) => x.id === s.selected[0])?.action ?? ""} snip at ${fmt(s.ms)} — and it's selected.`,
    },
    {
      title: "Select a snip",
      body: "Click a snip on the timeline to select it.",
      keys: [["Click"]],
      target: "snip-s2",
      setup: (s) => ({ ...noEdge(s), selected: [] }),
      click: { apply: (s) => ({ ...s, selected: ["s2"] }) },
      done: () => "Selected. (Shift+click selects a whole range.)",
    },
    {
      title: "Add to the selection",
      body: "Ctrl+click another snip to add it to (or remove it from) the selection.",
      keys: [["Ctrl", "Click"]],
      target: "snip-s3",
      setup: (s) => ({ ...noEdge(s), selected: ["s2"] }),
      click: { ctrl: true, apply: (s) => ({ ...s, selected: [...new Set([...s.selected, "s3"])] }) },
      done: () => "Two snips selected.",
    },
    {
      title: "Select all",
      body: "Selects every snip on the timeline.",
      keys: [["Ctrl", "A"]],
      target: "lane",
      setup: (s) => ({ ...noEdge(s), selected: [] }),
      accept: (e) => e.ctrlKey && e.key.toLowerCase() === "a",
      apply: (s) => ({ ...s, selected: s.snips.map((x) => x.id) }),
      done: () => "All snips selected.",
    },
    {
      title: "Preview the selected snip",
      body: "Jumps 2 seconds before the selected snip and plays through it, so you can check how it feels.",
      keys: [[k("snip-preview")]],
      target: "snip-s1",
      setup: (s) => ({ ...noEdge(s), selected: ["s1"], ms: 70_000 }),
      accept: m("snip-preview"),
      apply: (s) => ({ ...s, ms: (s.snips.find((x) => x.id === "s1")?.start ?? 0) - 2_000, playing: true }),
      done: () => "Previewing from just before the snip.",
    },
    {
      title: "Activate a snip edge",
      body: "Click the LEFT edge of the highlighted snip. An active edge can then be nudged with the keyboard.",
      keys: [["Click edge"]],
      target: "edge-s2-start",
      setup: (s) => ({ ...noEdge(s), selected: ["s2"] }),
      click: { apply: (s) => ({ ...s, edge: { id: "s2", edge: "start" } }) },
      done: () => "Edge active (it glows). Arrows now move the edge, not the playhead.",
    },
    {
      title: "Nudge the edge 5 seconds",
      body: "With an edge active, the arrow keys move the EDGE by 5 seconds. Hold the key to keep going — one Ctrl+Z undoes the whole hold.",
      keys: [["←"], ["→"]],
      target: "edge-s2-start",
      setup: edgeOn,
      accept: (e) => isArrow(e) && plain(e),
      apply: (s, e) => nudge(s, dir(e) * 5_000),
      done: () => "Edge moved 5 s.",
    },
    {
      title: "Nudge 10 seconds",
      body: "Ctrl + arrows nudge the active edge by 10 seconds.",
      keys: [["Ctrl", "←"], ["Ctrl", "→"]],
      target: "edge-s2-start",
      setup: (s) => ({ ...edgeOn(s), edge: s.edge ?? { id: "s2", edge: "start" } }),
      accept: (e) => isArrow(e) && e.ctrlKey && !e.shiftKey,
      apply: (s, e) => nudge(s, dir(e) * 10_000),
      done: () => "Edge moved 10 s.",
    },
    {
      title: "Nudge 1 minute",
      body: "Shift + arrows nudge the active edge by a whole minute.",
      keys: [["Shift", "←"], ["Shift", "→"]],
      target: "edge-s2-start",
      setup: (s) => ({ ...edgeOn(s), edge: s.edge ?? { id: "s2", edge: "start" } }),
      accept: (e) => isArrow(e) && e.shiftKey && !e.ctrlKey,
      apply: (s, e) => nudge(s, dir(e) * 60_000),
      done: () => "Edge moved up to a minute (it stops at the snip's other edge).",
    },
    {
      title: "Nudge one frame",
      body: "Comma / period nudge the active edge by a single frame for frame-accurate cuts.",
      keys: [[","], ["."]],
      target: "edge-s2-start",
      setup: (s) => ({ ...edgeOn(s), edge: s.edge ?? { id: "s2", edge: "start" } }),
      accept: (e) => (e.key === "," || e.key === ".") && plain(e),
      apply: (s, e) => nudge(s, dir(e) * FRAME),
      done: () => "One frame.",
    },
    {
      title: "Release the edge",
      body: "Esc deactivates the edge — arrows go back to moving the playhead.",
      keys: [["Esc"]],
      target: "edge-s2-start",
      setup: (s) => ({ ...edgeOn(s), edge: s.edge ?? { id: "s2", edge: "start" } }),
      accept: (e) => e.key === "Escape",
      apply: (s) => ({ ...s, edge: null }),
      done: () => "Edge released.",
    },
    {
      title: "Zoom in / out",
      body: "Plus / minus zoom the timeline in and out around the playhead.",
      keys: [["+"], ["−"]],
      target: "timeline",
      setup: (s) => ({ ...noEdge(s), ms: 55_000 }),
      accept: (e) => e.key === "+" || e.key === "-" || e.key === "_" || (e.shiftKey && e.key === "="),
      apply: (s, e) => zoomAround(s, e.key === "-" || e.key === "_" ? 1.6 : 0.5),
      done: () => "Zoomed.",
    },
    {
      title: "Zoom to fit",
      body: "0 (zero) zooms back out to show the whole movie.",
      keys: [["0"]],
      target: "timeline",
      setup: (s) => ({ ...noEdge(s), view: { s: 45_000, e: 75_000 } }),
      accept: (e) => e.key === "0",
      apply: (s) => ({ ...s, view: { s: 0, e: DUR } }),
      done: () => "Whole timeline visible.",
    },
    {
      title: "Zoom to the selected snip",
      body: "= zooms right in on the selected snip.",
      keys: [["="]],
      target: "snip-s3",
      setup: (s) => ({ ...noEdge(s), selected: ["s3"], view: { s: 0, e: DUR } }),
      accept: (e) => e.key === "=" && !e.shiftKey,
      apply: (s) => {
        const sn = s.snips.find((x) => x.id === "s3")!;
        const pad = (sn.end - sn.start) * 0.6;
        return { ...s, view: { s: clamp(sn.start - pad, 0, DUR), e: clamp(sn.end + pad, 0, DUR) } };
      },
      done: () => "Zoomed to the snip.",
    },
    {
      title: "Pan the view",
      body: "Page Up / Page Down slide the zoomed-in timeline by one screen's width.",
      keys: [["Page Up"], ["Page Down"]],
      target: "timeline",
      setup: (s) => ({ ...noEdge(s), view: { s: 30_000, e: 60_000 } }),
      accept: (e) => e.key === "PageUp" || e.key === "PageDown",
      apply: (s, e) => {
        const span = s.view.e - s.view.s;
        const start = clamp(s.view.s + dir(e) * span, 0, DUR - span);
        return { ...s, view: { s: start, e: start + span } };
      },
      done: () => "Panned.",
    },
    {
      title: "Delete",
      body: "Deletes the selected snip(s). (Asks first if you're deleting more than 10.)",
      keys: [["Delete"]],
      target: "snip-s3",
      setup: (s) => ({ ...noEdge(s), view: { s: 0, e: DUR }, selected: ["s3"] }),
      accept: (e) => e.key === "Delete",
      apply: (s) => withHistory(s, { snips: s.snips.filter((x) => !s.selected.includes(x.id)), selected: [] }),
      done: () => "Deleted. Don't worry — next step brings it back.",
    },
    {
      title: "Undo / Redo",
      body: "Ctrl+Z undoes (up to 100 steps); Ctrl+Shift+Z or Ctrl+Y redoes.",
      keys: [["Ctrl", "Z"]],
      target: "lane",
      setup: (s) => (s.snips.some((x) => x.id === "s3") ? withHistory(s, { snips: s.snips.filter((x) => x.id !== "s3") }) : s),
      accept: (e) => e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === "z",
      apply: (s) => {
        const prev = s.past[s.past.length - 1];
        if (!prev) return s;
        return { ...s, ...prev, past: s.past.slice(0, -1), future: [...s.future, snap(s)] };
      },
      done: () => "Undone — the snip is back.",
    },
    {
      title: "Mark where you stopped",
      body:
        "Taking a break? Right-click and choose Mark work stop here — a red WORK STOP bar marks where you left off. " +
        "One per movie; when you reopen it, FVP offers to jump straight back there. (Right-click the bar to delete it.)",
      keys: [["Right-click"]],
      target: "lane",
      setup: (s) => ({ ...noEdge(s), view: { s: 0, e: DUR }, selected: [], ms: 66_000, workStop: null, complete: false }),
      click: { right: true, apply: (s) => ({ ...s, workStop: s.ms }) },
      done: (s) => `Work stop marked at ${fmt(s.workStop ?? s.ms)}.`,
    },
    {
      title: "Mark the profile complete",
      body:
        "Finished? Click Mark complete (next to Export). Every snip must have a category. It removes the work stop, " +
        "saves the profile and becomes a green ✓ Complete badge — click that for a summary, or to un-mark it. " +
        "(Cancel the save and it stays not-complete, work stop and all.)",
      keys: [["Click"]],
      target: "complete",
      setup: (s) => ({ ...noEdge(s), workStop: s.workStop ?? 66_000, complete: false }),
      click: { apply: (s) => ({ ...s, complete: true, workStop: null }) },
      done: () => "Profile complete — the work stop is gone and it's saved.",
    },
    {
      title: "The shortcut list",
      body: "? (Shift + /) opens the full keyboard-shortcut list any time — this tour starts from there too.",
      keys: [["?"]],
      target: "help",
      accept: (e) => e.key === "?",
      apply: (s) => s,
      done: () => "That's the list of every shortcut.",
    },
  ];
}

// ── Component ───────────────────────────────────────────────────────────

export function HotkeyTourHost() {
  const [open, setOpen] = useState(false);
  useEffect(() => {
    const h = () => {
      useAppStore.setState({ cheatsheetVisible: false });
      setOpen(true);
    };
    window.addEventListener("fvp:start-hotkey-tour", h);
    return () => window.removeEventListener("fvp:start-hotkey-tour", h);
  }, []);
  return open ? <HotkeyTour onClose={() => setOpen(false)} /> : null;
}

function HotkeyTour({ onClose }: { onClose: () => void }) {
  const hk = useAppStore((s) => s.customHotkeys);
  const inc = useAppStore((s) => s.incrementOpenModalCount);
  const dec = useAppStore((s) => s.decrementOpenModalCount);
  const [steps] = useState(() => buildSteps(hk));
  const [i, setI] = useState(0);
  const [s, setS] = useState<S>(() => {
    const st = initial();
    return steps[0]!.setup ? steps[0]!.setup(st) : st;
  });
  const [feedback, setFeedback] = useState<{ kind: "ok" | "hint"; text: string } | null>(null);
  const [locked, setLocked] = useState(false);
  const finished = i >= steps.length;
  const step = steps[i];

  useEffect(() => {
    inc();
    return () => dec();
  }, [inc, dec]);

  const goTo = useCallback(
    (n: number) => {
      setFeedback(null);
      setLocked(false);
      setI(n);
      const st = steps[n];
      if (st?.setup) setS((prev) => st.setup!(prev));
    },
    [steps],
  );

  const succeed = useCallback(
    (next: S) => {
      if (!step) return;
      setS(next);
      setFeedback({ kind: "ok", text: step.done(next) });
      setLocked(true);
      window.setTimeout(() => goTo(i + 1), 1300);
    },
    [step, i, goTo],
  );

  // Mock playback.
  useEffect(() => {
    if (!s.playing) return;
    const t = window.setInterval(() => {
      setS((p) => (p.ms >= DUR ? { ...p, playing: false } : { ...p, ms: Math.min(DUR, p.ms + 100) }));
    }, 100);
    return () => window.clearInterval(t);
  }, [s.playing]);

  // Capture EVERY key so the real app never sees it.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (["Control", "Shift", "Alt", "Meta"].includes(e.key)) return;
      if (finished) {
        if (e.key === "Escape" || e.key === "Enter") onClose();
        return;
      }
      if (!step || locked) return;
      if (step.accept && step.accept(e, s)) {
        succeed(step.apply ? step.apply(s, e) : s);
        return;
      }
      if (e.key === "Escape") {
        onClose();
        return;
      }
      if (step.click) {
        setFeedback({ kind: "hint", text: "This one uses the mouse — click the highlighted spot." });
        return;
      }
      const want = step.keys.map((combo) => combo.join(" + ")).join("  or  ");
      setFeedback({ kind: "hint", text: `Not quite — this one is ${want}.` });
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [step, s, locked, finished, succeed, onClose]);

  const onMockClick = (target: string, e: React.MouseEvent) => {
    if (!step?.click || locked) return;
    if (target !== step.target) return;
    if (step.click.right && e.type !== "contextmenu") {
      setFeedback({ kind: "hint", text: "Right-click this one." });
      return;
    }
    if (!step.click.right && e.type === "contextmenu") return;
    if (step.click.ctrl && !e.ctrlKey) {
      setFeedback({ kind: "hint", text: "Hold Ctrl while you click." });
      return;
    }
    succeed(step.click.apply(s));
  };

  return (
    <div className="fixed inset-0 bg-black/80 z-[70] flex items-center justify-center p-6">
      <style>{`
        @keyframes fvpTourPulse {
          0%,100% { box-shadow: 0 0 0 2px rgba(250,204,21,0.95), 0 0 0 6px rgba(250,204,21,0.25); }
          50%     { box-shadow: 0 0 0 2px rgba(250,204,21,0.35), 0 0 0 12px rgba(250,204,21,0.05); }
        }
      `}</style>
      <div className="bg-fvp-surface border border-fvp-border rounded-lg shadow-2xl w-full max-w-[980px] flex flex-col">
        <header className="flex items-center gap-3 px-5 py-3 border-b border-fvp-border">
          <div className="text-sm font-semibold text-fvp-text">Hotkey refresher — Profile Creator</div>
          <div className="text-[11px] text-fvp-muted">
            {finished ? "Done" : `Step ${i + 1} / ${steps.length}`}
          </div>
          <div
            className="text-[10px] px-1.5 py-0.5 rounded border border-fvp-warn/40 bg-fvp-warn/10 text-fvp-warn"
            title="Player Mode uses a different set of hotkeys (fullscreen, Skip-That, etc.). Press ? while in Player Mode to see them."
          >
            Profile Creator only — Player hotkeys differ
          </div>
          <div className="flex-1 h-1 bg-fvp-bg rounded overflow-hidden mx-2">
            <div className="h-full bg-fvp-accent transition-all" style={{ width: `${(Math.min(i, steps.length) / steps.length) * 100}%` }} />
          </div>
          <button onClick={onClose} className="text-fvp-muted hover:text-fvp-text text-lg leading-none" aria-label="Exit tour" title="Exit (Esc)">
            ×
          </button>
        </header>

        {finished ? (
          <FinishCard onRestart={() => { setS(initial()); goTo(0); }} onClose={onClose} />
        ) : (
          <>
            <MockCreator s={s} step={step!} onClick={onMockClick} />
            <div className="px-5 py-4 border-t border-fvp-border flex items-start gap-4">
              <div className="flex-1">
                <div className="text-sm font-semibold text-fvp-text mb-1">{step!.title}</div>
                <div className="text-xs text-fvp-muted mb-2">{step!.body}</div>
                <div className="flex items-center gap-2 flex-wrap">
                  <span className="text-[11px] text-fvp-muted">Press</span>
                  {step!.keys.map((combo, ci) => (
                    <span key={ci} className="flex items-center gap-1">
                      {ci > 0 && <span className="text-[11px] text-fvp-muted mx-1">or</span>}
                      {combo.map((kc, ki) => (
                        <span key={ki} className="flex items-center gap-1">
                          {ki > 0 && <span className="text-fvp-muted">+</span>}
                          <kbd className="px-2 py-0.5 rounded border border-fvp-border bg-fvp-bg text-fvp-text text-xs font-mono shadow-[0_2px_0_rgba(0,0,0,0.4)]">
                            {kc}
                          </kbd>
                        </span>
                      ))}
                    </span>
                  ))}
                </div>
                <div
                  className={clsx(
                    "mt-2 text-xs min-h-[1.25rem]",
                    feedback?.kind === "ok" ? "text-fvp-ok" : "text-fvp-warn",
                  )}
                >
                  {feedback ? (feedback.kind === "ok" ? `✓ ${feedback.text}` : feedback.text) : ""}
                </div>
              </div>
              <div className="flex flex-col gap-1.5 shrink-0">
                <button
                  onClick={() => goTo(i + 1)}
                  className="px-3 py-1.5 text-xs bg-fvp-accent text-white rounded hover:opacity-90"
                >
                  Skip →
                </button>
                <button
                  onClick={() => i > 0 && goTo(i - 1)}
                  disabled={i === 0}
                  className="px-3 py-1.5 text-xs border border-fvp-border text-fvp-text rounded hover:bg-fvp-surface2 disabled:opacity-30"
                >
                  ← Back
                </button>
              </div>
            </div>
          </>
        )}
      </div>
    </div>
  );
}

function FinishCard({ onRestart, onClose }: { onRestart: () => void; onClose: () => void }) {
  const extras: [string, string][] = [
    ["Shift + click", "Select a range of snips"],
    ["Alt + drag", "Clone snip(s) and drag the copies"],
    ["Ctrl + drag", "Copy a snip — a ghost shows where it lands"],
    ["Drag a snip edge", "Resize it directly"],
    ["Scroll / Ctrl+scroll / Shift+scroll", "Pan / zoom / scroll lanes"],
    ["Middle-click drag", "Pan the timeline"],
    ["Right-click a marker", "Rename it (clear the name to delete)"],
    ["Double-click a subtitle line", "Edit it (Subs row) — saves to name-fvp.srt, original kept"],
    ["Ctrl + drag a subtitle line", "Move it in time — saved to name-fvp.srt on release"],
  ];
  return (
    <div className="px-6 py-6 text-xs">
      <div className="text-base font-semibold text-fvp-text mb-1">Nice — that&apos;s every Profile Creator hotkey.</div>
      <div className="text-fvp-muted mb-3">
        Remember: <span className="text-fvp-text">Player Mode has its own, different hotkeys</span> (F for fullscreen,
        the Skip-That keys, etc.) — press <kbd className="px-1 border border-fvp-border rounded font-mono">?</kbd> in
        Player Mode to see them.
      </div>
      <div className="text-fvp-muted mb-4">A few Creator mouse moves worth remembering too:</div>
      <table className="w-full mb-5">
        <tbody>
          {extras.map(([k, v]) => (
            <tr key={k} className="border-b border-fvp-border/50">
              <td className="py-1.5 pr-4 font-mono text-fvp-text w-1/3">{k}</td>
              <td className="py-1.5 text-fvp-muted">{v}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <div className="flex justify-end gap-2">
        <button onClick={onRestart} className="px-3 py-1.5 border border-fvp-border text-fvp-text rounded hover:bg-fvp-surface2">
          Restart tour
        </button>
        <button onClick={onClose} className="px-3 py-1.5 bg-fvp-accent text-white rounded">
          Close
        </button>
      </div>
    </div>
  );
}

// ── Mock Creator UI ─────────────────────────────────────────────────────

function MockCreator({
  s,
  step,
  onClick,
}: {
  s: S;
  step: Step;
  onClick: (target: string, e: React.MouseEvent) => void;
}) {
  const rootRef = useRef<HTMLDivElement>(null);
  const [ring, setRing] = useState<{ x: number; y: number; w: number; h: number } | null>(null);
  const span = s.view.e - s.view.s;
  const pct = (ms: number) => ((ms - s.view.s) / span) * 100;
  const fmt = (ms: number) => `${Math.floor(ms / 60000)}:${String(Math.floor((ms % 60000) / 1000)).padStart(2, "0")}`;
  const activeSnip = s.ab ? s.snips.find((x) => s.ms >= x.start && s.ms < x.end) : undefined;

  // Pulse ring follows the target element.
  useLayoutEffect(() => {
    const root = rootRef.current;
    const el = root?.querySelector(`[data-tour="${step.target}"]`) as HTMLElement | null;
    if (!root || !el) {
      setRing(null);
      return;
    }
    const r = el.getBoundingClientRect();
    const rr = root.getBoundingClientRect();
    setRing({ x: r.left - rr.left - 4, y: r.top - rr.top - 4, w: r.width + 8, h: r.height + 8 });
  }, [step, s]);

  const T = (id: string) => ({
    "data-tour": id,
    onClick: (e: React.MouseEvent) => onClick(id, e),
    onContextMenu: (e: React.MouseEvent) => {
      e.preventDefault();
      e.stopPropagation();
      onClick(id, e);
    },
  });

  return (
    <div ref={rootRef} className="relative px-5 pt-4 pb-5 select-none">
      {/* Video */}
      <div className="flex gap-4">
        <div
          {...T("video")}
          className="relative w-[480px] h-[270px] rounded overflow-hidden shrink-0"
          style={{ background: "linear-gradient(135deg,#1e3a5f 0%,#0b1220 60%,#3b1d2e 100%)" }}
        >
          <div className="absolute inset-0 flex items-center justify-center text-white/30 text-4xl">
            {s.playing ? "▶" : "❚❚"}
          </div>
          <div className="absolute top-2 left-2 text-[10px] text-white/50">Sample movie (practice — nothing here is saved)</div>
          {s.subs && (
            <div {...T("subtitle")} className="absolute bottom-10 left-1/2 -translate-x-1/2 px-2 py-0.5 bg-black/60 text-white text-xs rounded whitespace-nowrap">
              &ldquo;We need to get out of here — now!&rdquo;
              {s.subDelay !== 0 && (
                <span className="ml-2 text-[9px] text-white/60">sync {s.subDelay > 0 ? "+" : ""}{s.subDelay} ms</span>
              )}
            </div>
          )}
          {!s.subs && <div {...T("subtitle")} className="absolute bottom-10 left-1/2 -translate-x-1/2 w-40 h-5 rounded border border-dashed border-white/20" />}
          {activeSnip && (
            <div className="absolute bottom-2 left-1/2 -translate-x-1/2 px-2 py-0.5 rounded bg-fvp-err/90 text-white text-[10px] font-semibold">
              ⚑ Snip: {activeSnip.action}
            </div>
          )}
        </div>
        <div className="flex-1 text-[11px] text-fvp-muted space-y-1.5 pt-1">
          <div>
            Playhead <span className="font-mono text-fvp-text">{fmt(s.ms)}</span> / {fmt(DUR)}
          </div>
          <div>Selected: <span className="text-fvp-text">{s.selected.length ? s.selected.length + " snip(s)" : "none"}</span></div>
          <div>Active edge: <span className="text-fvp-text">{s.edge ? `snip ${s.edge.id.slice(1)} ${s.edge.edge}` : "none"}</span></div>
          <div>Markers: <span className="text-fvp-text">{s.markers.length}</span></div>
          <div
            {...T("complete")}
            className={clsx(
              "inline-block mt-1 mr-2 px-2 py-0.5 rounded border cursor-pointer",
              s.complete ? "border-fvp-ok/60 bg-fvp-ok/15 text-fvp-ok font-semibold" : "border-fvp-border text-fvp-text",
            )}
          >
            {s.complete ? "✓ Complete" : "☐ Mark complete"}
          </div>
          <div
            {...T("help")}
            className="inline-block mt-2 px-2 py-0.5 rounded border border-fvp-border text-fvp-text"
          >
            ? shortcuts
          </div>
        </div>
      </div>

      {/* Transport */}
      <div className="flex items-center gap-3 mt-3 text-xs text-fvp-text">
        <span className="w-6 text-center">{s.playing ? "❚❚" : "▶"}</span>
        <span className="font-mono">{fmt(s.ms)}</span>
        <span {...T("mute")} className="px-1.5 py-0.5 rounded">{s.muted ? "🔇" : "🔊"}</span>
        <span className={clsx("px-1.5 py-0.5 rounded border text-[10px]", s.subs ? "border-fvp-border" : "border-fvp-border opacity-40")}>CC</span>
        <span
          {...T("ab")}
          className={clsx(
            "px-2 py-0.5 rounded border text-[10px] font-semibold",
            s.ab ? "bg-fvp-ok/20 text-fvp-ok border-fvp-ok/40" : "bg-fvp-err/20 text-fvp-err border-fvp-err/40",
          )}
        >
          A/B {s.ab ? "ON" : "OFF"}
        </span>
        <span className="text-fvp-muted text-[10px] ml-auto">
          View {fmt(s.view.s)}–{fmt(s.view.e)}
        </span>
      </div>

      {/* Timeline */}
      <div {...T("timeline")} className="mt-2 rounded border border-fvp-border bg-fvp-bg overflow-hidden">
        <div {...T("ruler")} className="relative h-6 border-b border-fvp-border">
          {[0, 0.25, 0.5, 0.75].map((f) => (
            <span key={f} className="absolute top-1 text-[9px] text-fvp-muted" style={{ left: `${f * 100}%`, paddingLeft: 3 }}>
              {fmt(s.view.s + span * f)}
            </span>
          ))}
          {s.workStop != null && s.workStop >= s.view.s && s.workStop <= s.view.e && (
            <span
              className="absolute top-0 bottom-0 w-1 -translate-x-1/2 bg-red-500"
              style={{ left: `${pct(s.workStop)}%` }}
            >
              <span className="absolute top-0.5 left-1.5 px-1 text-[8px] font-bold bg-red-600 text-white rounded-sm whitespace-nowrap">
                ■ WORK STOP
              </span>
            </span>
          )}
          {s.markers.map((mk) =>
            mk >= s.view.s && mk <= s.view.e ? (
              <span key={mk} className="absolute bottom-0 -translate-x-1/2 text-fvp-warn text-[10px] leading-none" style={{ left: `${pct(mk)}%` }}>
                ▼
              </span>
            ) : null,
          )}
        </div>
        <div {...T("lane")} className="relative h-12">
          {s.snips.map((sn) => {
            const l = pct(sn.start);
            const w = pct(sn.end) - l;
            if (l > 100 || l + w < 0) return null;
            const sel = s.selected.includes(sn.id);
            return (
              <div
                key={sn.id}
                {...T(`snip-${sn.id}`)}
                className={clsx(
                  "absolute top-2 h-8 rounded bg-fvp-err/60 text-[10px] text-white px-1 overflow-hidden cursor-pointer",
                  sel && "ring-2 ring-inset ring-white",
                )}
                style={{ left: `${l}%`, width: `${w}%` }}
              >
                <span className="relative z-10">{sn.action}</span>
                <span
                  {...T(`edge-${sn.id}-start`)}
                  className={clsx(
                    "absolute left-0 top-0 bottom-0 w-1.5",
                    s.edge?.id === sn.id && s.edge.edge === "start" ? "bg-yellow-300" : sel ? "bg-white/70" : "bg-transparent",
                  )}
                />
              </div>
            );
          })}
          <div {...T("playhead")} className="absolute top-0 bottom-0 w-0.5 bg-fvp-accent" style={{ left: `${clamp(pct(s.ms), 0, 100)}%` }} />
        </div>
      </div>

      {ring && (
        <div
          className="absolute pointer-events-none rounded-md"
          style={{
            left: ring.x,
            top: ring.y,
            width: ring.w,
            height: ring.h,
            animation: "fvpTourPulse 1.1s ease-in-out infinite",
          }}
        />
      )}
    </div>
  );
}
